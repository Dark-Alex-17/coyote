use super::dispatch::DispatchError;
use super::error::{RefusalCode, RequestError, refusal_remedy, request_remedy};
use super::frame::{Envelope, EnvelopeError, NAME_HASH_LEN, OriginName, PathHash};
use crate::mesh::protocol::MESH_PROTOCOL_VERSION;

use rmpv::Value;
use rns_transport::destination::request::RequestFrame;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
fn sixteen(byte: u8) -> Value {
    Value::Binary(vec![byte; 16])
}

fn packed(value: Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, &value).unwrap();
    bytes
}

#[cfg(unix)]
fn nested_arrays(depth: usize, leaf: Value) -> Value {
    (0..depth).fold(leaf, |inner, _| Value::Array(vec![inner]))
}

/// The frame a requester would send for `path` right now, as a fixture builds it.
pub(crate) fn request_frame(path: &str, data: Value) -> RequestFrame {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0);
    RequestFrame::new(now, PathHash::of(path), data)
}

#[test]
fn refusal_codes_round_trip_the_wire_and_reject_other_values() {
    let codes = [
        RefusalCode::NoIdentity,
        RefusalCode::NoAccess,
        RefusalCode::InvalidKey,
        RefusalCode::InvalidData,
        RefusalCode::InvalidStamp,
        RefusalCode::Throttled,
        RefusalCode::NotFound,
        RefusalCode::Timeout,
    ];
    for code in codes {
        // The exhaustive match makes a new variant name itself here; the contains and length
        // checks catch an entry dropped from or swapped in ALL, not a new variant left out of both.
        match code {
            RefusalCode::NoIdentity
            | RefusalCode::NoAccess
            | RefusalCode::InvalidKey
            | RefusalCode::InvalidData
            | RefusalCode::InvalidStamp
            | RefusalCode::Throttled
            | RefusalCode::NotFound
            | RefusalCode::Timeout => {}
        }
        assert!(
            RefusalCode::ALL.contains(&code),
            "{code:?} missing from ALL"
        );
    }
    assert_eq!(RefusalCode::ALL.len(), 8);
    for code in RefusalCode::ALL {
        assert_eq!(RefusalCode::from_wire(&code.to_wire()), Some(code));
    }
    assert_eq!(
        packed(RefusalCode::NoIdentity.to_wire()),
        vec![0xcc, 0xf0],
        "LXMPeer.ERROR_NO_IDENTITY packs as msgpack uint8"
    );
    assert_eq!(packed(RefusalCode::NoAccess.to_wire()), vec![0xcc, 0xf1]);
    assert_eq!(packed(RefusalCode::InvalidKey.to_wire()), vec![0xcc, 0xf3]);
    assert_eq!(packed(RefusalCode::InvalidData.to_wire()), vec![0xcc, 0xf4]);
    assert_eq!(
        packed(RefusalCode::InvalidStamp.to_wire()),
        vec![0xcc, 0xf5]
    );
    assert_eq!(packed(RefusalCode::Throttled.to_wire()), vec![0xcc, 0xf6]);
    assert_eq!(packed(RefusalCode::NotFound.to_wire()), vec![0xcc, 0xfd]);
    assert_eq!(packed(RefusalCode::Timeout.to_wire()), vec![0xcc, 0xfe]);
    assert_eq!(RefusalCode::from_wire(&Value::from(0xf2)), None);
    assert_eq!(RefusalCode::from_wire(&Value::from(1)), None);
    assert_eq!(RefusalCode::from_wire(&Value::from(-0xf0)), None);
    assert_eq!(RefusalCode::from_wire(&Value::Binary(vec![0xf0])), None);
    assert_eq!(RefusalCode::from_wire(&Value::Nil), None);
    assert_ne!(
        RequestError::Refused(RefusalCode::NoIdentity),
        RequestError::Refused(RefusalCode::NoAccess)
    );
}

#[test]
fn refusal_codes_read_from_any_integer_width_but_not_from_text() {
    assert_eq!(
        RefusalCode::from_wire(&Value::from(0xf0u64)),
        Some(RefusalCode::NoIdentity)
    );
    assert_eq!(
        RefusalCode::from_wire(&Value::from(0xf0i64)),
        Some(RefusalCode::NoIdentity)
    );
    assert_eq!(
        RefusalCode::from_wire(&Value::from(0xfeu16)),
        Some(RefusalCode::Timeout)
    );
    assert_eq!(RefusalCode::from_wire(&Value::from("240")), None);
    assert_eq!(RefusalCode::from_wire(&Value::from("0xf0")), None);
    for bytes in [&[0xcc, 0xfe][..], &[0xcd, 0x00, 0xfe][..]] {
        let value = rmpv::decode::read_value(&mut &bytes[..]).unwrap();
        assert_eq!(
            RefusalCode::from_wire(&value),
            Some(RefusalCode::Timeout),
            "{bytes:x?}"
        );
    }
    let int16 = rmpv::decode::read_value(&mut &[0xd1, 0x00, 0xf0][..]).unwrap();
    assert_eq!(
        RefusalCode::from_wire(&int16),
        Some(RefusalCode::NoIdentity)
    );
}

#[test]
fn every_refusal_code_has_a_next_step() {
    let codes = [
        RefusalCode::NoIdentity,
        RefusalCode::NoAccess,
        RefusalCode::InvalidKey,
        RefusalCode::InvalidData,
        RefusalCode::InvalidStamp,
        RefusalCode::Throttled,
        RefusalCode::NotFound,
        RefusalCode::Timeout,
    ];
    for code in codes {
        let remedy = refusal_remedy(code);
        assert!(!remedy.is_empty(), "{code:?}");
        assert!(remedy.is_ascii(), "{code:?}: {remedy}");
        assert!(!remedy.contains("0x"), "{code:?}: {remedy}");
        assert!(!remedy.ends_with('.'), "{code:?}: {remedy}");
    }
    assert_eq!(
        refusal_remedy(RefusalCode::Throttled),
        "Wait a minute and try again"
    );
    assert_eq!(
        refusal_remedy(RefusalCode::NoAccess),
        refusal_remedy(RefusalCode::NoIdentity),
        "the two codes that decline the requester share a next step"
    );
}

/// Every request error has a next step, so a `Direct` arm never ends on the bare fault.
#[test]
fn every_request_error_has_a_next_step() {
    let errors = [
        RequestError::Timeout {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
        },
        RequestError::LinkActivationTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
            recently_seen: false,
            retried_to: None,
        },
        RequestError::LocalTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
        },
        RequestError::IdentifyTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
        },
        RequestError::ResponseIncomplete {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
        },
        RequestError::RequestIncomplete {
            path: "/status".to_string(),
            after: Duration::from_secs(5),
        },
        RequestError::LinkFailed("no path".to_string()),
        RequestError::LinkNotOpened("no known path".to_string()),
        RequestError::LinkClosed,
        RequestError::Oversize { len: 9, max: 8 },
        RequestError::Decode("short frame".to_string()),
        RequestError::Send("no interface".to_string()),
        RequestError::Refused(RefusalCode::NotFound),
        RequestError::UnsupportedVersion {
            found: Some(7),
            min: 1,
            max: 2,
        },
        RequestError::NotRunning,
        RequestError::Shutdown,
    ];
    for err in errors {
        let remedy = request_remedy(&err);
        assert!(!remedy.is_empty(), "{err:?}");
        assert!(remedy.is_ascii(), "{err:?}: {remedy}");
        assert!(!remedy.ends_with('.'), "{err:?}: {remedy}");
    }
    assert_eq!(
        request_remedy(&RequestError::Refused(RefusalCode::Throttled)),
        refusal_remedy(RefusalCode::Throttled),
        "a refusal's next step is the code's"
    );
    assert_eq!(
        request_remedy(&RequestError::NotRunning),
        "Run `.mesh on`, then try again"
    );
}

#[test]
fn dispatch_errors_round_trip_as_maps_and_never_read_as_refusal_codes() {
    let errors = [
        DispatchError::UnknownPath {
            path_hash: PathHash::of("/nope").to_string(),
        },
        DispatchError::NoProvider {
            path: "/status".to_string(),
        },
    ];
    for error in errors {
        let value = error.to_value();
        assert_eq!(DispatchError::from_value(&value), Some(error));
        assert_eq!(RefusalCode::from_wire(&value), None);
    }
    assert_eq!(
        DispatchError::UnknownPath {
            path_hash: "ab".repeat(16)
        }
        .to_value(),
        Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from("ab".repeat(16))),
        ])
    );
    assert_eq!(DispatchError::from_value(&Value::Nil), None);
    assert_eq!(
        DispatchError::from_value(&RefusalCode::NoAccess.to_wire()),
        None
    );
    assert_eq!(
        DispatchError::from_value(&Value::Map(vec![(
            Value::from("error"),
            Value::from("unknown_path")
        )])),
        None,
        "an error without its detail is not one of ours"
    );
}

/// Every refusal must be built at one site so the bytes cannot drift between rules. The
/// scan reads production code only (`source_scan::production_code`): comments and test
/// modules are dropped wherever they sit, and files that are test modules as a whole,
/// such as `src/mesh/test_support` and this file, are skipped.
///
/// The propagation fetch and the knock are the client half: they read a refusal a peer
/// sent us, so they may name the code only inside an `RequestError::Refused(..)` pattern and
/// must never build one. A match arm ends in `) =>` (or `)) =>` when the pattern is nested
/// in an `Err(..)`); a constructed value ends in `);`, so the two never look alike.
/// The peer message module is a client too: `SendError::Refused` carries the code a peer
/// answered with, and its match arm at the request site reads it. Its handler refuses a
/// malformed body with `InvalidData` and a sender over its hourly limit with
/// `Throttled`, the two `Reply::Code`s it may build.
#[test]
fn no_access_is_named_at_exactly_one_site_outside_the_error_module() {
    use crate::source_scan::{self, needles};

    let needle = needles::NO_ACCESS;
    let refused = needles::NO_ACCESS_REFUSED;
    let arms = [format!("{refused} =>"), format!("{refused}) =>")];
    let constructed = format!("{refused});");
    let mut sites = Vec::new();
    for path in crate::mesh::test_support::rust_sources() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let in_message_module = path
            .parent()
            .is_some_and(|dir| dir.ends_with("mesh/message"));
        let in_node_module = path.parent().is_some_and(|dir| dir.ends_with("mesh/node"));
        if name == "error.rs"
            || in_message_module
            || in_node_module
            || source_scan::is_test_file(&path)
        {
            continue;
        }
        let production = &if name == "message.rs" || name == "node.rs" {
            let mesh = path.parent().unwrap();
            source_scan::module_text(mesh, name.trim_end_matches(".rs"))
        } else {
            source_scan::production_code(&path).join("\n")
        };
        if name == "handler.rs" {
            assert!(production.contains("code.to_wire()"));
        }
        if name == "node.rs" {
            assert!(production.contains("impl MeshRuntime"));
        }
        let count = production.matches(needle).count();
        assert!(
            !production.contains(&constructed),
            "{name} must never build a refusal outside the dispatcher"
        );
        if name == "propagation_fetch.rs" || name == "node.rs" || name == "message.rs" {
            assert!(
                count > 0,
                "{name} must read the peer's access refusal to act on it"
            );
            let consumed: usize = arms.iter().map(|arm| production.matches(arm).count()).sum();
            if name == "message.rs" {
                assert_eq!(
                    production.matches("Reply::Code(").count(),
                    production
                        .matches("Reply::Code(RefusalCode::InvalidData)")
                        .count()
                        + production
                            .matches("Reply::Code(RefusalCode::Throttled)")
                            .count(),
                    "{name} may refuse a malformed body or a throttled sender and nothing else"
                );
            } else {
                assert!(!production.contains("Reply::Code"));
            }
            assert_eq!(
                count, consumed,
                "{name} may only match a received refusal, never name the code elsewhere"
            );
            assert!(!production.contains("to_wire"));
            continue;
        }
        if count > 0 {
            sites.push((name, count));
        }
    }
    assert_eq!(
        sites,
        vec![("dispatch.rs".to_string(), 1)],
        "the refusal code must be named once, in the dispatcher"
    );
}

#[test]
fn envelope_round_trips_and_rejects_anything_that_names_no_origin() {
    let origin = OriginName([7; NAME_HASH_LEN]);
    let body = Value::from("hello");
    let value = Envelope::new(origin, body.clone()).into_value();
    assert_eq!(
        value,
        Value::Map(vec![
            (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION)),
            (Value::from("name_hash"), Value::Binary(vec![7; 10])),
            (Value::from("body"), body.clone()),
        ])
    );
    let decoded = Envelope::from_value(value).unwrap();
    assert_eq!(decoded.version, MESH_PROTOCOL_VERSION);
    assert_eq!(decoded.origin, origin);
    assert_eq!(decoded.body, body);

    let with_extra = Envelope::from_value(Value::Map(vec![
        (Value::from("later"), Value::from(1)),
        (Value::from("body"), Value::Nil),
        (Value::from("name_hash"), Value::Binary(vec![7; 10])),
        (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION)),
    ]))
    .expect("unknown keys are ignored and order does not matter");
    assert_eq!(with_extra.origin, origin);
    assert_eq!(with_extra.body, Value::Nil);

    let current = (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION));
    let malformed = [
        Value::Nil,
        Value::from("hello"),
        Value::Array(vec![Value::Binary(vec![7; 10]), Value::Nil]),
        Value::Map(vec![current.clone()]),
        Value::Map(vec![current.clone(), (Value::from("body"), Value::Nil)]),
        Value::Map(vec![
            current.clone(),
            (Value::from("name_hash"), Value::Binary(vec![7; 10])),
        ]),
        Value::Map(vec![
            current.clone(),
            (Value::from("name_hash"), Value::Binary(vec![7; 9])),
            (Value::from("body"), Value::Nil),
        ]),
        Value::Map(vec![
            current.clone(),
            (Value::from("name_hash"), Value::Binary(vec![7; 11])),
            (Value::from("body"), Value::Nil),
        ]),
        Value::Map(vec![
            current.clone(),
            (Value::from("name_hash"), Value::from("0707070707")),
            (Value::from("body"), Value::Nil),
        ]),
    ];
    for value in malformed {
        assert_eq!(
            Envelope::from_value(value.clone()).err(),
            Some(EnvelopeError::Malformed),
            "{value:?} must not read as an envelope"
        );
    }
}

/// The version is judged before anything else in the map, so a peer on another version
/// is told that even when the rest of its envelope would not pass either.
#[test]
fn envelope_without_a_supported_version_is_refused_before_its_origin_is_read() {
    let origin = (Value::from("name_hash"), Value::Binary(vec![7; 10]));
    let body = (Value::from("body"), Value::Nil);
    let cases = [
        (Value::Map(vec![origin.clone(), body.clone()]), None),
        (
            Value::Map(vec![
                (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION + 1)),
                origin.clone(),
                body.clone(),
            ]),
            Some(MESH_PROTOCOL_VERSION + 1),
        ),
        (
            Value::Map(vec![
                (Value::from("v"), Value::from("1")),
                origin.clone(),
                body.clone(),
            ]),
            None,
        ),
        (
            Value::Map(vec![
                (Value::from("v"), Value::from(0)),
                origin.clone(),
                body.clone(),
            ]),
            Some(0),
        ),
        (
            Value::Map(vec![
                (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION + 1)),
                (Value::from("name_hash"), Value::from("not binary")),
            ]),
            Some(MESH_PROTOCOL_VERSION + 1),
        ),
    ];
    for (value, found) in cases {
        assert_eq!(
            Envelope::from_value(value.clone()).err(),
            Some(EnvelopeError::UnsupportedVersion { found }),
            "{value:?}"
        );
    }
}

// Two real nodes over loopback TCP. Unix-only like the node tests: the loopback fixtures
// under `test_support` are only exercised on unix.
#[cfg(unix)]
mod network {
    use crate::mesh::test_support::network::*;

    use super::super::dispatch::{
        DispatchError, Dispatcher, FETCH_PATH, KNOCK_PATH, KNOWN_PATHS, KnockEvent,
        LoggingKnockSink, MAX_FETCH_RESPONSE_BYTES, MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH,
        ReservedPath, STATUS_PATH,
    };
    use super::super::error::{RefusalCode, RequestError};
    use super::super::frame::{Envelope, NAME_HASH_LEN, OriginName, PathHash, RequestId};
    use super::super::handler::{
        Admission, InboundRequest, LibraryHandler, MAX_CONCURRENT_INBOUND_REQUESTS, Reply,
        RequestHandler, Settlement,
    };
    use super::super::link;
    use super::super::link::{
        DEFAULT_REQUEST_TIMEOUT, Deadline, RequestOptions, SizeBranch, identify, open_link,
        request_on_link,
    };
    use super::request_frame;
    use crate::config::{ForkRekey, Session};
    use crate::mesh::announce::AnnounceAppData;
    use crate::mesh::identity::load_or_mint_identity;
    use crate::mesh::idle::{IdleNotify, NoticeOrigin};
    use crate::mesh::knock::{KnockIntro, KnockSurface};
    use crate::mesh::message::{OutboundPeer, PeerKind, is_received_reply, to_request_body};
    use crate::mesh::node::{DRAINED_ON_ABANDON, MeshSlot, SHUTDOWN_GRACE, fail_next_announce_of};
    use crate::mesh::notify::Source;
    use crate::mesh::peers::{PEER_TTL, PeerSighting, PeerTable};
    use crate::mesh::protocol::{MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION};
    use crate::mesh::session_destination_name;
    use crate::mesh::test_support::{
        INTEROP_TIMEOUT, LEGACY_LINK_MTU, POLL, TempDir, TestNode, TestNodeAttempt, TrustList,
        loopback_relay, mesh_paths, t_epoch, wait_until,
    };
    use crate::mesh::trust::{
        IdentityStanding, InstancePresence, KeyChange, Mark, Rule, TRUST_FILE_VERSION, TrustChange,
        TrustOptions, TrustStore,
    };
    use crate::mesh::{destination_address, hex_lower, mesh_config_dir, short};
    use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};

    use async_trait::async_trait;
    use parking_lot::Mutex;
    use rmpv::Value;
    use rns_transport::destination::link::{Link, LinkEvent, LinkEventData, LinkId};
    use rns_transport::destination::request::{
        RequestOptions as LibraryRequestOptions, ResponseFrame,
    };
    use rns_transport::destination::{DestinationDesc, SingleInputDestination};
    use rns_transport::hash::Hash;
    use rns_transport::identity::Identity;
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    use rns_transport::identity_bridge::to_transport_private_identity;
    use rns_transport::iface::tcp_client::TcpClient;
    use rns_transport::iface::tcp_server::TcpServer;
    use rns_transport::rand_core::{OsRng, RngCore};
    use rns_transport::resource::{LINK_PACKET_MDU, ResourceEvent, ResourceEventKind};
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Weak};
    use std::time::{Duration, Instant, SystemTime};
    use tokio::sync::broadcast;
    use tokio::task::JoinHandle;
    use tokio::time::{sleep, timeout};

    /// How long a request answered with a `MAX_FETCH_RESPONSE_BYTES` resource waits: the
    /// body compresses to a few parts, but the receiver still decompresses and assembles
    /// 4 MiB, and a loaded CI worker is given several times what idle loopback needs.
    const FETCH_TRANSFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

    /// A `Stall` whose parked handlers can all be let go at once: each answers
    /// `released` as soon as `release` is flipped, so a test can prove what a request
    /// dropped while the slots were full does once they are free again.
    pub(crate) struct ReleasableStall {
        pub(crate) entered: AtomicUsize,
        release: tokio::sync::watch::Receiver<bool>,
    }

    impl ReleasableStall {
        pub(crate) fn new() -> (Arc<Self>, tokio::sync::watch::Sender<bool>) {
            let (tx, release) = tokio::sync::watch::channel(false);
            let stall = Arc::new(Self {
                entered: AtomicUsize::new(0),
                release,
            });
            (stall, tx)
        }
    }

    #[async_trait]
    impl RequestHandler for ReleasableStall {
        fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
            Admission::Admit
        }

        async fn handle(&self, _request: InboundRequest) -> Reply {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let mut release = self.release.clone();
            release.wait_for(|released| *released).await.unwrap();
            Reply::Value(Value::from("released"))
        }
    }

    /// Puts the real dispatcher over `list` in front of `responder`, serving `TEST_PATH`
    /// with `recorder` and knocking into the returned spy.
    pub(crate) fn gate(
        responder: &Responder,
        recorder: Arc<Recorder>,
        list: &TrustList,
        tag: &str,
    ) -> Gate {
        let (trust, tmp) = list.open(tag);
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());
        assert!(dispatcher.register(TEST_PATH, recorder).unwrap().is_none());
        responder.adapter.set_handler(Arc::new(dispatcher));
        Gate { sink, _tmp: tmp }
    }

    pub(crate) struct Gate {
        pub(crate) sink: Arc<SpySink>,
        _tmp: TempDir,
    }

    pub(crate) fn assert_debug_logged_exactly(line: &str) {
        let debugs = debug_snapshot();
        assert!(
            debugs.iter().any(|message| message == line),
            "no debug message is {line:?}"
        );
    }

    /// Answers the request the responder `seen` with `bytes` sent as a resource, and
    /// returns once the responder can serve part requests for it.
    ///
    /// The transport registers the sender that answers part requests only after the
    /// advertisement has gone out (`track_prepared` fills `pending_outgoing`, and
    /// `confirm_outbound_dispatch` moves it to `outgoing` once the write has returned),
    /// and a part request that arrives in between is dropped unanswered
    /// (`[resource-diag] request_received ... sender_present=false`); the receiver's
    /// retries then leave through the path table and are dropped the same way the transport
    /// drops follow-up Resource advertisements, so the transfer never completes. Both ends
    /// of these tests live in one process on a loopback link, where a starved tokio worker
    /// lets the requester's first request overtake the responder's own continuation (macOS
    /// CI). Holding the requester's interface manager, which its inbound
    /// path takes before it reads a packet, until `send_response_resource` has returned
    /// keeps that first request behind the registration, without changing what either
    /// transport does afterwards.
    async fn answer_as_resource(
        responder: &Responder,
        requester: &Requester,
        seen: &Seen,
        bytes: Vec<u8>,
    ) -> Hash {
        let manager = requester.transport.iface_manager();
        let held = manager.lock().await;
        let hash = responder
            .transport
            .send_response_resource(
                &seen.link_id,
                seen.request_id.to_bytes().to_vec(),
                bytes,
                None,
            )
            .await
            .unwrap();
        drop(held);
        hash
    }

    /// A request frame for `/big` that encodes one byte over the cap, with a random body for
    /// the same reason as `incompressible_response_body`.
    fn oversize_request() -> Vec<u8> {
        let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES + 1 - REQUEST_FRAME_OVERHEAD];
        RngCore::fill_bytes(&mut OsRng, &mut random);
        let packed = request_frame("/big", Value::Binary(random)).encode();
        assert_eq!(packed.len(), MAX_REQUEST_PAYLOAD_BYTES + 1);
        packed
    }

    /// Waits for the receiver to answer the advertisement of `resource_hash` with a cancel,
    /// which the sender reports as `OutboundRejected`.
    async fn await_outbound_rejected(
        events: &mut broadcast::Receiver<ResourceEvent>,
        resource_hash: Hash,
    ) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("the receiver must refuse the oversize advertisement")
                .unwrap();
            if event.hash == resource_hash
                && matches!(event.kind, ResourceEventKind::OutboundRejected { .. })
            {
                return;
            }
        }
    }

    /// Waits for the receiver to take the first part of `resource_hash`, after which the
    /// transfer is one the sender's cancel reaches: a cancel ahead of the receiver's
    /// acceptance is dropped and the transfer completes anyway.
    async fn await_inbound_progress(
        events: &mut broadcast::Receiver<ResourceEvent>,
        resource_hash: Hash,
    ) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("the receiver must start on the response resource")
                .unwrap();
            if event.hash == resource_hash
                && matches!(
                    event.kind,
                    ResourceEventKind::Progress(_) | ResourceEventKind::SegmentComplete(_)
                )
            {
                return;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boundary_sizes_pick_packet_or_resource_for_the_request() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        // `rns_transport::resource::LINK_PACKET_MDU` is the link MDU at the legacy 500-byte
        // MTU both interfaces were given.
        let mdu = link.lock().await.link_mdu();
        assert_eq!(mdu, LINK_PACKET_MDU);
        assert_eq!(mdu, 431);
        drop(link);

        let matrix = [
            (mdu - 1, SizeBranch::Packet),
            (mdu, SizeBranch::Packet),
            (mdu + 1, SizeBranch::Resource),
        ];
        // The responder's handler sees no trace of which way a request travelled. The
        // library's sender-side resource events are the record of what it did, and the
        // requester's log line has to agree with them.
        for (target, expected) in matrix {
            let body = request_body_of_encoded_len(requester.origin, target);
            let mut resources = requester.transport.resource_events();
            let reply = requester
                .request(&desc, "/echo", body.clone())
                .await
                .unwrap();
            assert_eq!(reply, body, "a {target}-byte request frame echoes");
            let seen = recorder.last();
            assert_eq!(seen.path_hash, PathHash::of("/echo"));
            assert_eq!(
                request_went_as(&mut resources),
                expected,
                "the library sends a {target}-byte request frame as a {expected:?}"
            );
            assert!(
                request_sent_as(seen.request_id, "/echo", expected),
                "a {target}-byte request frame goes as a {expected:?}"
            );
        }
        for (target, _) in matrix {
            let body = response_body_of_encoded_len(target);
            recorder.queue(Script::Reply(Reply::Value(body.clone())));
            let mut resources = requester.transport.resource_events();
            let reply = requester.request(&desc, "/echo", Value::Nil).await.unwrap();
            assert_eq!(reply, body, "a {target}-byte response frame");
            assert_eq!(
                request_went_as(&mut resources),
                SizeBranch::Packet,
                "the library sends the Nil-bodied request as a packet whatever the response's size"
            );
            assert!(
                request_sent_as(recorder.last().request_id, "/echo", SizeBranch::Packet),
                "the Nil-bodied request goes as a packet whatever the response's size"
            );
        }

        let card = card();
        let card_len = request_frame("/card", card.clone()).encode().len();
        assert!(card_len > mdu, "the card frame is {card_len} bytes");
        let mut resources = requester.transport.resource_events();
        let reply = requester
            .request(&desc, "/card", card.clone())
            .await
            .unwrap();
        assert_eq!(reply, card);
        assert_eq!(request_went_as(&mut resources), SizeBranch::Resource);
        assert!(request_sent_as(
            recorder.last().request_id,
            "/card",
            SizeBranch::Resource
        ));

        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refusal_codes_arrive_as_distinct_errors() {
        let recorder = Arc::new(Recorder::default());
        recorder.queue(Script::Reply(Reply::Code(RefusalCode::NoIdentity)));
        recorder.queue(Script::Reply(Reply::Code(RefusalCode::NoAccess)));
        recorder.queue(Script::Reply(Reply::Value(Value::from(0xf0))));
        let (responder, requester, desc) = pair(recorder.clone()).await;

        let first = requester.request(&desc, "/sync", Value::Nil).await;
        let second = requester.request(&desc, "/sync", Value::Nil).await;
        let third = requester.request(&desc, "/sync", Value::Nil).await;

        assert_eq!(
            first.unwrap_err(),
            RequestError::Refused(RefusalCode::NoIdentity)
        );
        assert_eq!(
            second.unwrap_err(),
            RequestError::Refused(RefusalCode::NoAccess)
        );
        assert_eq!(
            third.unwrap_err(),
            RequestError::Refused(RefusalCode::NoIdentity),
            "a bare integer body equal to a code is the code, as LXMRouter reads it"
        );
        assert_eq!(recorder.seen_count(), 3);
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unanswered_request_times_out() {
        let recorder = Arc::new(Recorder::default());
        recorder.queue(Script::Hang);
        recorder.queue(Script::Reply(Reply::Silent));
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let options = RequestOptions {
            request_timeout: Duration::from_millis(500),
            ..RequestOptions::default()
        };

        for _ in 0..2 {
            let started = Instant::now();
            let err = link::request(
                &requester.transport,
                &requester.identity,
                &desc,
                "/slow",
                requester.envelope(Value::Nil),
                options,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                RequestError::Timeout {
                    path: "/slow".to_string(),
                    after: Duration::from_millis(500),
                }
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
        }
        assert_eq!(recorder.seen_count(), 2);

        let reply = requester
            .request(&desc, "/echo", Value::from("after"))
            .await
            .unwrap();
        assert_eq!(
            reply,
            Value::from("after"),
            "a hung handler must not stall the responder's event loop"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A responder that stops answering after its announce leaves each link request
    /// unanswered. Every link that runs out its activation is closed when the request
    /// fails, so the next request links afresh instead of being handed the dead link
    /// until the transport's own establishment timeout retires it; two requests sharing
    /// one such link both end in the activation timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_that_never_activates_is_closed_so_the_next_request_opens_a_fresh_one() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        responder.stop().await;
        let mut events = requester.transport.out_link_events();
        let options = RequestOptions {
            link_timeout: Duration::from_secs(1),
            ..RequestOptions::default()
        };
        let attempt = || {
            link::request(
                &requester.transport,
                &requester.identity,
                &desc,
                "/echo",
                requester.envelope(Value::Nil),
                options,
            )
        };
        let closed_links = |events: &mut broadcast::Receiver<LinkEventData>| {
            let mut closed = Vec::new();
            while let Ok(event) = events.try_recv() {
                if matches!(event.event, LinkEvent::Closed) {
                    closed.push(event.id);
                }
            }
            closed
        };

        let (first, second) = tokio::join!(attempt(), attempt());
        for err in [first.unwrap_err(), second.unwrap_err()] {
            assert!(
                matches!(err, RequestError::LinkActivationTimeout { .. }),
                "{err:?}"
            );
        }
        let closed_first = closed_links(&mut events);
        assert!(
            !closed_first.is_empty(),
            "the link that never activated must be closed when the request fails"
        );

        let err = attempt().await.unwrap_err();
        assert!(
            matches!(err, RequestError::LinkActivationTimeout { .. }),
            "{err:?}"
        );
        let closed_next = closed_links(&mut events);
        assert!(
            !closed_next.is_empty() && closed_next.iter().all(|id| !closed_first.contains(id)),
            "the second request must link afresh, not reuse {closed_first:?}: {closed_next:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
    }

    /// A pending link closed before it activates ends the request waiting on it at the
    /// close, as `LinkNotOpened` naming the close, rather than at the end of its link
    /// timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_closed_before_activation_fails_the_request_at_the_close() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        responder.stop().await;
        let pending = requester.transport.link(desc).await.unwrap();
        let held = Arc::strong_count(&pending);
        let options = RequestOptions {
            link_timeout: Duration::from_secs(30),
            ..RequestOptions::default()
        };
        let attempt = link::request(
            &requester.transport,
            &requester.identity,
            &desc,
            "/echo",
            requester.envelope(Value::Nil),
            options,
        );
        // The transport hands the request the same pending link, so the request holds it
        // once its count rises.
        let close = async {
            wait_until("the request to hold the pending link", || {
                Arc::strong_count(&pending) > held
            })
            .await;
            pending.lock().await.close();
        };
        let (outcome, ()) = tokio::join!(timeout(Duration::from_secs(5), attempt), close);

        let err = outcome
            .expect("the request ends at the close, not at its 30 s link timeout")
            .unwrap_err();
        assert!(
            matches!(&err, RequestError::LinkNotOpened(reason) if reason.contains("closed before activation")),
            "{err:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
    }

    /// A pending link the transport closes at its own establishment timeout, before the
    /// request's longer link timeout, ends the request at the close as the activation
    /// timeout the peer's silence is, reporting how long the wait actually ran.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_the_transport_times_out_first_fails_as_an_activation_timeout_at_the_close() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        responder.stop().await;
        let pending = requester.transport.link(desc).await.unwrap();
        pending
            .lock()
            .await
            .set_establishment_timeout(Duration::from_secs(1));
        let link_timeout = Duration::from_secs(30);
        let options = RequestOptions {
            link_timeout,
            ..RequestOptions::default()
        };

        let err = timeout(
            Duration::from_secs(10),
            link::request(
                &requester.transport,
                &requester.identity,
                &desc,
                "/echo",
                requester.envelope(Value::Nil),
                options,
            ),
        )
        .await
        .expect("the request ends at the transport's close, not at its 30 s link timeout")
        .unwrap_err();
        assert!(
            matches!(&err, RequestError::LinkActivationTimeout { after, .. } if *after < link_timeout),
            "{err:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
    }

    /// A waiter whose activation deadline runs out on a link another request has
    /// already brought up leaves that link open: the request in flight on it still gets
    /// its answer, and the next request is handed the same link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_shared_with_an_active_request_is_not_closed_when_another_waiters_deadline_runs_out()
     {
        let (stall, release) = ReleasableStall::new();
        let (responder, requester, desc) = pair(stall.clone()).await;
        let mut events = requester.transport.out_link_events();
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let in_flight = {
            let transport = requester.transport.clone();
            let link = link.clone();
            let data = requester.envelope(Value::Nil).into_value();
            tokio::spawn(async move {
                request_on_link(&transport, &link, "/slow", data, TRANSFER_REQUEST_TIMEOUT).await
            })
        };
        wait_until("the responder to hold the active request", || {
            stall.entered.load(Ordering::SeqCst) == 1
        })
        .await;

        link::close_if_never_activated(&link, "/echo", &desc.address_hash.to_hex_string()).await;

        release.send(true).unwrap();
        let reply = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply, Value::from("released"));
        while let Ok(event) = events.try_recv() {
            assert!(
                !(event.id == link_id && matches!(event.event, LinkEvent::Closed)),
                "the active link must stay open"
            );
        }
        let next = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        assert_eq!(*next.lock().await.id(), link_id);
        requester.stop().await;
        responder.stop().await;
    }

    /// Forwards each connection to `upstream`, holding what `upstream` sends back while
    /// `held` is set, so a link request reaches the responder but its proof waits.
    async fn holding_proxy(upstream: u16, held: Arc<AtomicBool>) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let held = held.clone();
                tokio::spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(("127.0.0.1", upstream)).await
                    else {
                        return;
                    };
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut server_read, mut server_write) = server.into_split();
                    tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                    });
                    let mut buf = vec![0u8; 16 * 1024];
                    loop {
                        let read = match server_read.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        while held.load(Ordering::SeqCst) {
                            sleep(Duration::from_millis(10)).await;
                        }
                        if client_write.write_all(&buf[..read]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    /// Two requests wait on one link that is still pending: one with 300 ms, one with
    /// 3 s. The link comes up at about one second. The short one fails on its own
    /// deadline but leaves the link alone, since the other still waits on it past that
    /// deadline, and the long one is handed the activated link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shorter_waiters_deadline_never_closes_a_pending_link_a_longer_waiter_holds() {
        let (stall, _release) = ReleasableStall::new();
        let responder = Responder::listen(stall, LEGACY_LINK_MTU).await;
        let held = Arc::new(AtomicBool::new(false));
        let proxy = holding_proxy(responder.port, held.clone()).await;
        let mut requester = Requester::connect(proxy, LEGACY_LINK_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;
        held.store(true, Ordering::SeqCst);

        let short_wait = Duration::from_millis(300);
        let short = {
            let transport = requester.transport.clone();
            tokio::spawn(async move {
                open_link(&transport, &desc, "/echo", Deadline::after(short_wait)).await
            })
        };
        sleep(Duration::from_millis(50)).await;
        let long = {
            let transport = requester.transport.clone();
            tokio::spawn(async move {
                open_link(
                    &transport,
                    &desc,
                    "/echo",
                    Deadline::after(Duration::from_secs(3)),
                )
                .await
            })
        };
        sleep(Duration::from_secs(1)).await;
        held.store(false, Ordering::SeqCst);

        let short = timeout(INTEROP_TIMEOUT, short).await.unwrap().unwrap();
        let err = short.err().expect("the shorter waiter's deadline runs out");
        assert!(
            matches!(err, RequestError::LinkActivationTimeout { after, .. } if after == short_wait),
            "{err:?}"
        );
        let long = timeout(INTEROP_TIMEOUT, long)
            .await
            .unwrap()
            .unwrap()
            .expect("the longer waiter is handed the link once it comes up");
        assert!(!long.lock().await.status().not_yet_active());
        requester.stop().await;
        responder.stop().await;
    }

    /// Opens fired at one destination at the same instant, as a path response wakes a
    /// message send and a status fetch together, are all handed the one link, which comes
    /// up long before their deadline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_opens_to_one_destination_share_one_link() {
        let (responder, requester, desc) = pair(Arc::new(Recorder::default())).await;
        let started = Instant::now();

        let opens: Vec<_> = (0..8)
            .map(|_| {
                let transport = requester.transport.clone();
                tokio::spawn(
                    async move { open_link(&transport, &desc, "/echo", link_deadline()).await },
                )
            })
            .collect();
        let mut links = Vec::new();
        for open in opens {
            let link = timeout(INTEROP_TIMEOUT, open)
                .await
                .unwrap()
                .unwrap()
                .expect("every concurrent open is handed a link");
            links.push(link);
        }

        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "the shared link came up only after {elapsed:?}"
        );
        assert!(
            links.iter().all(|link| Arc::ptr_eq(link, &links[0])),
            "every open must share one link"
        );
        assert!(!links[0].lock().await.status().not_yet_active());
        requester.stop().await;
        responder.stop().await;
    }

    /// The same, driven by a second request's own deadline: while an active request holds
    /// the link, a second `open_link` to the same session whose deadline runs out before
    /// it can read the link fails on that deadline alone. The link stays open, the request
    /// in flight on it still gets its answer, and the next request is handed the same link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_requests_deadline_running_out_never_closes_the_link_an_active_request_holds()
    {
        let (stall, release) = ReleasableStall::new();
        let (responder, requester, desc) = pair(stall.clone()).await;
        let mut events = requester.transport.out_link_events();
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let in_flight = {
            let transport = requester.transport.clone();
            let link = link.clone();
            let data = requester.envelope(Value::Nil).into_value();
            tokio::spawn(async move {
                request_on_link(&transport, &link, "/slow", data, TRANSFER_REQUEST_TIMEOUT).await
            })
        };
        wait_until("the responder to hold the active request", || {
            stall.entered.load(Ordering::SeqCst) == 1
        })
        .await;

        let second_deadline = Duration::from_millis(300);
        let second = {
            let held = link.lock().await;
            let second = timeout(
                INTEROP_TIMEOUT,
                open_link(
                    &requester.transport,
                    &desc,
                    "/echo",
                    Deadline::after(second_deadline),
                ),
            )
            .await
            .expect("the second request ends on its own deadline");
            drop(held);
            second
        };
        let err = second.err().expect("the second request's deadline ran out");
        assert!(
            matches!(err, RequestError::LinkActivationTimeout { after, .. } if after == second_deadline),
            "{err:?}"
        );

        release.send(true).unwrap();
        let reply = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply, Value::from("released"));
        while let Ok(event) = events.try_recv() {
            assert!(
                !(event.id == link_id && matches!(event.event, LinkEvent::Closed)),
                "the active link must stay open"
            );
        }
        let next = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        assert_eq!(*next.lock().await.id(), link_id);
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_reaches_the_handler_only_after_proof() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let transport = &requester.transport;
        let link = open_link(transport, &desc, "/who", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        request_on_link(
            transport,
            &link,
            "/who",
            Value::Nil,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        let unproven = recorder.last();
        assert_eq!(unproven.identity, None);

        identify(
            transport,
            &link,
            &requester.identity,
            "/who",
            link_deadline(),
        )
        .await
        .unwrap();
        wait_for_identity(&responder, link_id).await;
        request_on_link(
            transport,
            &link,
            "/who",
            Value::Nil,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        let proven = recorder.last();
        assert_eq!(
            proven.identity,
            Some(requester.identity.as_identity().address_hash)
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// The responder's destination is armed with the request cap, so the library refuses
    /// an oversize request at its advertisement: nothing of it transfers, the handler is
    /// never entered, and the link goes on serving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_request_resource_is_refused_at_its_advertisement() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        // The default TCP MTU so the transfer is a couple of segments rather than thousands.
        let responder = Responder::listen(recorder.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut requester = Requester::connect(responder.port, TcpClient::DEFAULT_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;
        let transport = &requester.transport;
        let link = open_link(transport, &desc, "/big", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let body = Value::Binary(vec![
            0xab;
            MAX_REQUEST_PAYLOAD_BYTES + 1 - REQUEST_FRAME_OVERHEAD
        ]);
        let packed = request_frame("/big", body).encode();
        assert_eq!(packed.len(), MAX_REQUEST_PAYLOAD_BYTES + 1);
        transport
            .send_request_resource(
                &link_id,
                RequestId::of_packed_request(&packed).to_bytes().to_vec(),
                packed,
                None,
            )
            .await
            .unwrap();

        wait_until("the library to refuse the oversize advertisement", || {
            library_refused_oversize_request(link_id)
        })
        .await;
        assert_eq!(recorder.seen_count(), 0);
        assert_eq!(responder.adapter.admitted_count(), 0);

        let reply = request_on_link(
            transport,
            &link,
            "/echo",
            Value::from("after"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(reply, Value::from("after"));
        assert_eq!(recorder.seen_count(), 1);
        requester.stop().await;
        responder.stop().await;
    }

    /// The response cap is the library's, armed per path when the request is sent: a
    /// `/status` response well over `MAX_REQUEST_PAYLOAD_BYTES` fails the request as an
    /// oversize response at its advertisement, naming the cap only (the library never
    /// reports the size of a response it refuses); a `/fetch`
    /// response one byte over that cap, under that path's own bound, is delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_response_cap_is_armed_per_path_and_held_by_the_library() {
        let recorder = Arc::new(Recorder::default());
        let responder = Responder::listen(recorder.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut requester = Requester::connect(responder.port, TcpClient::DEFAULT_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;

        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            STATUS_PATH,
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let well_over = MAX_REQUEST_PAYLOAD_BYTES + 500;
        answer_as_resource(
            &responder,
            &requester,
            &seen,
            response_frame_of(
                seen.request_id,
                compressible_body_framing_to(well_over),
                well_over,
            ),
        )
        .await;
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        assert_eq!(
            result.unwrap_err(),
            RequestError::ResponseOversize {
                max: MAX_REQUEST_PAYLOAD_BYTES,
            }
        );

        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            FETCH_PATH,
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let body = compressible_response_body(MAX_REQUEST_PAYLOAD_BYTES);
        answer_as_resource(
            &responder,
            &requester,
            &seen,
            oversize_response(seen.request_id, body.clone(), MAX_REQUEST_PAYLOAD_BYTES),
        )
        .await;
        let reply = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply, Value::Binary(body));
        requester.stop().await;
        responder.stop().await;
    }

    /// The request cap is Coyote's own and sits before the wire: a request frame over
    /// `MAX_REQUEST_PAYLOAD_BYTES` fails as `Oversize` naming its length and the cap, the
    /// responder never sees it, the library never has to refuse it, nothing is logged as
    /// sent, and the link goes on serving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_over_cap_request_never_touches_the_wire_and_the_link_goes_on_serving() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/big", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let body = Value::Binary(vec![0xab; MAX_REQUEST_PAYLOAD_BYTES]);
        let expected_len =
            Link::request_payload("/big", requester.envelope(body.clone()).into_value())
                .unwrap()
                .packed
                .len();
        assert!(expected_len > MAX_REQUEST_PAYLOAD_BYTES);
        let err = request_on(&requester, &link, "/big", body, DEFAULT_REQUEST_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            RequestError::Oversize {
                len: expected_len,
                max: MAX_REQUEST_PAYLOAD_BYTES,
            }
        );
        assert_eq!(recorder.seen_count(), 0, "the responder never saw it");
        assert_eq!(responder.adapter.admitted_count(), 0);
        assert!(
            library_request_refusal_on(link_id).is_none(),
            "the library never had an advertisement to refuse"
        );
        assert!(
            !debug_snapshot()
                .iter()
                .any(|line| line.starts_with("Sending mesh request") && line.contains(" for /big ")),
            "nothing was logged as sent for /big"
        );

        let reply = request_on(
            &requester,
            &link,
            "/echo",
            Value::from("after"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(reply, Value::from("after"));
        assert_eq!(recorder.seen_count(), 1);
        requester.stop().await;
        responder.stop().await;
    }

    /// A `/fetch` response past that path's own bound fails as `ResponseOversize` naming the
    /// fetch cap, not the general one. The library records no size for an advertisement it
    /// refuses, so only the cap is named.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_response_past_its_own_bound_is_oversize_naming_the_fetch_cap() {
        let recorder = Arc::new(Recorder::default());
        let responder = Responder::listen(recorder.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut requester = Requester::connect(responder.port, TcpClient::DEFAULT_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;

        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            FETCH_PATH,
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let bytes = ResponseFrame::new(
            seen.request_id,
            Value::Binary(compressible_response_body(MAX_FETCH_RESPONSE_BYTES + 1)),
        )
        .encode();
        assert_eq!(bytes.len(), MAX_FETCH_RESPONSE_BYTES + 2);
        answer_as_resource(&responder, &requester, &seen, bytes).await;
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        match result.unwrap_err() {
            RequestError::ResponseOversize { max } => {
                assert_eq!(max, MAX_FETCH_RESPONSE_BYTES, "the fetch cap is named");
            }
            other => panic!("expected an oversize response, got {other:?}"),
        }

        let reply = requester
            .request(&desc, "/echo", Value::from("after"))
            .await
            .unwrap();
        assert_eq!(reply, Value::from("after"), "the link goes on serving");
        requester.stop().await;
        responder.stop().await;
    }

    /// Two requests in flight on one link, answered in the opposite order to the one they
    /// were sent in, each resolve with their own answer: correlation is by request id,
    /// never by arrival order or by link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_requests_in_flight_on_one_link_each_get_their_own_answer_whatever_the_order() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        recorder.queue(Script::Hang);
        recorder.queue(Script::Hang);
        let before = recorder.seen_count();

        let in_flight: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|body| {
                let transport = requester.transport.clone();
                let link = link.clone();
                let data = requester.envelope(Value::from(body)).into_value();
                tokio::spawn(async move {
                    request_on_link(&transport, &link, "/slow", data, TRANSFER_REQUEST_TIMEOUT)
                        .await
                })
            })
            .collect();
        wait_until("the responder to hold both requests", || {
            recorder.seen_count() == before + 2
        })
        .await;
        let seen: Vec<Seen> = recorder.seen.lock().clone();
        let bodies: Vec<Value> = recorder.bodies.lock().clone();
        assert_eq!(seen[0].link_id, seen[1].link_id, "one link carried both");
        assert_ne!(seen[0].request_id, seen[1].request_id);
        let index_of = |body: &str| {
            bodies
                .iter()
                .position(|seen_body| seen_body == &Value::from(body))
                .unwrap_or_else(|| panic!("the responder saw {body:?}"))
        };
        let (first, second) = (index_of("first"), index_of("second"));

        // The later request is answered first.
        for (index, answer) in [(second, "second-answer"), (first, "first-answer")] {
            let bytes = ResponseFrame::new(seen[index].request_id, Value::from(answer)).encode();
            answer_as_resource(&responder, &requester, &seen[index], bytes).await;
        }
        let mut replies = Vec::new();
        for task in in_flight {
            replies.push(
                timeout(INTEROP_TIMEOUT, task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(
            replies,
            vec![Value::from("first-answer"), Value::from("second-answer")]
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A request whose future is dropped mid-flight leaves nothing behind on the link: the
    /// next request on the same link is served at once, and when the responder later
    /// answers the dropped request its answer reaches nobody, least of all a request that
    /// is still waiting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_dropped_mid_flight_leaves_its_link_serving_and_its_late_answer_reaches_nobody()
     {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        let spawn_on_link = |body: &str| {
            let transport = requester.transport.clone();
            let link = link.clone();
            let data = requester.envelope(Value::from(body)).into_value();
            tokio::spawn(async move {
                request_on_link(&transport, &link, "/slow", data, TRANSFER_REQUEST_TIMEOUT).await
            })
        };

        recorder.queue(Script::Hang);
        let before = recorder.seen_count();
        let dropped = spawn_on_link("dropped");
        wait_until(
            "the responder to hold the request about to be dropped",
            || recorder.seen_count() > before,
        )
        .await;
        let dropped_seen = recorder.last();
        dropped.abort();
        assert!(dropped.await.unwrap_err().is_cancelled());

        let reply = request_on(
            &requester,
            &link,
            "/echo",
            Value::from("next"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(reply, Value::from("next"), "the same link serves at once");
        assert_eq!(recorder.last().link_id, dropped_seen.link_id);

        recorder.queue(Script::Hang);
        let before = recorder.seen_count();
        let waiting = spawn_on_link("waiting");
        wait_until("the responder to hold the waiting request", || {
            recorder.seen_count() > before
        })
        .await;
        let waiting_seen = recorder.last();
        assert_ne!(waiting_seen.request_id, dropped_seen.request_id);

        // The late answer to the dropped request goes out while another request waits on
        // the same link; only then is the waiting one answered.
        let late = ResponseFrame::new(dropped_seen.request_id, Value::from("late")).encode();
        answer_as_resource(&responder, &requester, &dropped_seen, late).await;
        sleep(Duration::from_millis(500)).await;
        assert!(
            !waiting.is_finished(),
            "the late answer must not resolve the waiting request"
        );
        let own = ResponseFrame::new(waiting_seen.request_id, Value::from("own")).encode();
        answer_as_resource(&responder, &requester, &waiting_seen, own).await;
        let reply = timeout(INTEROP_TIMEOUT, waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply, Value::from("own"));
        requester.stop().await;
        responder.stop().await;
    }

    /// A request the responder refuses at its advertisement fails as `Send` when the
    /// refusal lands, not when the request would have timed out. The responder's
    /// destination is armed with a request cap under Coyote's, so a frame under Coyote's
    /// pre-send cap but over the responder's travels as a resource and is refused there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_the_responder_refuses_fails_as_send_at_once() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        responder
            .dest
            .lock()
            .await
            .set_max_request_size(64)
            .unwrap();
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let asked = Instant::now();
        let err = request_on(
            &requester,
            &link,
            "/echo",
            Value::Binary(vec![0xab; 2048]),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        let refused_in = asked.elapsed();
        assert!(matches!(err, RequestError::Send(_)), "{err:?}");
        assert!(
            refused_in < SHORT_REQUEST_TIMEOUT / 2,
            "the refusal took {refused_in:?}"
        );
        assert_eq!(recorder.seen_count(), 0, "no handler ran");
        assert!(
            library_request_refusal_on(link_id).is_some(),
            "the library refused the request at its advertisement"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A link that closes under a request in flight fails it as `LinkClosed` and nothing
    /// else: the budget is long enough that a timeout cannot stand in for it. The
    /// requester's side of the link is closed the way the library's watchdog or the peer's
    /// teardown closes it, with the pending request still on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_closed_under_a_request_in_flight_fails_it_as_link_closed() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        recorder.queue(Script::Hang);
        let before = recorder.seen_count();
        let in_flight = {
            let transport = requester.transport.clone();
            let link = link.clone();
            let data = requester.envelope(Value::Nil).into_value();
            tokio::spawn(async move {
                request_on_link(&transport, &link, "/slow", data, DEFAULT_REQUEST_TIMEOUT).await
            })
        };
        wait_until("the responder to hold the request", || {
            recorder.seen_count() > before
        })
        .await;

        let closing = Instant::now();
        link.lock().await.close();
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        let failed_in = closing.elapsed();
        assert_eq!(result.unwrap_err(), RequestError::LinkClosed);
        assert!(
            failed_in < SHORT_REQUEST_TIMEOUT,
            "the request outlived its link by {failed_in:?}"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A response resource that fails under a request in flight fails it as `LinkDropped`,
    /// and does so when the transfer fails rather than when the request's budget runs
    /// out: the budget is long enough that a timeout cannot
    /// stand in for it. The responder cancels its own outbound once the requester has
    /// taken a first part of it, which is how a peer that gives up mid-transfer looks from
    /// here. The body is random so it compresses to nothing and crosses as many parts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_response_resource_that_fails_mid_transfer_fails_the_request_as_link_dropped() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            "/slow",
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
        RngCore::fill_bytes(&mut OsRng, &mut random);
        let bytes = ResponseFrame::new(seen.request_id, Value::Binary(random)).encode();
        assert!(bytes.len() <= MAX_REQUEST_PAYLOAD_BYTES);
        let mut events = requester.transport.resource_events();
        let hash = answer_as_resource(&responder, &requester, &seen, bytes).await;
        await_inbound_progress(&mut events, hash).await;

        let cancelling = Instant::now();
        let cancelled = responder
            .transport
            .cancel_resource(&seen.link_id, hash)
            .await
            .unwrap();
        assert!(cancelled, "the response was still being sent");
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        let failed_in = cancelling.elapsed();
        assert_eq!(result.unwrap_err(), RequestError::LinkDropped);
        assert!(
            failed_in < TRANSFER_REQUEST_TIMEOUT / 2,
            "the request outlived its response resource by {failed_in:?}"
        );
        requester.stop().await;
        responder.stop().await;
    }

    mod no_answer_tests {
        use super::*;

        /// A peer that serves the request but whose answer is still arriving when the
        /// request's time runs out has not stayed silent, so the request ends as an
        /// incomplete response, never as the `Timeout` that reads as distrust. The
        /// recorder serves every identity, as a peer that trusts this one does; holding
        /// the responder's interface manager once the first part has landed keeps its
        /// inbound path from reading the part requests, so the transfer stalls.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_trusted_peer_whose_answer_is_still_arriving_is_not_silence() {
            let recorder = Arc::new(Recorder::default());
            let (responder, requester, desc) = pair(recorder.clone()).await;
            let (in_flight, seen) = hanging_request(&requester, &recorder, &desc).await;
            let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
            RngCore::fill_bytes(&mut OsRng, &mut random);
            let bytes = ResponseFrame::new(seen.request_id, Value::Binary(random)).encode();
            let mut events = requester.transport.resource_events();
            let hash = answer_as_resource(&responder, &requester, &seen, bytes).await;
            await_inbound_progress(&mut events, hash).await;

            let manager = responder.transport.iface_manager();
            let held = manager.lock().await;
            let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
            drop(held);

            assert_eq!(
                result.unwrap_err(),
                RequestError::ResponseIncomplete {
                    path: "/slow".to_string(),
                    after: SHORT_REQUEST_TIMEOUT,
                }
            );
            requester.stop().await;
            responder.stop().await;
        }
    }

    mod request_upload_tests {
        use super::*;

        /// A request too large for one packet goes out as a resource. While the peer has
        /// not taken the whole of it, the peer cannot have answered, so a wait that runs
        /// out then is the request's own transfer falling short, never the `Timeout`
        /// that reads as distrust. Holding the responder's interface manager keeps its
        /// inbound path from reading the advertisement, so the upload never completes.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_request_whose_upload_never_completes_is_not_silence() {
            let recorder = Arc::new(Recorder::default());
            let (responder, requester, desc) = pair(recorder.clone()).await;
            let link = identified_link(&requester, &responder, &desc).await;
            let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
            RngCore::fill_bytes(&mut OsRng, &mut random);
            let before = recorder.seen_count();

            let manager = responder.transport.iface_manager();
            let held = manager.lock().await;
            let result = timeout(
                INTEROP_TIMEOUT,
                request_on(
                    &requester,
                    &link,
                    "/slow",
                    Value::Binary(random),
                    SHORT_REQUEST_TIMEOUT,
                ),
            )
            .await
            .unwrap();
            drop(held);

            assert_eq!(
                result.unwrap_err(),
                RequestError::RequestIncomplete {
                    path: "/slow".to_string(),
                    after: SHORT_REQUEST_TIMEOUT,
                }
            );
            assert_eq!(recorder.seen_count(), before, "the handler never had it");
            requester.stop().await;
            responder.stop().await;
        }
    }

    /// A reply resource that fails mid-transfer takes down the one request it answered
    /// and nothing else: the requester's next request to the same peer reuses the same
    /// link and is answered, and the responder saw both requests over that link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_reply_resource_leaves_its_link_serving_the_next_request() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            "/slow",
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
        RngCore::fill_bytes(&mut OsRng, &mut random);
        let bytes = ResponseFrame::new(seen.request_id, Value::Binary(random)).encode();
        let mut events = requester.transport.resource_events();
        let hash = answer_as_resource(&responder, &requester, &seen, bytes).await;
        await_inbound_progress(&mut events, hash).await;
        assert!(
            responder
                .transport
                .cancel_resource(&seen.link_id, hash)
                .await
                .unwrap()
        );
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        assert!(
            matches!(result, Err(RequestError::LinkDropped)),
            "{result:?}"
        );

        let echoed = requester
            .request(&desc, "/echo", Value::from("after"))
            .await
            .unwrap();
        assert_eq!(echoed, Value::from("after"));
        let next = recorder.last();
        assert_eq!(
            next.link_id, seen.link_id,
            "the next request reused the link"
        );
        assert_eq!(recorder.seen_count(), 2, "the failed reply and the echo");
        requester.stop().await;
        responder.stop().await;
    }

    /// The `/fetch` bound is inclusive on the requester's side: a response frame of
    /// exactly `MAX_FETCH_RESPONSE_BYTES` is delivered byte for byte, and one of a byte
    /// more fails as `ResponseOversize` naming that cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_response_at_its_bound_is_delivered_and_one_byte_over_is_oversize() {
        let recorder = Arc::new(Recorder::default());
        let responder = Responder::listen(recorder.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut requester = Requester::connect(responder.port, TcpClient::DEFAULT_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;

        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            FETCH_PATH,
            FETCH_TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        let body = compressible_body_framing_to(MAX_FETCH_RESPONSE_BYTES);
        answer_as_resource(
            &responder,
            &requester,
            &seen,
            response_frame_of(seen.request_id, body.clone(), MAX_FETCH_RESPONSE_BYTES),
        )
        .await;
        let reply = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            reply == Value::Binary(body),
            "a response on the bound arrives byte for byte"
        );

        let (in_flight, seen) = hanging_request_on(
            &requester,
            &recorder,
            &desc,
            FETCH_PATH,
            FETCH_TRANSFER_REQUEST_TIMEOUT,
        )
        .await;
        answer_as_resource(
            &responder,
            &requester,
            &seen,
            oversize_response(
                seen.request_id,
                compressible_response_body(MAX_FETCH_RESPONSE_BYTES),
                MAX_FETCH_RESPONSE_BYTES,
            ),
        )
        .await;
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        assert_eq!(
            result.unwrap_err(),
            RequestError::ResponseOversize {
                max: MAX_FETCH_RESPONSE_BYTES,
            }
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// Every way a settled reply can fail to go out ends the same: the settlement is
    /// dropped unsent and one warn says why, under the request's id. A reply whose frame
    /// is one byte over the destination's response cap is refused by the library, which
    /// warns itself, while one exactly on the cap is sent; every other failure reaches the
    /// adapter as the response outcome the library resolved, and the adapter warns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_settled_reply_is_sent_once_delivered_and_dropped_unsent_when_it_cannot_go_out() {
        install_log_collector();
        struct Flags {
            sent: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
        }
        impl Settlement for Flags {
            fn sent(self: Box<Self>) {
                self.sent.store(true, Ordering::SeqCst);
            }
        }
        impl Drop for Flags {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        /// Answers with the armed reply once released, so the test can act on the link
        /// while the handler holds the reply.
        #[derive(Default)]
        struct HoldReply {
            reply: Mutex<Option<Reply>>,
            release: tokio::sync::Notify,
            entered: AtomicUsize,
            last: Mutex<Option<(LinkId, RequestId)>>,
        }
        #[async_trait]
        impl RequestHandler for HoldReply {
            fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
                Admission::Admit
            }

            async fn handle(&self, request: InboundRequest) -> Reply {
                *self.last.lock() = Some((request.link_id, request.request_id));
                self.entered.fetch_add(1, Ordering::SeqCst);
                self.release.notified().await;
                self.reply.lock().take().unwrap_or(Reply::Silent)
            }
        }
        impl HoldReply {
            /// Sends `requester`'s next `/echo` on a short deadline and waits until this
            /// handler holds its reply, returning the request still in flight with the
            /// link and request id the handler saw.
            async fn hold(
                &self,
                requester: &Requester,
                desc: &DestinationDesc,
            ) -> (JoinHandle<Result<Value, RequestError>>, LinkId, RequestId) {
                let entered = self.entered.load(Ordering::SeqCst);
                let (transport, identity, desc) = (
                    requester.transport.clone(),
                    requester.identity.clone(),
                    *desc,
                );
                let envelope = requester.envelope(Value::Nil);
                let in_flight = tokio::spawn(async move {
                    link::request(
                        &transport,
                        &identity,
                        &desc,
                        "/echo",
                        envelope,
                        short_options(),
                    )
                    .await
                });
                wait_until("the handler to hold the reply", || {
                    self.entered.load(Ordering::SeqCst) > entered
                })
                .await;
                let (link_id, request_id) = self.last.lock().unwrap();
                (in_flight, link_id, request_id)
            }
        }
        let handler = Arc::new(HoldReply::default());
        let (responder, requester, desc) = pair(handler.clone()).await;
        let settled = |value: Value| {
            let sent = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let reply = Reply::Settled {
                value,
                settlement: Box::new(Flags {
                    sent: sent.clone(),
                    dropped: dropped.clone(),
                }),
            };
            (reply, sent, dropped)
        };

        // A reply that fits a packet is settled once the packet is on the interface.
        let (reply, sent, dropped) = settled(Value::from("settled"));
        *handler.reply.lock() = Some(reply);
        handler.release.notify_one();
        let outcome = requester.request(&desc, "/echo", Value::Nil).await.unwrap();
        assert_eq!(outcome, Value::from("settled"));
        assert!(sent.load(Ordering::SeqCst));
        assert!(
            dropped.load(Ordering::SeqCst),
            "`sent` consumes the settlement"
        );

        // A reply over the link MDU travels as a resource and is settled by the transfer's
        // outcome, which can land after the requester has read the reply.
        let card = card();
        let (reply, sent, dropped) = settled(card.clone());
        *handler.reply.lock() = Some(reply);
        handler.release.notify_one();
        let outcome = requester.request(&desc, "/echo", Value::Nil).await.unwrap();
        assert_eq!(outcome, card);
        wait_until("the completed transfer to settle the reply", || {
            sent.load(Ordering::SeqCst)
        })
        .await;
        assert!(dropped.load(Ordering::SeqCst));

        // The destination's response cap is inclusive and measures the response frame,
        // request id included: a frame of exactly `MAX_FETCH_RESPONSE_BYTES` goes out and
        // the settlement reads sent. The library's own request is used so the requester
        // takes a reply that size on `/echo`.
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let entered = handler.entered.load(Ordering::SeqCst);
        let taking_the_bound = LibraryRequestOptions::default()
            .with_timeout(FETCH_TRANSFER_REQUEST_TIMEOUT)
            .with_max_response_size(MAX_FETCH_RESPONSE_BYTES);
        let receipt = requester
            .transport
            .request(
                &link_id,
                "/echo",
                requester.envelope(Value::Nil).into_value(),
                taking_the_bound,
            )
            .await
            .unwrap();
        wait_until("the handler to hold the reply", || {
            handler.entered.load(Ordering::SeqCst) > entered
        })
        .await;
        let (_, request_id) = handler.last.lock().unwrap();
        let body = compressible_body_framing_to(MAX_FETCH_RESPONSE_BYTES);
        response_frame_of(request_id, body.clone(), MAX_FETCH_RESPONSE_BYTES);
        let (reply, sent, dropped) = settled(Value::Binary(body.clone()));
        *handler.reply.lock() = Some(reply);
        handler.release.notify_one();
        let response = timeout(FETCH_TRANSFER_REQUEST_TIMEOUT, receipt.response())
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.value() == Some(&Value::Binary(body)),
            "a reply on the bound arrives byte for byte"
        );
        wait_until("the completed transfer to settle the reply", || {
            sent.load(Ordering::SeqCst)
        })
        .await;
        assert!(dropped.load(Ordering::SeqCst));

        // A frame one byte over is refused by the library under the same cap before it
        // costs a transfer: one warn, no second from the adapter, and the settlement
        // dropped unsent.
        let (in_flight, link_id, request_id) = handler.hold(&requester, &desc).await;
        let body = compressible_body_framing_to(MAX_FETCH_RESPONSE_BYTES + 1);
        let encoded =
            response_frame_of(request_id, body.clone(), MAX_FETCH_RESPONSE_BYTES + 1).len();
        let (reply, sent, dropped) = settled(Value::Binary(body));
        *handler.reply.lock() = Some(reply);
        handler.release.notify_one();
        let refused = format!(
            "tp: response {request_id} on link {link_id} refused, {encoded}B exceeds the destination response limit {MAX_FETCH_RESPONSE_BYTES}B"
        );
        wait_until("the unsent settlement to be dropped", || {
            dropped.load(Ordering::SeqCst)
        })
        .await;
        assert!(!sent.load(Ordering::SeqCst));
        let told = format!(
            "Mesh response {request_id} on link {} was refused: it is {encoded} bytes and the response cap is {MAX_FETCH_RESPONSE_BYTES} bytes",
            link_id.to_hex_string()
        );
        assert!(
            debug_snapshot().contains(&told),
            "the adapter names the frame's length and the cap: {:?}",
            debug_snapshot()
        );
        let about_this_reply: Vec<String> = warn_snapshot()
            .into_iter()
            .filter(|message| message.contains(&request_id.to_string()))
            .collect();
        assert_eq!(about_this_reply, vec![refused]);
        assert_eq!(
            timeout(SHORT_REQUEST_TIMEOUT * 2, in_flight)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err(),
            timed_out("/echo"),
            "the requester hears nothing"
        );

        // The link is torn down while the handler holds its reply; the library finds no
        // link to send on, the outcome is `NotSent` and the settlement is dropped unsent.
        let (reply, sent, dropped) = settled(Value::from("too late"));
        *handler.reply.lock() = Some(reply);
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let entered = handler.entered.load(Ordering::SeqCst);
        let in_flight = {
            let (transport, origin, link) =
                (requester.transport.clone(), requester.origin, link.clone());
            tokio::spawn(async move {
                request_on_link(
                    &transport,
                    &link,
                    "/echo",
                    Envelope::new(origin, Value::Nil).into_value(),
                    SHORT_REQUEST_TIMEOUT,
                )
                .await
            })
        };
        wait_until("the handler to hold the reply", || {
            handler.entered.load(Ordering::SeqCst) > entered
        })
        .await;
        let (seen_link, seen_request) = handler.last.lock().unwrap();
        assert_eq!(seen_link, link_id);
        let teardown = link
            .lock()
            .await
            .teardown()
            .expect("an active link builds a teardown");
        requester
            .transport
            .send_link_packet_on_bound_iface(&link, teardown)
            .await;
        let forgotten = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        while responder.transport.find_in_link(&link_id).await.is_some() {
            assert!(
                tokio::time::Instant::now() < forgotten,
                "timed out waiting for the responder to drop the torn-down link"
            );
            sleep(POLL).await;
        }
        handler.release.notify_one();
        assert!(in_flight.await.unwrap().is_err());
        let warned = format!(
            "Mesh response {seen_request} on link {} did not complete: NotSent",
            link_id.to_hex_string()
        );
        wait_until("the adapter to give up on the reply", || {
            warn_snapshot().iter().any(|message| message == &warned)
        })
        .await;
        assert!(!sent.load(Ordering::SeqCst));
        // The unsent settlement is dropped on a blocking thread, a moment after the warning.
        wait_until("the unsent settlement to be dropped", || {
            dropped.load(Ordering::SeqCst)
        })
        .await;

        // The peer's side of the link is closed but not yet swept from the transport's
        // table: the link is still found, and the library still sends nothing on it. The
        // requester's own link is closed by the teardown above, so this opens a fresh one.
        let (reply, sent, dropped) = settled(Value::from("closed"));
        *handler.reply.lock() = Some(reply);
        let (in_flight, link_id, request_id) = handler.hold(&requester, &desc).await;
        let closed = responder.transport.find_in_link(&link_id).await.unwrap();
        closed.lock().await.close();
        assert!(
            responder.transport.find_in_link(&link_id).await.is_some(),
            "the closed link stays tabled until the library's sweep"
        );
        handler.release.notify_one();
        let warned = format!(
            "Mesh response {request_id} on link {} did not complete: NotSent",
            link_id.to_hex_string()
        );
        wait_until("the adapter to give up on the closed link", || {
            warn_snapshot().iter().any(|message| message == &warned)
        })
        .await;
        assert!(!sent.load(Ordering::SeqCst));
        wait_until("the unsent settlement to be dropped", || {
            dropped.load(Ordering::SeqCst)
        })
        .await;
        in_flight.abort();

        // A requester that takes no reply over its own size limit refuses the resource at
        // its advertisement; the transfer ends rejected on this side and the settlement is
        // dropped unsent. The library's own request is used because Coyote's helper fixes
        // the cap per path; this one picks a 64-byte cap the card is well over. The
        // requester's side of the link closed above is still active and would be reused,
        // so it is closed first and a fresh link opened.
        let (reply, sent, dropped) = settled(card.clone());
        *handler.reply.lock() = Some(reply);
        requester
            .transport
            .find_out_link(&link_id)
            .await
            .expect("the requester still holds its side of the closed link")
            .lock()
            .await
            .close();
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let entered = handler.entered.load(Ordering::SeqCst);
        let refusing = LibraryRequestOptions::default()
            .with_timeout(SHORT_REQUEST_TIMEOUT)
            .with_max_response_size(64);
        requester
            .transport
            .request(
                &link_id,
                "/echo",
                requester.envelope(Value::Nil).into_value(),
                refusing,
            )
            .await
            .unwrap();
        wait_until("the handler to hold the reply", || {
            handler.entered.load(Ordering::SeqCst) > entered
        })
        .await;
        let (_, request_id) = handler.last.lock().unwrap();
        handler.release.notify_one();
        let warned = format!(
            "Mesh response {request_id} on link {} did not complete: Resource(Rejected(PeerCancelled))",
            link_id.to_hex_string()
        );
        wait_until("the rejected transfer to give up on the reply", || {
            warn_snapshot().iter().any(|message| message == &warned)
        })
        .await;
        assert!(!sent.load(Ordering::SeqCst));
        wait_until("the unsent settlement to be dropped", || {
            dropped.load(Ordering::SeqCst)
        })
        .await;

        requester.stop().await;
        responder.stop().await;
    }

    /// The response cap the node arms holds for a plain `Reply::Value` too: a frame one
    /// byte over `MAX_FETCH_RESPONSE_BYTES` draws exactly one library refusal warn and
    /// nothing is sent, so the requester times out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_value_reply_over_the_response_cap_is_refused_by_the_library_and_never_sent() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let body = Value::Binary(compressible_body_framing_to(MAX_FETCH_RESPONSE_BYTES + 1));
        recorder.queue(Script::Reply(Reply::Value(body.clone())));
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let in_flight = {
            let (transport, identity) = (requester.transport.clone(), requester.identity.clone());
            let envelope = requester.envelope(Value::Nil);
            tokio::spawn(async move {
                link::request(
                    &transport,
                    &identity,
                    &desc,
                    "/echo",
                    envelope,
                    short_options(),
                )
                .await
            })
        };
        wait_until("the handler to see the request", || {
            recorder.seen_count() == 1
        })
        .await;
        let Seen {
            link_id,
            request_id,
            ..
        } = recorder.last();
        let encoded = ResponseFrame::new(request_id, body).encode().len();
        assert_eq!(encoded, MAX_FETCH_RESPONSE_BYTES + 1);
        let refused = format!(
            "tp: response {request_id} on link {link_id} refused, {encoded}B exceeds the destination response limit {MAX_FETCH_RESPONSE_BYTES}B"
        );
        wait_until("the library to refuse the reply", || {
            warn_snapshot().iter().any(|message| message == &refused)
        })
        .await;
        assert_eq!(
            timeout(SHORT_REQUEST_TIMEOUT * 2, in_flight)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err(),
            timed_out("/echo"),
            "the requester hears nothing"
        );
        let about_this_reply: Vec<String> = warn_snapshot()
            .into_iter()
            .filter(|message| message.contains(&request_id.to_string()))
            .collect();
        assert_eq!(about_this_reply, vec![refused]);
        requester.stop().await;
        responder.stop().await;
    }

    /// The end-to-end refusal targets the destination registered at start: node B's
    /// transport holds a second announce on an interface this young (the library's announce
    /// ingress control), so it never learns the fork's destination within the test, and the
    /// rekey deregisters the original. The getter alone pins the rekey path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_runtime_arms_the_inbound_request_cap_and_the_library_refuses_an_oversize_request()
    {
        install_log_collector();
        let pair = NodePair::start("request-runtime-capped").await;
        assert_eq!(
            pair.node_a.max_request_size().await,
            Some(MAX_REQUEST_PAYLOAD_BYTES),
            "the destination registered at start must carry the request cap"
        );

        let transport_b = &pair.responder.transport;
        let link = open_link(transport_b, &pair.a_desc, "/big", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let mut events = transport_b.resource_events();
        let packed = oversize_request();
        let resource_hash = transport_b
            .send_request_resource(
                &link_id,
                RequestId::of_packed_request(&packed).to_bytes().to_vec(),
                packed,
                None,
            )
            .await
            .unwrap();
        await_outbound_rejected(&mut events, resource_hash).await;
        assert_eq!(
            pair.recorder_a.seen_count(),
            0,
            "nothing reached the handler"
        );
        assert!(
            library_refused_oversize_request(link_id),
            "the library refused the request at its advertisement"
        );

        let outcome = link::request(
            transport_b,
            &TransportIdentity::new_from_rand(OsRng),
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::from("after")),
            RequestOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            Value::from("after"),
            "a refused oversize request must not wedge the node's transport"
        );
        assert_eq!(pair.recorder_a.seen_count(), 1);

        pair.node_a
            .rekey(ForkRekey {
                original_instance_id: Some(pair.node_a.instance_id().await),
                fork_instance_id: Session::default().ensure_mesh_instance_id().to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            pair.node_a.max_request_size().await,
            Some(MAX_REQUEST_PAYLOAD_BYTES),
            "the destination registered by a rekey must carry the request cap too"
        );
        pair.stop_node_a().await;
    }

    /// The armed cap is inclusive, and it is judged on the same bytes Coyote's own
    /// gates judge: a request whose frame encodes to exactly `MAX_REQUEST_PAYLOAD_BYTES`
    /// travels as a resource, passes the requester's send gate and the library's
    /// advertisement check, and the handler serves it. A cap armed one byte short, or a
    /// library comparator that counts something other than the packed frame, turns this
    /// into a refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_exactly_at_the_armed_cap_is_served_end_to_end() {
        install_log_collector();
        let pair = NodePair::start("request-runtime-at-cap").await;
        pair.recorder_a
            .queue(Script::Reply(Reply::Value(Value::from("served"))));

        let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES - REQUEST_FRAME_OVERHEAD];
        RngCore::fill_bytes(&mut OsRng, &mut random);
        let body = Value::Binary(random.clone());
        assert_eq!(
            request_frame(STATUS_PATH, body.clone()).encode().len(),
            MAX_REQUEST_PAYLOAD_BYTES,
            "the fixture must sit exactly on the cap"
        );

        let transport_b = &pair.responder.transport;
        let link = open_link(transport_b, &pair.a_desc, STATUS_PATH, link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();
        let outcome = request_on_link(
            transport_b,
            &link,
            STATUS_PATH,
            body,
            TRANSFER_REQUEST_TIMEOUT,
        )
        .await
        .expect("a request on the cap must be served, not refused");
        assert_eq!(outcome, Value::from("served"));

        assert_eq!(pair.recorder_a.seen_count(), 1, "the handler ran once");
        let seen = pair.recorder_a.last();
        assert_eq!(seen.link_id, link_id);
        assert_eq!(
            pair.recorder_a.last_body(),
            Value::Binary(random),
            "the body arrives byte for byte"
        );
        assert_eq!(
            library_request_refusal_on(link_id),
            None,
            "a frame on the cap is not over it"
        );
        pair.stop_node_a().await;
    }

    /// A node serves and asks through the library. Its stop returns inside the grace
    /// window and fails its own in-flight request as a shutdown; the request it was still
    /// handling goes with the transport, whose dispatch worker aborts its handler tasks,
    /// and the stop waits for the hung handler to be gone, with its slot back, before it
    /// releases the node's locks: a handler's drop never runs against a lock another
    /// process may by then hold. The peer's request to the stopped node runs out its own
    /// budget: a stopping transport sends no teardown, so the peer's link stays tabled
    /// until its watchdog, minutes past the request timeout, and the request is a
    /// `Timeout`, never a `LinkClosed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_runtime_requests_and_serves_and_stop_aborts_and_drains_in_flight_requests() {
        let recorder_b = Arc::new(Recorder::default());
        // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the responder matches it.
        let responder = Responder::listen(recorder_b.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut b_announces = responder.transport.recv_announces().await;

        let TestNodeAttempt {
            tmp: _tmp,
            session: _session,
            result,
        } = TestNode::new("request-runtime")
            .rnsd_port(responder.port)
            .try_start()
            .await;
        let node_a = result.unwrap();
        let recorder_a = Arc::new(Recorder::default());
        node_a.set_request_handler(recorder_a.clone());
        let a_hash = node_a.destination_hash().await;
        let a_desc = loop {
            let event = timeout(INTEROP_TIMEOUT, b_announces.recv())
                .await
                .expect("node B must hear node A's start announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash.to_hex_string() == a_hash {
                break desc;
            }
        };
        let b_app_data = AnnounceAppData {
            version: 1,
            display_name: Some("Bea".to_string()),
        }
        .encode()
        .unwrap();
        responder.announce(Some(&b_app_data)).await;
        let peers = node_a.peers();
        let b_hash = responder.desc.address_hash.to_hex_string();
        wait_until("node A to file node B as a peer", || {
            peers
                .snapshot()
                .iter()
                .any(|peer| peer.destination_hash == b_hash)
        })
        .await;

        let outcome = node_a
            .request(
                &responder.desc,
                "/echo",
                Value::from("from a"),
                RequestOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, Value::from("from a"));
        assert!(recorder_b.last().identity.is_some());

        // Node A serves `KNOWN_PATHS` and nothing else; its recorder echoes on any of them.
        let b_identity = TransportIdentity::new_from_rand(OsRng);
        let outcome = link::request(
            &responder.transport,
            &b_identity,
            &a_desc,
            STATUS_PATH,
            responder.envelope(card()),
            RequestOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, card());
        assert_eq!(
            recorder_a.last().identity,
            Some(b_identity.as_identity().address_hash)
        );

        recorder_a.queue(Script::Hang);
        let transport_b = responder.transport.clone();
        let identity_b = b_identity.clone();
        let origin_b = responder.origin();
        let b_in_flight = tokio::spawn(async move {
            link::request(
                &transport_b,
                &identity_b,
                &a_desc,
                MESSAGE_PATH,
                Envelope::new(origin_b, Value::Nil),
                short_options(),
            )
            .await
        });
        wait_until("node A to receive the hanging request", || {
            recorder_a.seen_count() == 2
        })
        .await;

        recorder_b.queue(Script::Hang);
        let node = node_a.clone();
        let desc = responder.desc;
        let in_flight = tokio::spawn(async move {
            node.request(&desc, "/slow", Value::Nil, RequestOptions::default())
                .await
        });
        wait_until("node B to receive the hanging request", || {
            recorder_b.seen_count() == 2
        })
        .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(node_a.clone()).unwrap();

        let stopping = Instant::now();
        assert!(slot.stop().await.unwrap());
        let stopped_in = stopping.elapsed();

        assert!(stopped_in < SHUTDOWN_GRACE, "stop took {stopped_in:?}");
        assert_eq!(
            recorder_a.abandoned_count(),
            1,
            "the hung handler was dropped before stop returned"
        );
        assert_eq!(
            node_a.free_request_handler_slots(),
            MAX_CONCURRENT_INBOUND_REQUESTS,
            "every handler slot is back once stop returns"
        );
        let result = timeout(INTEROP_TIMEOUT, in_flight).await.unwrap().unwrap();
        assert_eq!(result.unwrap_err(), RequestError::Shutdown);
        let result = timeout(INTEROP_TIMEOUT, b_in_flight)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err(), timed_out(MESSAGE_PATH));
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_trust_list_admits_nobody_and_never_handles() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let gate = gate(
            &responder,
            recorder.clone(),
            &TrustList::default(),
            "request-gate-empty",
        );
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let err = request_on(
            &requester,
            &link,
            STATUS_PATH,
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out(STATUS_PATH));
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");
        assert_eq!(
            responder.adapter.admitted_count(),
            0,
            "the request was never admitted"
        );
        assert_eq!(gate.sink.count(), 0);
        assert_debug_logged_exactly(&format!(
            "Mesh request (envelope not yet read) from {} on link {}: dropped: unknown identity",
            short(&identity_hex(&requester)),
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    /// Admission is judged before the envelope is read: a blocked identity sending a
    /// body that is not an envelope hears the same silence as one sending a good one,
    /// where a trusted identity sending that body is refused `no_access` for its
    /// unverifiable origin. A blocked peer must not learn whether its bytes parsed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_identitys_malformed_body_is_dropped_before_it_is_read() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().block(&identity_hex(&requester));
        let gate = gate(
            &responder,
            recorder.clone(),
            &list,
            "request-gate-blocked-raw",
        );
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let bodies = [
            Value::Nil,
            Value::from("not an envelope"),
            Value::Map(vec![(Value::from("v"), Value::from(MESH_PROTOCOL_VERSION))]),
        ];
        for body in bodies {
            let err = request_on_link(
                &requester.transport,
                &link,
                TEST_PATH,
                body.clone(),
                SHORT_REQUEST_TIMEOUT,
            )
            .await
            .unwrap_err();
            assert_eq!(err, timed_out(TEST_PATH), "{body:?}");
        }

        assert_eq!(responder.adapter.admitted_count(), 0);
        assert_eq!(recorder.seen_count(), 0);
        assert_eq!(gate.sink.count(), 0, "a blocked identity never knocks");
        let admit_line = format!(
            "Mesh request (envelope not yet read) from {} on link {}: dropped: blocked identity",
            short(&identity_hex(&requester)),
            link_id.to_hex_string()
        );
        // The admit line is the responder's and may land after the requester gave up.
        wait_until("every request to be dropped at admission", || {
            debug_snapshot()
                .iter()
                .filter(|line| **line == admit_line)
                .count()
                == 3
        })
        .await;
        // The log buffer is shared by every test in the process, so judge only this
        // test's link.
        let link_hex = link_id.to_hex_string();
        let mine: Vec<_> = debug_snapshot()
            .into_iter()
            .filter(|line| line.contains(&link_hex))
            .collect();
        assert!(
            !mine.iter().any(|line| line.contains("unverifiable origin")),
            "the body was never read, so no origin was ever judged: {mine:?}"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A trusted peer's request that is not a request frame is dropped by the library
    /// before Coyote's handler is asked anything, and the link goes on serving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_undecodable_request_from_a_trusted_peer_is_dropped_before_admission() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let _gate = gate(
            &responder,
            recorder.clone(),
            &TrustList::default().identity(&identity_hex(&requester), true),
            "request-gate-undecodable",
        );
        let link = identified_link(&requester, &responder, &desc).await;

        let two_element_request =
            super::packed(Value::Array(vec![Value::F64(1.0), super::sixteen(1)]));
        let packet = link
            .lock()
            .await
            .request_packet(&two_element_request)
            .unwrap();
        requester
            .transport
            .send_link_packet_on_bound_iface(&link, packet)
            .await;

        // The library logs the malformed frame under its own target, which the collector
        // does not keep; a request served behind it shows the drop left nothing waiting.
        let outcome = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::from("after"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("after"));
        assert_eq!(
            responder.adapter.admitted_count(),
            1,
            "only the well-formed request was admitted"
        );
        assert_eq!(
            recorder.seen_count(),
            1,
            "only the well-formed request was handled"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// The inbound depth bound is the library's: a trusted peer's request frame whose
    /// containers nest past 128 levels (the frame's own array is level one) is dropped
    /// before Coyote's handler is asked anything, while one at exactly 128 levels, far
    /// past the budget Coyote's own test-side decoder would spend on it, is served and
    /// arrives whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_nested_past_the_librarys_depth_bound_is_dropped_before_admission() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let _gate = gate(
            &responder,
            recorder.clone(),
            &TrustList::default().identity(&identity_hex(&requester), true),
            "request-gate-too-deep",
        );
        let link = identified_link(&requester, &responder, &desc).await;

        // The frame's array is level one and the envelope map level two, so 127
        // one-element arrays under the body reach level 129.
        let err = request_on(
            &requester,
            &link,
            TEST_PATH,
            super::nested_arrays(127, Value::Nil),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(TEST_PATH));
        assert_eq!(
            responder.adapter.admitted_count(),
            0,
            "a frame past the depth bound never reaches admission"
        );
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");

        // One level fewer sits exactly on the bound and is served. The reply is scripted:
        // echoing 126 nested arrays back would exceed the requester's own decode budget.
        recorder.queue(Script::Reply(Reply::Value(Value::from("served"))));
        let outcome = request_on(
            &requester,
            &link,
            TEST_PATH,
            super::nested_arrays(126, Value::Nil),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("served"));
        assert_eq!(
            responder.adapter.admitted_count(),
            1,
            "only the frame on the bound was admitted"
        );
        assert_eq!(
            recorder.seen_count(),
            1,
            "only the frame on the bound was handled"
        );
        assert_eq!(
            recorder.last_body(),
            super::nested_arrays(126, Value::Nil),
            "the frame on the bound arrives whole"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// The library reads a request frame with the same decoder whether it came as a packet
    /// or was assembled from a Resource, so the depth bound holds on the Resource branch
    /// too: a trusted peer's frame nested past 128 levels with a leaf too large for one
    /// packet travels as a resource, is assembled, and is still dropped before Coyote's
    /// handler is asked anything, while the same leaf one level fewer is served whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resource_request_nested_past_the_depth_bound_is_dropped_after_assembly() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let _gate = gate(
            &responder,
            recorder.clone(),
            &TrustList::default().identity(&identity_hex(&requester), true),
            "request-gate-too-deep-resource",
        );
        let link = identified_link(&requester, &responder, &desc).await;
        // A leaf past the link's packet MDU forces the Resource branch on its own.
        let leaf = Value::Binary(vec![0x5a; 4 * LINK_PACKET_MDU]);
        let resource_sends = || {
            debug_snapshot()
                .iter()
                .filter(|line| {
                    line.starts_with("Sending mesh request ")
                        && line.contains(&format!(" for {TEST_PATH} as a resource ("))
                })
                .count()
        };
        let sends_before = resource_sends();

        // The frame's array is level one and the envelope map level two, so 127
        // one-element arrays under the body reach level 129.
        let err = request_on(
            &requester,
            &link,
            TEST_PATH,
            super::nested_arrays(127, leaf.clone()),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(TEST_PATH));
        assert_eq!(
            resource_sends(),
            sends_before + 1,
            "the deep frame must have gone as a resource, not a packet"
        );
        assert_eq!(
            responder.adapter.admitted_count(),
            0,
            "an assembled frame past the depth bound never reaches admission"
        );
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");

        recorder.queue(Script::Reply(Reply::Value(Value::from("served"))));
        let outcome = request_on(
            &requester,
            &link,
            TEST_PATH,
            super::nested_arrays(126, leaf.clone()),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("served"));
        assert_eq!(
            resource_sends(),
            sends_before + 2,
            "the frame on the bound went as a resource too"
        );
        assert_eq!(
            responder.adapter.admitted_count(),
            1,
            "only the assembled frame on the bound was admitted"
        );
        assert_eq!(
            recorder.seen_count(),
            1,
            "only the assembled frame on the bound was handled"
        );
        assert_eq!(
            recorder.last_body(),
            super::nested_arrays(126, leaf),
            "the assembled frame on the bound arrives whole"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A path no handler is registered for is dropped by the library before Coyote's
    /// handler is asked anything, for a stranger and a trusted peer alike: neither hears
    /// back, and the trusted peer's request files no knock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unregistered_path_is_silent_to_strangers_and_peers_alike() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().identity(&identity_hex(&requester), true);
        let gate = gate(
            &responder,
            recorder.clone(),
            &list,
            "request-gate-unknown-path",
        );
        let transport = &requester.transport;
        let link = open_link(transport, &desc, "/nope", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let err = request_on(
            &requester,
            &link,
            "/nope",
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out("/nope"));
        assert_eq!(responder.adapter.admitted_count(), 0);

        identify(
            transport,
            &link,
            &requester.identity,
            "/nope",
            link_deadline(),
        )
        .await
        .unwrap();
        wait_for_identity(&responder, link_id).await;
        let err = request_on(
            &requester,
            &link,
            "/nope",
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out("/nope"));
        assert_eq!(responder.adapter.admitted_count(), 0);
        assert_eq!(recorder.seen_count(), 0);
        assert_eq!(gate.sink.count(), 0);
        // The same peer on a registered path is served, so the silence was the path's.
        let outcome = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::from("served"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("served"));
        assert_eq!(responder.adapter.admitted_count(), 1);
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocked_identity_is_dropped_at_admission_without_a_knock() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().block(&identity_hex(&requester));
        let gate = gate(&responder, recorder.clone(), &list, "request-gate-blocked");
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let err = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out(TEST_PATH));
        assert_eq!(responder.adapter.admitted_count(), 0);
        assert_eq!(recorder.seen_count(), 0);
        assert_eq!(gate.sink.count(), 0, "a blocked identity never knocks");
        assert_debug_logged_exactly(&format!(
            "Mesh request (envelope not yet read) from {} on link {}: dropped: blocked identity",
            short(&identity_hex(&requester)),
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    /// A `/knock` request from `identity` as `handle` receives it once `admit` has let the
    /// identity through, naming the instance under `origin`.
    fn admitted_knock(identity: Identity, origin: OriginName) -> InboundRequest {
        let data = Envelope::new(origin, Value::Nil).into_value();
        InboundRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: Some(identity),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(KNOCK_PATH),
            data_bytes: super::packed(data.clone()),
            data,
        }
    }

    /// An identity blocked after `admit` let it through still gets nothing: `handle` reads
    /// its standing itself and stays silent rather than refusing.
    #[tokio::test]
    async fn a_blocked_identity_reaching_handle_is_answered_silently() {
        install_log_collector();
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .block(&identity_hex)
            .open("request-dispatch-blocked-late");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());
        let request = admitted_knock(identity, OriginName::of(&fresh_destination_name()));
        let link_id = request.link_id;

        let reply = RequestHandler::handle(&dispatcher, request).await;

        assert!(matches!(reply, Reply::Silent));
        assert_eq!(sink.count(), 0, "a blocked identity never knocks");
        assert_debug_logged(&format!(
            "for /knock from {} on link {}: dropped: blocked identity",
            &identity_hex[..8],
            link_id.to_hex_string()
        ));
    }

    /// Hands the store's verdict on `identity` naming `origin`, which must refuse under
    /// `rule`, to the dispatcher's refusal seam as `handle` would, recording every
    /// `(id8, outcome)` it logs into `logged`.
    fn refusal_under(
        dispatcher: &Dispatcher,
        trust: &TrustStore,
        rule: Rule,
        identity: &Identity,
        origin: OriginName,
        logged: &Mutex<Vec<(String, String)>>,
    ) -> Reply {
        let judgement = trust.judge_origin(
            &identity.address_hash,
            &origin.0,
            SystemTime::now(),
            Mark::OnKeyChange,
        );
        assert_eq!(judgement.origin.verdict.rule, rule, "the store's verdict");
        let knock = KnockEvent {
            identity_hash: identity.address_hash.to_hex_string(),
            destination_hash: destination_address(&origin.0, &identity.address_hash)
                .to_hex_string(),
            name_hash: crate::mesh::hex_lower(&origin.0),
            link_id: LinkId::new_from_rand(OsRng),
            path_hash: PathHash::of(KNOCK_PATH),
            data: Some(Value::Nil),
        };
        dispatcher.refusal(judgement, knock, &|id8, outcome| {
            logged.lock().push((id8.to_string(), outcome.to_string()))
        })
    }

    /// The store may block an identity between `handle` reading its standing and asking
    /// for a verdict; that verdict refuses under `IdentityBlocked`. The blocked peer still
    /// hears nothing, exactly as if the standing check had caught it: no refusal bytes and
    /// no knock.
    #[test]
    fn a_verdict_blocked_after_the_standing_check_is_answered_silently() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .block(&identity_hex)
            .open("request-dispatch-blocked-verdict");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let logged = Mutex::new(Vec::new());

        let reply = refusal_under(
            &dispatcher,
            &trust,
            Rule::IdentityBlocked,
            &identity,
            OriginName::of(&fresh_destination_name()),
            &logged,
        );

        assert!(matches!(reply, Reply::Silent));
        assert_eq!(sink.count(), 0, "a blocked identity never knocks");
        assert_eq!(
            *logged.lock(),
            vec![(
                identity_hex[..8].to_string(),
                "dropped: blocked identity".to_string()
            )]
        );
    }

    /// The other refusals keep their bytes: default-closed knocks and refuses, a denied
    /// destination refuses without a knock.
    #[test]
    fn refusals_other_than_a_blocked_identity_still_answer_no_access() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let denied_origin = OriginName::of(&fresh_destination_name());
        let (trust, _tmp) = TrustList::default()
            .deny(&destination_address(&denied_origin.0, &identity.address_hash).to_hex_string())
            .open("request-dispatch-refusal-bytes");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let logged = Mutex::new(Vec::new());

        let closed = refusal_under(
            &dispatcher,
            &trust,
            Rule::DefaultClosed,
            &identity,
            OriginName::of(&fresh_destination_name()),
            &logged,
        );
        assert!(matches!(closed, Reply::Code(RefusalCode::NoAccess)));
        assert_eq!(sink.count(), 1, "default-closed knocks");

        let denied = refusal_under(
            &dispatcher,
            &trust,
            Rule::DestinationDenied,
            &identity,
            denied_origin,
            &logged,
        );
        assert!(matches!(denied, Reply::Code(RefusalCode::NoAccess)));
        assert_eq!(sink.count(), 1, "a denied destination does not knock");

        let id8 = identity_hex[..8].to_string();
        assert_eq!(
            *logged.lock(),
            vec![
                (
                    id8.clone(),
                    "refused: DefaultClosed (filed as a request to be trusted)".to_string(),
                ),
                (id8, "refused: DestinationDenied".to_string()),
            ]
        );
    }

    /// The owner line and the refusal taxonomy both read the decision and rule together,
    /// so an allowed judgement on the refusal path would mis-answer both.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "only a refused judgement takes the refusal path")]
    fn an_allowed_judgement_on_the_refusal_path_is_a_debug_assertion_failure() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let origin = OriginName::of(&fresh_destination_name());
        let (trust, _tmp) = TrustList::default()
            .destination(
                &destination_address(&origin.0, &identity.address_hash).to_hex_string(),
                &identity.address_hash.to_hex_string(),
            )
            .open("request-dispatch-refusal-allowed");
        let dispatcher = Dispatcher::new(trust.clone(), Arc::new(SpySink::default()));

        refusal_under(
            &dispatcher,
            &trust,
            Rule::DestinationTrusted,
            &identity,
            origin,
            &Mutex::new(Vec::new()),
        );
    }

    /// An identity-changed refusal answers `NoAccess` and files no knock: the store's
    /// key-change line to the human stands in for it. The instance named is one the list
    /// binds to another identity.
    #[test]
    fn an_identity_changed_refusal_answers_no_access_without_a_knock() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let bound_to = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let origin = OriginName::of(&fresh_destination_name());
        let (trust, _tmp) = TrustList::default()
            .destination(
                &destination_address(&origin.0, &bound_to.address_hash).to_hex_string(),
                &bound_to.address_hash.to_hex_string(),
            )
            .open("request-dispatch-identity-changed-refusal");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let logged = Mutex::new(Vec::new());

        let reply = refusal_under(
            &dispatcher,
            &trust,
            Rule::IdentityChanged,
            &identity,
            origin,
            &logged,
        );

        assert!(matches!(reply, Reply::Code(RefusalCode::NoAccess)));
        assert_eq!(sink.count(), 0, "identity changed does not knock");
        assert_eq!(
            *logged.lock(),
            vec![(
                identity_hex[..8].to_string(),
                "refused: IdentityChanged".to_string()
            )]
        );
    }

    /// Identity I2, trusted for its own instance, names the instance the list binds to I1.
    /// The verdict is identity changed: `NoAccess`, no knock, and I1's record is marked
    /// with I2 as the identity it was seen under.
    #[tokio::test]
    async fn a_standing_identity_naming_a_foreign_instance_is_refused_as_identity_changed() {
        install_log_collector();
        let old_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let new_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let new_key_hex = new_key.address_hash.to_hex_string();
        let shared_origin = OriginName::of(&fresh_destination_name());
        let own_origin = OriginName::of(&fresh_destination_name());
        let bound = destination_address(&shared_origin.0, &old_key.address_hash).to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&bound, &old_key.address_hash.to_hex_string())
            .destination(
                &destination_address(&own_origin.0, &new_key.address_hash).to_hex_string(),
                &new_key_hex,
            )
            .open("request-dispatch-identity-changed");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let request = admitted_knock(new_key, shared_origin);
        let link_id = request.link_id;

        let reply = RequestHandler::handle(&dispatcher, request).await;

        assert!(matches!(reply, Reply::Code(RefusalCode::NoAccess)));
        assert_eq!(sink.count(), 0, "no knock is filed for a bound instance");
        assert_debug_logged(&format!(
            "for /knock from {} on link {}: refused: IdentityChanged",
            &new_key_hex[..8],
            link_id.to_hex_string()
        ));
        let marked = trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.identity.as_deref(),
            Some(old_key.address_hash.to_hex_string().as_str()),
            "the record stays bound to the identity that proved it"
        );
        assert_eq!(
            marked.key_changed.map(|mark| mark.seen_identity),
            Some(new_key_hex.clone())
        );
        assert!(
            trust
                .records()
                .iter()
                .filter(|record| record.hash != bound)
                .all(|record| record.key_changed.is_none()),
            "only the conflicting record is marked"
        );
    }

    /// The drops `handle` makes on the identity's standing alone, each as its whole line.
    /// The standing is read before the envelope, so an unknown or blocked identity hears
    /// nothing whether its envelope is well formed, on another protocol version or
    /// unreadable.
    #[tokio::test]
    async fn handle_drops_on_standing_before_reading_the_envelope_and_logs_the_whole_line() {
        install_log_collector();
        let stranger = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let blocked = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let (trust, _tmp) = TrustList::default()
            .block(&blocked.address_hash.to_hex_string())
            .open("request-dispatch-standing-drop-lines");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());

        for (identity, outcome) in [
            (stranger, "dropped: unknown identity"),
            (blocked, "dropped: blocked identity"),
        ] {
            let origin = OriginName::of(&fresh_destination_name());
            for data in [
                Envelope::new(origin, Value::Nil).into_value(),
                envelope_at(origin, Some(MESH_PROTOCOL_VERSION + 1)),
                Value::Nil,
            ] {
                let mut request = admitted_knock(identity, origin);
                request.data = data.clone();
                let line = format!(
                    "Mesh request {} for {KNOCK_PATH} from {} on link {}: {outcome}",
                    request.request_id,
                    short(&identity.address_hash.to_hex_string()),
                    request.link_id.to_hex_string()
                );

                let reply = dispatcher.handle_at(request, SystemTime::now()).await;

                assert!(matches!(reply, Reply::Silent), "{outcome}: {data:?}");
                assert_debug_logged_exactly(&line);
            }
        }
        assert_eq!(sink.count(), 0, "a standing drop never knocks");
    }

    /// Records each owner line the trust store offers with whether `line` was already in
    /// the debug log when it was offered, so the dispatcher's log and the store's surface
    /// read as one ordered record.
    struct LoggedBeforeSurface {
        line: String,
        offered: Mutex<Vec<(String, bool)>>,
    }

    impl KnockSurface for LoggedBeforeSurface {
        fn surface(&self, note: IdleNotify) -> bool {
            let logged = debug_snapshot().iter().any(|message| message == &self.line);
            self.offered.lock().push((note.text.plain(), logged));
            true
        }
    }

    /// `request` dispatched over `trust` at `now`, with every owner line it earned and,
    /// for each, whether `line` had been logged before the line was offered.
    async fn dispatched_with_owner_lines(
        trust: Arc<TrustStore>,
        request: InboundRequest,
        now: SystemTime,
        line: &str,
    ) -> (Reply, Vec<(String, bool)>) {
        let surface = Arc::new(LoggedBeforeSurface {
            line: line.to_string(),
            offered: Mutex::default(),
        });
        trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let dispatcher = Dispatcher::new(trust, Arc::new(SpySink::default()));
        let reply = dispatcher.handle_at(request, now).await;
        let offered = surface.offered.lock().clone();
        (reply, offered)
    }

    /// Both refusals that mark a record, identity changed and a denied destination whose
    /// name hash re-derives a record bound to another identity, log the refusal before the
    /// record's owner line is offered, and the mark carries the instant `handle_at` judged
    /// the verdict at rather than a later read of the clock.
    #[tokio::test]
    async fn a_marking_refusal_is_logged_before_its_owner_line_and_marks_at_the_verdicts_instant() {
        install_log_collector();
        let judged_at = t_epoch(1_790_000_500);
        for (rule, deny) in [
            (Rule::IdentityChanged, false),
            (Rule::DestinationDenied, true),
        ] {
            let old_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
            let new_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
            let new_key_hex = new_key.address_hash.to_hex_string();
            let origin = OriginName::of(&fresh_destination_name());
            let bound = destination_address(&origin.0, &old_key.address_hash).to_hex_string();
            let mut list = TrustList::default()
                .destination(&bound, &old_key.address_hash.to_hex_string())
                .identity(&new_key_hex, false);
            if deny {
                list = list
                    .deny(&destination_address(&origin.0, &new_key.address_hash).to_hex_string());
            }
            let (trust, _tmp) = list.open(&format!("request-dispatch-mark-order-{rule:?}"));
            let request = admitted_knock(new_key, origin);
            let line = format!(
                "Mesh request {} for {KNOCK_PATH} from {} on link {}: refused: {rule:?}",
                request.request_id,
                short(&new_key_hex),
                request.link_id.to_hex_string()
            );

            let (reply, offered) =
                dispatched_with_owner_lines(trust.clone(), request, judged_at, &line).await;

            assert!(
                matches!(reply, Reply::Code(RefusalCode::NoAccess)),
                "{rule:?}"
            );
            assert_debug_logged_exactly(&line);
            assert_eq!(offered.len(), 1, "{rule:?}: {offered:#?}");
            let (text, logged_first) = &offered[0];
            assert!(text.starts_with("error: "), "{rule:?}: {text}");
            assert!(
                *logged_first,
                "{rule:?}: the refusal is logged before its owner line is offered"
            );
            let marked = trust
                .records()
                .into_iter()
                .find(|record| record.hash == bound)
                .unwrap();
            assert_eq!(
                marked.key_changed,
                Some(KeyChange {
                    seen_identity: new_key_hex,
                    at: judged_at,
                }),
                "{rule:?}"
            );
        }
    }

    /// An identity trusted for all destinations over a colliding record is served, and
    /// its warning is offered and the record marked, at the instant `handle_at` judged the
    /// verdict at, before the request is logged as served.
    #[tokio::test]
    async fn a_request_served_over_a_colliding_record_marks_at_the_verdicts_instant_before_it_is_served()
     {
        install_log_collector();
        let judged_at = t_epoch(1_790_000_500);
        let old_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let new_key = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let new_key_hex = new_key.address_hash.to_hex_string();
        let origin = OriginName::of(&fresh_destination_name());
        let bound = destination_address(&origin.0, &old_key.address_hash).to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&bound, &old_key.address_hash.to_hex_string())
            .identity(&new_key_hex, true)
            .open("request-dispatch-served-mark-order");
        let request = admitted_knock(new_key, origin);
        let line = format!(
            "Mesh request {} for {KNOCK_PATH} from {} on link {}: served: IdentityTrusted (over a colliding record)",
            request.request_id,
            short(&new_key_hex),
            request.link_id.to_hex_string()
        );

        let (reply, offered) =
            dispatched_with_owner_lines(trust.clone(), request, judged_at, &line).await;

        assert!(matches!(reply, Reply::Value(Value::Nil)));
        assert_debug_logged_exactly(&line);
        assert_eq!(offered.len(), 1, "{offered:#?}");
        let (text, logged_first) = &offered[0];
        assert!(text.starts_with("warning: "), "{text}");
        assert!(
            !*logged_first,
            "the warning is offered before the request is served"
        );
        let marked = trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.key_changed,
            Some(KeyChange {
                seen_identity: new_key_hex,
                at: judged_at,
            })
        );
    }

    /// The dispatcher's verdict and the owner line it tells are judged at
    /// one instant, the one `handle_at` is handed, so the peer table rows the two see
    /// expired are the same rows. The holder's row was heard at t_epoch(2_000) and lives for
    /// `PEER_TTL` after that. A request from another identity trusted for all destinations,
    /// received one second before that, is a presence collision for both halves: `NoAccess`, no
    /// knock, the one `error:` line, nothing marked. Received at the instant the row
    /// expires it is a presence for neither: served, no line, so nothing is remembered
    /// and the request after it is served too.
    #[tokio::test]
    async fn a_dispatched_requests_verdict_and_its_owner_line_see_the_same_peer_table_instant() {
        let holder_seen = t_epoch(2_000);
        let row_gone = holder_seen + PEER_TTL;
        let holder = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let presenter = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let holder_hex = holder.address_hash.to_hex_string();
        let presenter_hex = presenter.address_hash.to_hex_string();
        let origin = OriginName::of(&fresh_destination_name());
        let holder_destination =
            destination_address(&origin.0, &holder.address_hash).to_hex_string();
        let presenter_destination =
            destination_address(&origin.0, &presenter.address_hash).to_hex_string();
        let rig = |tag: &str| {
            let (trust, tmp) = TrustList::default()
                .identity(&holder_hex, true)
                .identity(&presenter_hex, true)
                .open(tag);
            trust.set_collision_protection(true);
            let peers =
                Arc::new(PeerTable::load(tmp.path.join("peers.json"), holder_seen).unwrap());
            peers.observe(
                PeerSighting {
                    destination_hash: holder_destination.clone(),
                    identity_hash: holder_hex.clone(),
                    name_hash: hex_lower(&origin.0),
                    public_key: None,
                    display_name: None,
                    protocol_version: MESH_PROTOCOL_VERSION,
                },
                holder_seen,
            );
            let surface = Arc::new(RecordingSurface::default());
            trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
            trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn InstancePresence>);
            let sink = Arc::new(SpySink::default());
            let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
            (tmp, peers, trust, surface, sink, dispatcher)
        };

        let (_tmp, _peers, trust, surface, sink, dispatcher) =
            rig("request-dispatch-presence-one-clock-live");
        let before = fs::read(trust.path()).unwrap();
        let reply = dispatcher
            .handle_at(
                admitted_knock(presenter, origin),
                row_gone - Duration::from_secs(1),
            )
            .await;
        assert!(
            matches!(reply, Reply::Code(RefusalCode::NoAccess)),
            "the row is live at the instant the request was received"
        );
        assert_eq!(sink.count(), 0, "a presence collision is not a knock");
        let (source, from, text) = surface.only();
        assert_eq!(source, Source::Mesh);
        assert_eq!(from, NoticeOrigin::Peer(presenter_hex[..8].to_string()));
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&holder_hex), "{text}");
        assert!(text.contains(&presenter_hex), "{text}");
        assert!(text.contains("is refused when it asks"), "{text}");
        assert!(
            text.contains(&format!(
                ".mesh access trust session {presenter_destination}"
            )),
            "{text}"
        );
        assert!(
            trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );
        assert_eq!(fs::read(trust.path()).unwrap(), before);
        let reply = dispatcher
            .handle_at(
                admitted_knock(presenter, origin),
                row_gone - Duration::from_secs(1),
            )
            .await;
        assert!(
            matches!(reply, Reply::Code(RefusalCode::NoAccess)),
            "the refusal holds per request"
        );
        assert_eq!(surface.count(), 1, "the line is earned once");

        let (_tmp, _peers, trust, surface, sink, dispatcher) =
            rig("request-dispatch-presence-one-clock-gone");
        let before = fs::read(trust.path()).unwrap();
        for when in [row_gone, row_gone + Duration::from_secs(1)] {
            let reply = dispatcher
                .handle_at(admitted_knock(presenter, origin), when)
                .await;
            assert!(
                matches!(reply, Reply::Value(Value::Nil)),
                "no live row, no memory: the identity's own grant admits it"
            );
        }
        assert_eq!(sink.count(), 0, "a trusted knocker is not a knock");
        assert_eq!(
            surface.count(),
            0,
            "no line was shown, so nothing was remembered"
        );
        assert_eq!(fs::read(trust.path()).unwrap(), before);
    }

    /// The one-clock presence rung guards every dispatched path, not only
    /// `/knock`, and what it tells it remembers. On a registered path a presenter trusted
    /// for all destinations is refused `NoAccess` one second before the holder's row
    /// expires, the handler never runs, the one `error:` line is shown; the request after
    /// the row has aged out is still refused by memory, silently, and the handler still
    /// never runs; the holder the memory names is served on the same path at the same
    /// instant. `trust.yaml` is byte-identical throughout.
    #[tokio::test]
    async fn a_presence_refusal_told_through_the_dispatcher_outlives_the_holders_row_on_a_registered_path()
     {
        let holder_seen = t_epoch(2_000);
        let row_gone = holder_seen + PEER_TTL;
        let holder = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let presenter = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let holder_hex = holder.address_hash.to_hex_string();
        let presenter_hex = presenter.address_hash.to_hex_string();
        let origin = OriginName::of(&fresh_destination_name());
        let holder_destination =
            destination_address(&origin.0, &holder.address_hash).to_hex_string();
        let (trust, tmp) = TrustList::default()
            .identity(&holder_hex, true)
            .identity(&presenter_hex, true)
            .open("request-dispatch-presence-memory-registered-path");
        trust.set_collision_protection(true);
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), holder_seen).unwrap());
        peers.observe(
            PeerSighting {
                destination_hash: holder_destination.clone(),
                identity_hash: holder_hex.clone(),
                name_hash: hex_lower(&origin.0),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            holder_seen,
        );
        let surface = Arc::new(RecordingSurface::default());
        trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn InstancePresence>);
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(TEST_PATH, recorder.clone()).unwrap();
        let on_test_path = |identity: Identity| {
            let mut request = admitted_knock(identity, origin);
            request.path_hash = PathHash::of(TEST_PATH);
            request.data = Envelope::new(origin, Value::from("hello")).into_value();
            request
        };
        let before = fs::read(trust.path()).unwrap();

        // One second before the row expires: refused, untouched handler, one error line.
        let reply = dispatcher
            .handle_at(on_test_path(presenter), row_gone - Duration::from_secs(1))
            .await;
        assert!(matches!(reply, Reply::Code(RefusalCode::NoAccess)));
        assert_eq!(
            recorder.seen_count(),
            0,
            "a refused request never reaches the handler"
        );
        assert_eq!(
            sink.count(),
            0,
            "a presence collision on a registered path is not a knock"
        );
        let (source, from, text) = surface.only();
        assert_eq!(source, Source::Mesh);
        assert_eq!(from, NoticeOrigin::Peer(presenter_hex[..8].to_string()));
        assert!(text.starts_with("error: "), "{text}");
        assert!(
            text.contains("is now presented under the key of user"),
            "{text}"
        );
        assert!(text.contains("is refused when it asks"), "{text}");

        // The row has aged out: the memory refuses, silently, and the handler still never runs.
        let reply = dispatcher
            .handle_at(on_test_path(presenter), row_gone + Duration::from_secs(1))
            .await;
        assert!(
            matches!(reply, Reply::Code(RefusalCode::NoAccess)),
            "the refusal shown just before the row expired is remembered past the row's life"
        );
        assert_eq!(recorder.seen_count(), 0);
        assert_eq!(
            surface.count(),
            1,
            "the memory refuses without a second line"
        );

        // The holder the memory names is served on the same path at the same instant.
        let reply = dispatcher
            .handle_at(on_test_path(holder), row_gone + Duration::from_secs(1))
            .await;
        assert!(matches!(reply, Reply::Value(_)));
        assert_eq!(
            recorder.seen_count(),
            1,
            "the memory never refuses the holder it names"
        );
        assert_eq!(recorder.last().identity, Some(holder.address_hash));
        assert_eq!(surface.count(), 1);

        assert!(
            trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "nothing is marked for a presence collision"
        );
        assert_eq!(fs::read(trust.path()).unwrap(), before);
    }

    /// With `collision_protection` off a presence collision is the announce
    /// path's to surface ("when heard"); the dispatcher serves the presenter and says
    /// nothing on request ingress. One second before the holder's row expires the registered
    /// handler runs, no line is told, nothing is marked and `trust.yaml` is byte-identical;
    /// and a served presence arms no memory: protection switched on afterwards, with the
    /// row gone, still serves the presenter.
    #[tokio::test]
    async fn with_protection_off_the_dispatcher_serves_a_presence_collision_silently_and_remembers_nothing()
     {
        let holder_seen = t_epoch(2_000);
        let row_gone = holder_seen + PEER_TTL;
        let holder = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let presenter = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let holder_hex = holder.address_hash.to_hex_string();
        let presenter_hex = presenter.address_hash.to_hex_string();
        let origin = OriginName::of(&fresh_destination_name());
        let holder_destination =
            destination_address(&origin.0, &holder.address_hash).to_hex_string();
        let (trust, tmp) = TrustList::default()
            .identity(&holder_hex, true)
            .identity(&presenter_hex, true)
            .open("request-dispatch-presence-off-silent");
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), holder_seen).unwrap());
        peers.observe(
            PeerSighting {
                destination_hash: holder_destination.clone(),
                identity_hash: holder_hex.clone(),
                name_hash: hex_lower(&origin.0),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            holder_seen,
        );
        let surface = Arc::new(RecordingSurface::default());
        trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn InstancePresence>);
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust.clone(), sink.clone());
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(TEST_PATH, recorder.clone()).unwrap();
        let on_test_path = |identity: Identity| {
            let mut request = admitted_knock(identity, origin);
            request.path_hash = PathHash::of(TEST_PATH);
            request.data = Envelope::new(origin, Value::from("hello")).into_value();
            request
        };
        let before = fs::read(trust.path()).unwrap();

        for _ in 0..2 {
            let reply = dispatcher
                .handle_at(on_test_path(presenter), row_gone - Duration::from_secs(1))
                .await;
            assert!(
                matches!(reply, Reply::Value(_)),
                "with protection off the identity's own grant serves it"
            );
        }
        assert_eq!(recorder.seen_count(), 2);
        assert_eq!(recorder.last().identity, Some(presenter.address_hash));
        assert_eq!(sink.count(), 0, "a trusted presenter is not a knock");
        assert_eq!(
            surface.count(),
            0,
            "the protection-off warning is the announce path's, told when the instance is heard"
        );
        assert!(
            trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "nothing is marked for a presence collision"
        );
        assert_eq!(fs::read(trust.path()).unwrap(), before);

        // Served, so never remembered: protection on with the holder's row gone admits.
        trust.set_collision_protection(true);
        let reply = dispatcher
            .handle_at(on_test_path(presenter), row_gone + Duration::from_secs(1))
            .await;
        assert!(
            matches!(reply, Reply::Value(_)),
            "a served presence collision armed no memory"
        );
        assert_eq!(recorder.seen_count(), 3);
        assert_eq!(surface.count(), 0);
        assert_eq!(fs::read(trust.path()).unwrap(), before);
    }

    /// `/knock` is the dispatcher's own. Registering over it is refused, and the built-in
    /// handler goes on serving it: nil back, nothing knocked, the usurper never entered.
    #[tokio::test]
    async fn registering_over_knock_is_refused_and_displaces_nothing() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .identity(&identity_hex, true)
            .open("request-dispatch-knock-reserved");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());
        let usurper = Arc::new(Recorder::default());

        assert!(matches!(
            dispatcher.register(KNOCK_PATH, usurper.clone()),
            Err(ReservedPath(path)) if path == KNOCK_PATH
        ));

        let request = admitted_knock(identity, OriginName::of(&fresh_destination_name()));
        let reply = RequestHandler::handle(&dispatcher, request).await;

        assert!(matches!(reply, Reply::Value(Value::Nil)));
        assert_eq!(
            sink.count(),
            0,
            "a trusted instance calling /knock has nothing to knock for"
        );
        assert_eq!(usurper.seen_count(), 0);
    }

    /// An identity untrusted between `admit` and `handle` is no longer in the list at all,
    /// which under the destination rules alone would be default-closed: a knock and a
    /// refusal. `handle` drops it instead, like `admit` would have.
    #[tokio::test]
    async fn an_identity_untrusted_before_handle_is_answered_silently() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let (trust, _tmp) = TrustList::default().open("request-dispatch-untrusted-late");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());
        let request = admitted_knock(identity, OriginName::of(&fresh_destination_name()));

        let reply = RequestHandler::handle(&dispatcher, request).await;

        assert!(matches!(reply, Reply::Silent));
        assert_eq!(sink.count(), 0, "an unknown identity never knocks");
    }

    /// The store ranks a denied destination above a blocked identity, which would answer a
    /// blocked peer asking from a denied instance with refusal bytes. `handle` settles the
    /// identity before the destination is ever judged, so the peer still hears nothing.
    #[tokio::test]
    async fn a_blocked_identity_on_a_denied_destination_is_answered_silently() {
        let identity = *TransportIdentity::new_from_rand(OsRng).as_identity();
        let origin = OriginName::of(&fresh_destination_name());
        let destination = destination_address(&origin.0, &identity.address_hash);
        let (trust, _tmp) = TrustList::default()
            .block(&identity.address_hash.to_hex_string())
            .deny(&destination.to_hex_string())
            .open("request-dispatch-blocked-denied");
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());

        let reply = RequestHandler::handle(&dispatcher, admitted_knock(identity, origin)).await;

        assert!(
            matches!(reply, Reply::Silent),
            "not a refusal a peer can read"
        );
        assert_eq!(sink.count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn untrusted_destination_knocks_and_then_refuses() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().identity(&identity_hex(&requester), false);
        let gate = gate(&responder, recorder.clone(), &list, "request-gate-knock");
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let err = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::from("intro"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        let (identity, destination, path_hash, data) = gate.sink.only();
        assert_eq!(identity, identity_hex(&requester));
        assert_eq!(
            destination,
            requester_destination_hex(&requester),
            "the knock names the requester's own instance"
        );
        assert_eq!(path_hash, PathHash::of(TEST_PATH));
        assert_eq!(data, None, "only /knock carries the body to the sink");
        let name_hash = gate.sink.only_name_hash();
        assert_eq!(name_hash, crate::mesh::hex_lower(&requester.origin.0));
        let decoded: [u8; NAME_HASH_LEN] = crate::mesh::decode_hex(&name_hash)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            destination_address(&decoded, &requester.identity.as_identity().address_hash)
                .to_hex_string(),
            destination,
            "the knock carries the name hash that, with the identity, derives its destination"
        );
        assert_eq!(recorder.seen_count(), 0);
        assert_debug_logged(&format!(
            "from {} on link {}: refused: DefaultClosed (filed as a request to be trusted)",
            &identity_hex(&requester)[..8],
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denied_destination_refuses_without_a_knock() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default()
            .identity(&identity_hex(&requester), true)
            .deny(&requester_destination_hex(&requester));
        let gate = gate(&responder, recorder.clone(), &list, "request-gate-denied");
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let err = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::Nil,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(gate.sink.count(), 0, "a deny is final, not a knock");
        assert_eq!(recorder.seen_count(), 0);
        assert_debug_logged(&format!(
            "from {} on link {}: refused: DestinationDenied",
            &identity_hex(&requester)[..8],
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    /// Default-closed, a denied instance, an instance bound to another identity and a body
    /// that names no instance are all refused with the same bytes, so a refusal never tells
    /// the peer which of the four it hit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_refusal_is_the_same_bytes_on_the_wire() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let identity = identity_hex(&requester);
        let destination = requester_destination_hex(&requester);
        let foreign = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let states = [
            (TrustList::default().identity(&identity, false), false),
            (
                TrustList::default()
                    .identity(&identity, true)
                    .deny(&destination),
                false,
            ),
            (
                TrustList::default().identity(&identity, false).destination(
                    &destination_address(&requester.origin.0, &foreign).to_hex_string(),
                    &foreign.to_hex_string(),
                ),
                false,
            ),
            (TrustList::default().identity(&identity, true), true),
        ];

        let mut tails = Vec::new();
        for (n, (list, raw_body)) in states.iter().enumerate() {
            let _gate = gate(
                &responder,
                recorder.clone(),
                list,
                &format!("request-bytes-{n}"),
            );
            let mut events = requester.transport.out_link_events();
            let result = if *raw_body {
                let link = identified_link(&requester, &responder, &desc).await;
                request_on_link(
                    &requester.transport,
                    &link,
                    TEST_PATH,
                    Value::from(n),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
            } else {
                requester.request(&desc, TEST_PATH, Value::from(n)).await
            };
            let err = result.unwrap_err();
            assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
            let payloads = awaited_response_payloads(&mut events, 1).await;
            assert_eq!(payloads.len(), 1, "one response per request");
            let payload = &payloads[0];
            assert_eq!(&payload[..3], &[0x92, 0xc4, 0x10], "array(2), bin8(16)");
            tails.push((payload.len(), payload[19..].to_vec()));
        }

        assert_eq!(tails.len(), 4);
        assert!(
            tails.iter().all(|tail| tail == &tails[0]),
            "every refusal must be the same bytes: {tails:?}"
        );
        assert_eq!(tails[0].1, vec![0xcc, 0xf1]);
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
        responder.stop().await;
    }

    #[test]
    fn destination_address_matches_upstream_derivation() {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let name = fresh_destination_name();
        let upstream = SingleInputDestination::new(identity.clone(), name)
            .desc
            .address_hash;
        let identity_hash = identity.as_identity().address_hash;

        assert_eq!(
            destination_address(
                name.as_name_hash_slice().try_into().unwrap(),
                &identity_hash
            ),
            upstream
        );
        assert_eq!(
            destination_address(&OriginName::of(&name).0, &identity_hash),
            upstream,
            "the origin carries exactly the bytes the derivation reads"
        );
    }

    /// A body that names no instance leaves nothing for the destination tier to judge, so
    /// a known identity sending one is refused outright, even one trusted everywhere: no
    /// knock, since there is no instance to knock for, and no handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_envelope_from_a_known_identity_is_refused_without_a_knock() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().identity(&identity_hex(&requester), true);
        let gate = gate(
            &responder,
            recorder.clone(),
            &list,
            "request-gate-malformed",
        );
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();

        let bodies = [
            Value::Nil,
            Value::Map(vec![
                (Value::from("v"), Value::from(MESH_PROTOCOL_VERSION)),
                (
                    Value::from("name_hash"),
                    Value::Binary(requester.origin.0.to_vec()),
                ),
            ]),
        ];
        for body in bodies {
            let err = request_on_link(
                &requester.transport,
                &link,
                TEST_PATH,
                body.clone(),
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                RequestError::Refused(RefusalCode::NoAccess),
                "{body:?}"
            );
        }

        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");
        assert_eq!(
            gate.sink.count(),
            0,
            "nothing to knock for without an instance"
        );
        assert_debug_logged(&format!(
            "from {} on link {}: refused: unverifiable origin",
            &identity_hex(&requester)[..8],
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    /// The real dispatcher over `list` in front of `responder`, with `recorder` on every
    /// path the dispatcher lets a provider take; `/knock` stays the dispatcher's own.
    fn gate_all_paths(
        responder: &Responder,
        recorder: Arc<Recorder>,
        list: &TrustList,
        tag: &str,
    ) -> Gate {
        let (trust, tmp) = list.open(tag);
        let sink = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, sink.clone());
        for path in KNOWN_PATHS.into_iter().filter(|path| *path != KNOCK_PATH) {
            assert!(
                dispatcher
                    .register(path, recorder.clone())
                    .unwrap()
                    .is_none()
            );
        }
        assert!(matches!(
            dispatcher.register(KNOCK_PATH, recorder),
            Err(ReservedPath(path)) if path == KNOCK_PATH
        ));
        responder.adapter.set_handler(Arc::new(dispatcher));
        Gate { sink, _tmp: tmp }
    }

    /// An envelope map built by hand, so a test can name a version this node never sends.
    fn envelope_at(origin: OriginName, version: Option<u16>) -> Value {
        let mut entries = vec![
            (Value::from("name_hash"), Value::Binary(origin.0.to_vec())),
            (Value::from("body"), Value::Nil),
        ];
        if let Some(version) = version {
            entries.insert(0, (Value::from("v"), Value::from(version)));
        }
        Value::Map(entries)
    }

    /// A fully trusted identity on another protocol version is refused with the version
    /// refusal on every path the dispatcher routes, before any handler or the knock sink
    /// sees it: the check sits in the one place all paths pass. A path it has no route for
    /// is dropped before the version is read, so that request hears nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wrong_version_requests_are_refused_on_every_path_without_reaching_a_handler() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().identity(&identity_hex(&requester), true);
        let gate = gate_all_paths(&responder, recorder.clone(), &list, "request-gate-version");
        let link = identified_link(&requester, &responder, &desc).await;
        let link_id = *link.lock().await.id();
        let newer = MESH_PROTOCOL_VERSION + 1;

        for path in KNOWN_PATHS {
            let err = request_on_link(
                &requester.transport,
                &link,
                path,
                envelope_at(requester.origin, Some(newer)),
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                RequestError::UnsupportedVersion {
                    found: Some(newer),
                    min: MESH_PROTOCOL_MIN_SUPPORTED,
                    max: MESH_PROTOCOL_VERSION,
                },
                "{path}"
            );
        }
        let err = request_on_link(
            &requester.transport,
            &link,
            "/echo",
            envelope_at(requester.origin, Some(newer)),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out("/echo"));

        assert_eq!(recorder.seen_count(), 0, "no handler was entered");
        assert_eq!(gate.sink.count(), 0, "a version refusal is not a knock");
        assert_debug_logged(&format!(
            "for {STATUS_PATH} from {} on link {}: refused: unsupported protocol version {newer}",
            &identity_hex(&requester)[..8],
            link_id.to_hex_string()
        ));
        requester.stop().await;
        responder.stop().await;
    }

    /// An envelope with no `v` at all is refused as an unreadable version, not read as
    /// version 1: nothing older than the versioned envelope was ever released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_version_key_is_refused_not_tolerated() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().identity(&identity_hex(&requester), true);
        let gate = gate_all_paths(
            &responder,
            recorder.clone(),
            &list,
            "request-gate-no-version",
        );
        let link = identified_link(&requester, &responder, &desc).await;

        let err = request_on_link(
            &requester.transport,
            &link,
            MESSAGE_PATH,
            envelope_at(requester.origin, None),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err,
            RequestError::UnsupportedVersion {
                found: None,
                min: MESH_PROTOCOL_MIN_SUPPORTED,
                max: MESH_PROTOCOL_VERSION,
            }
        );
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");
        assert_eq!(gate.sink.count(), 0);
        requester.stop().await;
        responder.stop().await;
    }

    /// Identity is settled before the version is read: an identity the list does not
    /// name hears silence on a wrong version too, never the version refusal, so a
    /// stranger cannot learn what this node speaks by naming a version it does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_identity_on_a_wrong_version_still_hears_silence() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let gate = gate_all_paths(
            &responder,
            recorder.clone(),
            &TrustList::default(),
            "request-gate-stranger-version",
        );
        let link = identified_link(&requester, &responder, &desc).await;

        let err = request_on_link(
            &requester.transport,
            &link,
            MESSAGE_PATH,
            envelope_at(requester.origin, Some(MESH_PROTOCOL_VERSION + 1)),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert!(matches!(err, RequestError::Timeout { .. }), "{err:?}");
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");
        assert_eq!(gate.sink.count(), 0, "an unknown identity never knocks");
        requester.stop().await;
        responder.stop().await;
    }

    /// The instance a request names is bound to the identity proven on the link. A peer
    /// that names the origin of an instance trusted under another identity is judged as
    /// its own instance of that name, which the list does not know, so the trust the user
    /// gave identity B cannot be borrowed by identity A; and since the list binds that
    /// instance to B, the refusal is identity changed and no knock is filed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claimed_instance_is_bound_to_the_proven_identity() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let identity_b = TransportIdentity::new_from_rand(OsRng);
        let identity_b = identity_b.as_identity().address_hash;
        let borrowed = destination_address(&requester.origin.0, &identity_b);
        let list = TrustList::default()
            .identity(&identity_hex(&requester), false)
            .destination(&borrowed.to_hex_string(), &identity_b.to_hex_string());
        let gate = gate(&responder, recorder.clone(), &list, "request-gate-bound");

        let err = requester
            .request(&desc, TEST_PATH, Value::from("mine?"))
            .await
            .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            gate.sink.count(),
            0,
            "an instance the list binds to another identity does not knock"
        );
        assert_eq!(recorder.seen_count(), 0, "the handler was never entered");
        link_in_refusal_log(&identity_hex(&requester)[..8], "refused: IdentityChanged");
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusted_destination_is_served_and_placeholders_answer_typed_errors() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let list = TrustList::default().destination(
            &requester_destination_hex(&requester),
            &identity_hex(&requester),
        );
        let gate = gate(&responder, recorder.clone(), &list, "request-gate-served");

        let outcome = requester
            .request(&desc, TEST_PATH, Value::from("ping"))
            .await
            .unwrap();
        assert_eq!(outcome, Value::from("ping"));
        let seen = recorder.last();
        assert_eq!(
            seen.identity,
            Some(requester.identity.as_identity().address_hash)
        );
        assert_eq!(
            seen.destination,
            Some(requester_destination(&requester)),
            "the handler sees the requester's own instance"
        );
        assert_eq!(seen.path_hash, PathHash::of(TEST_PATH));
        assert_debug_logged(&format!(
            "Mesh request {} for hash {} from {} on link {}: served: DestinationTrusted",
            seen.request_id,
            PathHash::of(TEST_PATH),
            &identity_hex(&requester)[..8],
            seen.link_id.to_hex_string()
        ));

        let outcome = requester
            .request(&desc, STATUS_PATH, Value::Nil)
            .await
            .unwrap();
        assert_eq!(
            DispatchError::from_value(&outcome),
            Some(DispatchError::NoProvider {
                path: STATUS_PATH.to_string(),
            })
        );
        assert_debug_logged(&format!(
            " for /status from {} on link {}: no provider: DestinationTrusted",
            &identity_hex(&requester)[..8],
            seen.link_id.to_hex_string()
        ));

        let outcome = requester
            .request(&desc, MESSAGE_PATH, Value::Nil)
            .await
            .unwrap();
        assert_eq!(
            DispatchError::from_value(&outcome),
            Some(DispatchError::NoProvider {
                path: MESSAGE_PATH.to_string(),
            })
        );

        let outcome = requester
            .request(&desc, KNOCK_PATH, Value::from("hello"))
            .await
            .unwrap();
        assert_eq!(outcome, Value::Nil);
        assert_eq!(
            gate.sink.count(),
            0,
            "a trusted instance calling /knock has nothing to knock for"
        );
        assert_debug_logged(&format!(
            "Mesh knock from {} on link {} is not a knock: already trusted from {}",
            &identity_hex(&requester)[..8],
            seen.link_id.to_hex_string(),
            &requester_destination_hex(&requester)[..8]
        ));
        assert_eq!(recorder.seen_count(), 1);
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_beyond_the_handler_slots_are_dropped_silently() {
        install_log_collector();
        let stall = Arc::new(Stall::default());
        let (responder, requester, desc) = pair(stall.clone()).await;
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let in_flight: Vec<_> = (0..MAX_CONCURRENT_INBOUND_REQUESTS)
            .map(|_| {
                let transport = requester.transport.clone();
                let link = link.clone();
                tokio::spawn(async move {
                    request_on_link(
                        &transport,
                        &link,
                        "/slow",
                        Value::Nil,
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                })
            })
            .collect();
        wait_until("every handler slot to be taken", || {
            stall.entered.load(Ordering::SeqCst) == MAX_CONCURRENT_INBOUND_REQUESTS
        })
        .await;

        let err = request_on(
            &requester,
            &link,
            "/slow",
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out("/slow"));
        assert_eq!(
            stall.entered.load(Ordering::SeqCst),
            MAX_CONCURRENT_INBOUND_REQUESTS
        );
        assert_debug_logged(&format!(
            "on link {}: all {MAX_CONCURRENT_INBOUND_REQUESTS} handler slots are busy",
            link_id.to_hex_string()
        ));
        for task in in_flight {
            task.abort();
        }
        requester.stop().await;
        responder.stop().await;
    }

    /// The slot bound is one count for every path the adapter serves, and a request it
    /// drops is dropped for good: once the busy handlers let go, the dropped request is
    /// never run late, while a fresh one is served at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_dropped_for_busy_slots_is_never_served_once_they_free() {
        install_log_collector();
        let (stall, release) = ReleasableStall::new();
        let (responder, requester, desc) = pair(stall.clone()).await;
        let link = open_link(&requester.transport, &desc, "/slow", link_deadline())
            .await
            .unwrap();
        let link_id = *link.lock().await.id();

        let in_flight: Vec<_> = (0..MAX_CONCURRENT_INBOUND_REQUESTS)
            .map(|_| {
                let transport = requester.transport.clone();
                let link = link.clone();
                tokio::spawn(async move {
                    request_on_link(
                        &transport,
                        &link,
                        "/slow",
                        Value::Nil,
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                })
            })
            .collect();
        wait_until("every handler slot to be taken", || {
            stall.entered.load(Ordering::SeqCst) == MAX_CONCURRENT_INBOUND_REQUESTS
        })
        .await;

        // A different registered path on the same link shares the one bound.
        let err = request_on(
            &requester,
            &link,
            "/echo",
            Value::from("dropped"),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out("/echo"));
        assert_debug_logged(&format!(
            "on link {}: all {MAX_CONCURRENT_INBOUND_REQUESTS} handler slots are busy",
            link_id.to_hex_string()
        ));
        assert_eq!(
            stall.entered.load(Ordering::SeqCst),
            MAX_CONCURRENT_INBOUND_REQUESTS
        );

        release.send(true).unwrap();
        for task in in_flight {
            let outcome = task.await.unwrap().unwrap();
            assert_eq!(outcome, Value::from("released"));
        }
        wait_until("every handler slot to be free again", || {
            responder.adapter.available_permits() == MAX_CONCURRENT_INBOUND_REQUESTS
        })
        .await;
        assert_eq!(
            stall.entered.load(Ordering::SeqCst),
            MAX_CONCURRENT_INBOUND_REQUESTS,
            "the request dropped while the slots were busy must not run once they are free"
        );

        let outcome = request_on(
            &requester,
            &link,
            "/echo",
            Value::from("after"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("released"));
        assert_eq!(
            stall.entered.load(Ordering::SeqCst),
            MAX_CONCURRENT_INBOUND_REQUESTS + 1,
            "only the fresh request reaches the handler"
        );
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handler_past_its_timeout_answers_nothing_and_frees_its_slot() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        recorder.queue(Script::Hang);
        let responder = Responder::listen_with_timeout(
            recorder.clone(),
            LEGACY_LINK_MTU,
            Duration::from_millis(300),
        )
        .await;
        let mut requester = Requester::connect(responder.port, LEGACY_LINK_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;

        let err = link::request(
            &requester.transport,
            &requester.identity,
            &desc,
            "/slow",
            requester.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out("/slow"));
        let seen = recorder.last();
        let warned = format!(
            "Mesh request {} on link {} was not handled within 300ms; sent nothing",
            seen.request_id,
            seen.link_id.to_hex_string()
        );
        assert!(
            warn_snapshot().iter().any(|message| message == &warned),
            "expected {warned:?}"
        );
        wait_until("the hung handler to be dropped", || {
            recorder.abandoned_count() == 1
        })
        .await;
        wait_until("the handler slot to be freed", || {
            responder.adapter.available_permits() == MAX_CONCURRENT_INBOUND_REQUESTS
        })
        .await;
        let outcome = requester
            .request(&desc, "/echo", Value::from("after"))
            .await
            .unwrap();
        assert_eq!(outcome, Value::from("after"));
        requester.stop().await;
        responder.stop().await;
    }

    /// Two requests to the same destination share one link, and the second arrives on it
    /// already proven: the handler sees the same link id and the same identity both times,
    /// with no second link and no second identify.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_requests_reuse_one_link_and_arrive_under_the_same_identity() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;

        requester.request(&desc, "/echo", Value::Nil).await.unwrap();
        let first = recorder.last();
        requester.request(&desc, "/echo", Value::Nil).await.unwrap();
        let second = recorder.last();

        assert_eq!(first.link_id, second.link_id);
        let identity = Some(requester.identity.as_identity().address_hash);
        assert_eq!(first.identity, identity);
        assert_eq!(second.identity, identity);
        assert_eq!(recorder.seen_count(), 2);
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_runtime_serves_through_its_dispatcher_from_the_start() {
        install_log_collector();
        let pair = NodePair::start_as_started("request-runtime-dispatcher").await;
        let stranger = TransportIdentity::new_from_rand(OsRng);

        let err = link::request(
            &pair.responder.transport,
            &stranger,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, timed_out(STATUS_PATH));
        assert_eq!(pair.recorder_a.seen_count(), 0);
        assert!(pair.trust_records_of_others().is_empty());
        let from = format!(
            "from {} on link",
            &stranger.as_identity().address_hash.to_hex_string()[..8]
        );
        assert!(
            debug_snapshot()
                .iter()
                .any(|m| m.contains(&from) && m.ends_with("dropped: unknown identity")),
            "node A must drop the stranger before decoding"
        );
        pair.stop_node_a().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_runtime_dispatcher_takes_a_provider_after_start() {
        let peer = TransportIdentity::new_from_rand(OsRng);
        let peer_hex = peer.as_identity().address_hash.to_hex_string();
        let pair = NodePair::start_with(
            "request-runtime-register",
            |_| {},
            |_| TrustList::default().identity(&peer_hex, true),
        )
        .await;
        let ask = |body: Value| {
            link::request(
                &pair.responder.transport,
                &peer,
                &pair.a_desc,
                MESSAGE_PATH,
                pair.responder.envelope(body),
                short_options(),
            )
        };

        let outcome = ask(Value::from("ping")).await.unwrap();
        assert_eq!(
            DispatchError::from_value(&outcome),
            Some(DispatchError::NoProvider {
                path: MESSAGE_PATH.to_string(),
            }),
            "{MESSAGE_PATH} is a placeholder until the node is installed into a slot"
        );
        assert_eq!(pair.recorder_a.seen_count(), 0);

        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        assert!(
            pair.node_a
                .dispatcher()
                .register(STATUS_PATH, pair.recorder_a.clone())
                .unwrap()
                .is_some(),
            "installing the node into a slot registered the {STATUS_PATH} provider"
        );
        assert_eq!(
            ask(Value::from("ping")).await.unwrap_err(),
            RequestError::Refused(RefusalCode::InvalidData),
            "the installed peer handler refuses a body that is not a message"
        );
        let message = OutboundPeer::new(PeerKind::Message, "ping", None, None, None).unwrap();
        let outcome = ask(to_request_body(&message, 1_700_000_000.0))
            .await
            .unwrap();
        assert!(is_received_reply(&outcome, &message.id), "{:?}", outcome);
        assert_eq!(slot.peer_inbox().len(), 1);
        let punctuated = OutboundPeer {
            id: "Abc-1.2:x".to_string(),
            ..message.clone()
        };
        let outcome = ask(to_request_body(&punctuated, 1_700_000_000.0))
            .await
            .unwrap();
        assert!(
            is_received_reply(&outcome, "Abc-1.2:x"),
            "the raw wire id is acknowledged: {:?}",
            outcome
        );
        assert_eq!(slot.peer_inbox().len(), 2);
        assert_eq!(pair.recorder_a.seen_count(), 0);

        assert!(
            pair.node_a
                .dispatcher()
                .register(MESSAGE_PATH, pair.recorder_a.clone())
                .unwrap()
                .is_some(),
            "registering over {MESSAGE_PATH} displaces the slot's peer handler"
        );

        let outcome = ask(Value::from("ping")).await.unwrap();
        assert_eq!(outcome, Value::from("ping"));
        assert_eq!(pair.recorder_a.seen_count(), 1);
        let seen = pair.recorder_a.last();
        assert_eq!(seen.path_hash, PathHash::of(MESSAGE_PATH));
        assert_eq!(
            seen.destination,
            Some(destination_address(
                &pair.responder.origin().0,
                &peer.as_identity().address_hash
            )),
            "the provider sees the requester's instance under the identity it proved"
        );
        pair.stop_node_a().await;
    }

    /// The origin a request names is read from the state `rekey` replaces, so after a rekey
    /// the far side derives the fork's destination from it and never the original's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_after_rekey_claims_the_fork_instance() {
        let pair = NodePair::start("request-runtime-rekey-origin").await;
        pair.introduce_b_to_a().await;
        let list =
            TrustList::default().identity(&pair.a_desc.identity.address_hash.to_hex_string(), true);
        let _gate = gate(
            &pair.responder,
            pair.recorder_b.clone(),
            &list,
            "request-runtime-rekey-origin-trust",
        );
        let original_hash = pair.node_a.destination_hash().await;
        pair.node_a
            .rekey(ForkRekey {
                original_instance_id: Some(pair.node_a.instance_id().await),
                fork_instance_id: Session::default().ensure_mesh_instance_id().to_string(),
            })
            .await
            .unwrap();
        let fork_hash = pair.node_a.destination_hash().await;
        assert_ne!(fork_hash, original_hash);

        pair.node_a
            .request(
                &pair.responder.desc,
                TEST_PATH,
                Value::from("from the fork"),
                RequestOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(
            pair.recorder_b
                .last()
                .destination
                .map(|hash| hash.to_hex_string()),
            Some(fork_hash),
            "the far side must see the fork's instance, not the one the node started as"
        );
        pair.stop_node_a().await;
    }

    /// The destination registered at start serves every known path, and so does the one
    /// a rekey registers in its place: each is put behind the handler before it reaches
    /// the transport, so no request can find a destination without its handlers. The
    /// fork's destination is then asked for real, from a peer that learned it off the
    /// rekey's announce, and the request reaches node A's handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_known_path_is_registered_on_the_destination_at_start_and_after_a_rekey() {
        let pair = NodePair::start("request-runtime-registered-paths").await;
        assert_eq!(pair.node_a.registered_request_paths().await, KNOWN_PATHS);

        let original_hash = pair.node_a.destination_hash().await;
        // Node B would otherwise hold the fork's announce as a second one on a young
        // interface; subscribing before the rekey means it cannot be missed either.
        pair.responder.hear_every_announce().await;
        let mut b_announces = pair.responder.transport.recv_announces().await;
        pair.node_a
            .rekey(ForkRekey {
                original_instance_id: Some(pair.node_a.instance_id().await),
                fork_instance_id: Session::default().ensure_mesh_instance_id().to_string(),
            })
            .await
            .unwrap();
        let fork_hash = pair.node_a.destination_hash().await;
        assert_ne!(fork_hash, original_hash);
        assert_eq!(
            pair.node_a.registered_request_paths().await,
            KNOWN_PATHS,
            "the fork's destination must serve every known path too"
        );

        // The library drops a request whose link names a destination the transport has
        // not learned, so node B needs the fork's announce before it can ask.
        let fork_desc = loop {
            let event = timeout(INTEROP_TIMEOUT, b_announces.recv())
                .await
                .expect("node B must hear the fork's announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash.to_hex_string() == fork_hash {
                break desc;
            }
        };
        let seen_before = pair.recorder_a.seen_count();
        pair.recorder_a
            .queue(Script::Reply(Reply::Value(Value::from("from the fork"))));
        let outcome = pair
            .b_asks_destination(
                &fork_desc,
                STATUS_PATH,
                Value::Nil,
                RequestOptions::default(),
            )
            .await;
        assert_eq!(outcome, Value::from("from the fork"));
        assert_eq!(
            pair.recorder_a.seen_count(),
            seen_before + 1,
            "the fork's destination must hand the request to node A's handler"
        );
        pair.stop_node_a().await;
    }

    /// Registration after a rekey is judged where a peer feels it: node B, having learned
    /// the fork's announce, asks the fork's destination every known path in turn and each
    /// one reaches node A's handler, while a path the node never registers is dropped by
    /// the library on that same destination with no handler entered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_known_path_on_the_fork_destination_is_served_and_an_unknown_one_is_silence() {
        let pair = NodePair::start("request-runtime-fork-every-path").await;
        pair.responder.hear_every_announce().await;
        let mut b_announces = pair.responder.transport.recv_announces().await;
        pair.node_a
            .rekey(ForkRekey {
                original_instance_id: Some(pair.node_a.instance_id().await),
                fork_instance_id: Session::default().ensure_mesh_instance_id().to_string(),
            })
            .await
            .unwrap();
        let fork_hash = pair.node_a.destination_hash().await;
        let fork_desc = loop {
            let event = timeout(INTEROP_TIMEOUT, b_announces.recv())
                .await
                .expect("node B must hear the fork's announce")
                .unwrap();
            let desc = event.destination.lock().await.desc;
            if desc.address_hash.to_hex_string() == fork_hash {
                break desc;
            }
        };

        let seen_before = pair.recorder_a.seen_count();
        for (served, path) in KNOWN_PATHS.iter().enumerate() {
            pair.recorder_a
                .queue(Script::Reply(Reply::Value(Value::from(*path))));
            let outcome = pair
                .b_asks_destination(&fork_desc, path, Value::Nil, RequestOptions::default())
                .await;
            assert_eq!(
                outcome,
                Value::from(*path),
                "the fork's destination must serve {path}"
            );
            assert_eq!(
                pair.recorder_a.seen_count(),
                seen_before + served + 1,
                "{path} must reach node A's handler on the fork's destination"
            );
        }

        // A path with no handler on the fork is the library's to drop: nothing is heard
        // and the handler count does not move.
        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &fork_desc,
            TEST_PATH,
            pair.responder.envelope(Value::Nil),
            RequestOptions {
                request_timeout: SHORT_REQUEST_TIMEOUT,
                ..RequestOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(TEST_PATH));
        assert_eq!(
            pair.recorder_a.seen_count(),
            seen_before + KNOWN_PATHS.len(),
            "an unregistered path on the fork must not enter the handler"
        );
        pair.stop_node_a().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_runtime_refuses_to_start_on_a_corrupt_trust_list() {
        let (addr, relay, _) = loopback_relay().await;
        let TestNodeAttempt {
            tmp,
            session: _,
            result,
        } = TestNode::new("request-runtime-corrupt-trust")
            .rnsd_port(addr.port())
            .prepare(|paths| {
                let trust_path = mesh_config_dir(&paths.config_dir).join("trust.yaml");
                fs::create_dir_all(trust_path.parent().unwrap()).unwrap();
                fs::write(
                    &trust_path,
                    format!("version: {TRUST_FILE_VERSION}\nidentities: [not, a, map]\n"),
                )
                .unwrap();
            })
            .try_start()
            .await;
        let paths = mesh_paths(&tmp);
        let identity_path = paths.identity_path;
        let trust_path = mesh_config_dir(&paths.config_dir).join("trust.yaml");

        let Err(err) = result else {
            panic!("a corrupt trust list must refuse the start");
        };

        let text = format!("{err:#}");
        assert!(
            text.contains(&trust_path.display().to_string()),
            "the error must name the trust file: {text}"
        );
        assert!(
            text.contains(&format!(
                "could not be parsed as version {TRUST_FILE_VERSION}"
            )),
            "the refusal must be the shape failure, not the version gate: {text}"
        );
        assert!(
            !identity_path.exists(),
            "a refused start must not mint an identity"
        );
        relay.abort();
    }

    /// A start whose first announce fails has already put its handlers on a registered
    /// destination, so unwinding it waits for them the way a stop does before the instance
    /// and identity locks go, and leaves nothing behind that a second start trips over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_whose_first_announce_fails_drains_its_handlers_and_releases_its_locks() {
        let (addr, relay, _) = loopback_relay().await;
        let tmp = TempDir::new("request-runtime-announce-failed");
        let paths = mesh_paths(&tmp);
        let mut session = Session::default();
        let instance_id = session.ensure_mesh_instance_id().to_string();
        // The identity is minted ahead of the start so the destination it will register
        // is known, which is what the announce fault is keyed by.
        let identity =
            to_transport_private_identity(&load_or_mint_identity(&paths.identity_path).unwrap());
        let hash = SingleInputDestination::new(identity, session_destination_name(&instance_id))
            .desc
            .address_hash;
        fail_next_announce_of(hash);
        let drained_before = DRAINED_ON_ABANDON.load(Ordering::SeqCst);

        let Err(err) = TestNode::untagged()
            .rnsd_port(addr.port())
            .start_in(&tmp, &mut session)
            .await
        else {
            panic!("a failed first announce must refuse the start");
        };

        let text = format!("{err:#}");
        assert!(
            text.contains(&format!(
                "Telling the mesh that session address {} is online failed for the test",
                hash.to_hex_string()
            )),
            "the refusal must be the announce's: {text}"
        );
        assert_eq!(
            DRAINED_ON_ABANDON.load(Ordering::SeqCst),
            drained_before + 1,
            "the abandoned start must wait for its request handlers"
        );

        let node = TestNode::untagged()
            .rnsd_port(addr.port())
            .start_in(&tmp, &mut session)
            .await
            .expect("the abandoned start must release the instance and identity locks");
        let slot = Arc::new(MeshSlot::default());
        slot.install(node).unwrap();
        assert!(slot.stop().await.unwrap());
        relay.abort();
    }

    /// A peer the list knows but does not admit must learn nothing about which paths are
    /// served: the refusal for a served path and for a known path nobody provides is the
    /// same bytes, under the default-closed rule (which knocks for each) and under a deny
    /// (which does not), and neither ever reaches a handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unadmitted_peer_cannot_tell_a_served_path_from_an_unprovided_one() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let identity = identity_hex(&requester);
        let destination = requester_destination_hex(&requester);
        let lists = [
            TrustList::default().identity(&identity, false),
            TrustList::default()
                .identity(&identity, true)
                .deny(&destination),
        ];
        let knocks_expected = [2, 0];
        let paths = [TEST_PATH, STATUS_PATH];

        let mut tails = Vec::new();
        for (n, list) in lists.iter().enumerate() {
            let gate = gate(
                &responder,
                recorder.clone(),
                list,
                &format!("request-path-leak-{n}"),
            );
            for path in paths {
                let mut events = requester.transport.out_link_events();
                let err = requester
                    .request(&desc, path, Value::from(path))
                    .await
                    .unwrap_err();
                assert_eq!(
                    err,
                    RequestError::Refused(RefusalCode::NoAccess),
                    "{path} under list {n}"
                );
                let payloads = awaited_response_payloads(&mut events, 1).await;
                assert_eq!(payloads.len(), 1, "one response to {path} under list {n}");
                tails.push(payloads[0][19..].to_vec());
            }
            assert_eq!(
                gate.sink.count(),
                knocks_expected[n],
                "knocks under list {n}"
            );
            if knocks_expected[n] > 0 {
                let knocked: Vec<PathHash> = gate
                    .sink
                    .knocks
                    .lock()
                    .iter()
                    .map(|k| k.path_hash)
                    .collect();
                assert_eq!(
                    knocked,
                    paths.iter().map(|p| PathHash::of(p)).collect::<Vec<_>>(),
                    "a default-closed knock names the path that was asked for"
                );
            }
        }

        assert_eq!(tails.len(), 4);
        assert!(
            tails.iter().all(|tail| tail == &tails[0]),
            "every refusal must be the same bytes: {tails:?}"
        );
        assert_eq!(recorder.seen_count(), 0, "no handler was entered");
        // The identity tier runs at admission (see the stranger tests). The destination
        // tier cannot: a knock has to name the path that was asked for and the refusal log
        // line names it too, and that needs the request body. So each of these four
        // refusals admits exactly one request from an identity the user listed, and never
        // more than that.
        assert_eq!(
            responder.adapter.admitted_count(),
            4,
            "one admission per known-identity refusal, none beyond"
        );
        assert!(
            debug_snapshot()
                .iter()
                .any(|m| m.contains("refused: DefaultClosed (filed as a request to be trusted)"))
                && debug_snapshot()
                    .iter()
                    .any(|m| m.contains("refused: DestinationDenied")),
            "each refusal names the rule that fired"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// The knock path is not a way in for identities the list has never seen, and a link
    /// that never proved an identity is not served even on a registered path: both get no
    /// bytes back, no knock, no admission, and never reach a handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranger_cannot_knock_and_an_anonymous_link_is_not_served() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let gate = gate(
            &responder,
            recorder.clone(),
            &TrustList::default(),
            "request-stranger-knock",
        );

        let proven = identified_link(&requester, &responder, &desc).await;
        let mut events = requester.transport.out_link_events();
        let err = request_on(
            &requester,
            &proven,
            KNOCK_PATH,
            Value::from("let me in"),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(KNOCK_PATH));
        assert!(
            response_payloads(&mut events).is_empty(),
            "a stranger's knock gets no bytes back"
        );
        assert_eq!(
            gate.sink.count(),
            0,
            "a stranger's knock never reaches the sink"
        );

        let anonymous = open_link(&requester.transport, &desc, TEST_PATH, link_deadline())
            .await
            .unwrap();
        let mut events = requester.transport.out_link_events();
        let err = request_on(
            &requester,
            &anonymous,
            TEST_PATH,
            Value::from("hello"),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(TEST_PATH));
        assert!(
            response_payloads(&mut events).is_empty(),
            "an anonymous request gets no bytes back"
        );

        assert_eq!(recorder.seen_count(), 0, "no handler was entered");
        assert_eq!(
            responder.adapter.admitted_count(),
            0,
            "nothing was admitted"
        );
        assert_eq!(gate.sink.count(), 0);
        requester.stop().await;
        responder.stop().await;
    }

    /// Trust is consulted on every request, not once per link: a peer served a moment ago
    /// is dropped on the very same link after the user blocks it. Along the way, a second
    /// `register` hands back the provider it replaces and the replacement is the one that
    /// serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_a_served_peer_drops_its_next_request_on_the_same_link() {
        install_log_collector();
        let pair = NodePair::start_as_started("request-runtime-block-live").await;
        let peer = TransportIdentity::new_from_rand(OsRng);
        let peer_hex = peer.as_identity().address_hash.to_hex_string();
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        pair.node_a
            .trust()
            .trust_identity(
                slot.as_ref(),
                &peer_hex,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let dispatcher = pair.node_a.dispatcher();
        let replaced = Arc::new(Recorder::default());
        assert!(
            dispatcher
                .register(STATUS_PATH, replaced.clone())
                .unwrap()
                .is_some(),
            "the slot's install registered the status provider this replaces"
        );
        assert!(
            dispatcher
                .register(STATUS_PATH, pair.recorder_a.clone())
                .unwrap()
                .is_some(),
            "registering a path again returns the provider it replaces"
        );

        let outcome = link::request(
            &pair.responder.transport,
            &peer,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::from("before")),
            short_options(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("before"));
        assert_eq!(pair.recorder_a.seen_count(), 1);
        assert_eq!(
            replaced.seen_count(),
            0,
            "the replaced provider is never entered"
        );
        let served_on = pair.recorder_a.last().link_id;

        let blocked = pair
            .node_a
            .trust()
            .block_identity(slot.as_ref(), &peer_hex, None, SystemTime::now())
            .unwrap();
        assert!(
            blocked.removed.is_empty(),
            "identity trust alone has no destinations to remove"
        );

        let err = link::request(
            &pair.responder.transport,
            &peer,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::from("after")),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(STATUS_PATH));
        assert_eq!(
            pair.recorder_a.seen_count(),
            1,
            "nothing reaches the provider once the peer is blocked"
        );
        let from = format!(
            "from {} on link {}",
            &peer_hex[..8],
            served_on.to_hex_string()
        );
        assert!(
            debug_snapshot()
                .iter()
                .any(|m| m.contains(&from) && m.ends_with("dropped: blocked identity")),
            "the drop is logged against the same link that was served: {from}"
        );
        pair.stop_node_a().await;
    }

    /// The link a refusal for `prefix` was logged against, read back from the debug log the
    /// way an operator would, so a later request can be matched to the same link.
    fn link_in_refusal_log(prefix: &str, outcome: &str) -> String {
        let from = format!("from {prefix} on link ");
        let line = debug_snapshot()
            .into_iter()
            .find(|m| m.contains(&from) && m.ends_with(outcome))
            .unwrap_or_else(|| panic!("no debug line for {prefix} ends with {outcome:?}"));
        let after = &line[line.find(&from).unwrap() + from.len()..];
        after[..after
            .find(':')
            .expect("the link hash is followed by a colon")]
            .to_string()
    }

    /// The flow a knock exists for. A peer whose identity the list knows asks from an
    /// instance the list does not carry, is knocked for and refused; the user trusts that
    /// instance; the peer's retry over the very same link is served. Nothing reconnects in
    /// between, so the grant, like the block, is read per request rather than per link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusting_a_knocking_instance_serves_its_retry_on_the_same_link() {
        install_log_collector();
        let pair = NodePair::start_as_started("request-runtime-knock-then-trust").await;
        pair.introduce_b_to_a().await;
        let b_identity = pair.responder.dest.lock().await.identity.clone();
        let b_identity_hex = b_identity.as_identity().address_hash.to_hex_string();
        let b_instance_hex = pair.responder.desc.address_hash.to_hex_string();
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        let trust = pair.node_a.trust();
        // Known identity with no listed instance: where a peer stands after the user trusted
        // one of its instances and later withdrew it.
        trust
            .trust_destination(
                slot.as_ref(),
                &b_instance_hex,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        trust
            .untrust_destination(slot.as_ref(), &b_instance_hex, false)
            .unwrap();
        assert_eq!(
            trust.identity_standing(&b_identity_hex),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert!(
            pair.node_a
                .dispatcher()
                .register(STATUS_PATH, pair.recorder_a.clone())
                .unwrap()
                .is_some(),
            "the slot's install registered the status provider this replaces"
        );
        let status = |body: &str| {
            link::request(
                &pair.responder.transport,
                &b_identity,
                &pair.a_desc,
                STATUS_PATH,
                pair.responder.envelope(Value::from(body)),
                short_options(),
            )
        };

        let err = status("may I?").await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            pair.recorder_a.seen_count(),
            0,
            "a knock never enters the handler"
        );
        let knocked_on = link_in_refusal_log(
            &b_identity_hex[..8],
            "refused: DefaultClosed (filed as a request to be trusted)",
        );
        assert_debug_logged(&format!(
            "Mesh knock from {} for destination {} on link {} via",
            &b_identity_hex[..8],
            &b_instance_hex[..8],
            knocked_on
        ));

        let granted = trust
            .trust_destination(
                slot.as_ref(),
                &b_instance_hex,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(granted.change, TrustChange::Added);
        assert_eq!(granted.identity_hash, b_identity_hex);

        let outcome = status("again").await.unwrap();
        assert_eq!(outcome, Value::from("again"));
        assert_eq!(pair.recorder_a.seen_count(), 1);
        let seen = pair.recorder_a.last();
        assert_eq!(
            seen.link_id.to_hex_string(),
            knocked_on,
            "the retry is served on the link that knocked"
        );
        assert_eq!(seen.destination, Some(pair.responder.desc.address_hash));
        assert_eq!(seen.identity, Some(b_identity.as_identity().address_hash));
        assert_debug_logged(&format!(
            "from {} on link {}: served: DestinationTrusted",
            &b_identity_hex[..8],
            knocked_on
        ));
        pair.stop_node_a().await;
    }

    /// A surface that blocks the gate on a barrier until the test lets it go, to prove
    /// nothing on the request path waits for it.
    struct BlockingSurface {
        barrier: Barrier,
        entered: AtomicUsize,
        released: AtomicBool,
    }

    impl KnockSurface for BlockingSurface {
        fn surface(&self, _note: IdleNotify) -> bool {
            self.entered.fetch_add(1, Ordering::SeqCst);
            self.barrier.wait();
            self.released.store(true, Ordering::SeqCst);
            true
        }
    }

    /// Node A's list binds B's instance to another identity and trusts B's identity for all
    /// destinations. B's `/status` is served as any trusted identity's is, the bound record
    /// is marked with B as the identity seen, and one warning reaches the slot's idle sink:
    /// a second round-trip over the same marked record adds nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trusted_for_all_identity_over_a_colliding_record_is_served_its_status_with_one_warning()
     {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-collision-served",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();

        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;

        assert_eq!(card.display_name, None, "a card came back");
        assert_debug_logged(&format!("for /status from {} on link ", &b_identity[..8]));
        assert_debug_logged(": served: IdentityTrusted (over a colliding record)");
        let marked = pair
            .node_a
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.identity.as_deref(),
            Some(bound_to.to_hex_string().as_str()),
            "the grant stays with the identity that proved it"
        );
        assert_eq!(
            marked.key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone())
        );
        wait_until("the warning to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            assert_eq!(notes[0].source, Source::Mesh);
            assert_eq!(
                notes[0].origin,
                NoticeOrigin::Peer(b_identity[..8].to_string())
            );
            let text = notes[0].text.plain();
            assert!(text.starts_with("warning: "), "{text}");
            assert!(text.contains("is served while it asks"), "{text}");
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "{text}"
            );
            assert!(
                text.contains(&format!(".mesh access block user {b_identity}")),
                "{text}"
            );
        }

        pair.status_of_a(&pair.responder.identity, Value::Nil).await;

        assert_eq!(
            idle.0.lock().len(),
            1,
            "the marked record earns no second warning"
        );
        pair.stop_node_a().await;
    }

    /// The same list under `mesh.collision_protection: true`: B's `/knock` is refused
    /// `NoAccess`, no knock is filed, the record is marked all the same, and the human
    /// gets the error rather than the warning, once: a second refusal over the marked
    /// record adds nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn collision_protection_refuses_a_trusted_for_all_identity_over_a_colliding_record() {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-collision-protected",
            |config| config.collision_protection = true,
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();
        let knock = || {
            link::request(
                &pair.responder.transport,
                &pair.responder.identity,
                &pair.a_desc,
                KNOCK_PATH,
                pair.responder
                    .envelope(KnockIntro::new("hello").unwrap().to_request_body()),
                short_options(),
            )
        };

        let err = knock().await.unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_debug_logged(&format!("for /knock from {} on link ", &b_identity[..8]));
        assert_debug_logged(": refused: IdentityChanged");
        let marked = pair
            .node_a
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone())
        );
        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "no knock is filed: {notes:#?}");
            assert_eq!(notes[0].source, Source::Mesh);
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains("is refused when it asks"), "{text}");
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "{text}"
            );
        }

        let err = knock().await.unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            idle.0.lock().len(),
            1,
            "the marked record earns no second error"
        );
        pair.stop_node_a().await;
    }

    /// Node A has heard B's instance under another identity trusted for all destinations,
    /// and B's identity is trusted for all destinations too. B's announce finds no record
    /// to mark, so `install`'s peer-table attachment is the only way the rotation shows:
    /// one warning reaches the slot's idle sink and `trust.yaml` is left byte for byte.
    /// With protection off B's `/status` is served, and the served request restates nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_identity_tier_rotation_heard_by_a_started_node_is_warned_about_and_writes_nothing()
    {
        let earlier = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-collision-presence",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .identity(&earlier.to_hex_string(), true)
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let name_hash = hex_lower(&pair.responder.origin().0);
        let earlier_destination = destination_address(&pair.responder.origin().0, &earlier);
        pair.node_a.peers().observe(
            PeerSighting {
                destination_hash: earlier_destination.to_hex_string(),
                identity_hash: earlier.to_hex_string(),
                name_hash,
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::read(&trust_path).unwrap();

        pair.introduce_b_to_a().await;

        wait_until("the warning to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            assert_eq!(notes[0].source, Source::Mesh);
            assert_eq!(
                notes[0].origin,
                NoticeOrigin::Peer(b_identity[..8].to_string())
            );
            let text = notes[0].text.plain();
            assert!(text.starts_with("warning: "), "{text}");
            assert!(text.contains(&earlier.to_hex_string()), "{text}");
            assert!(text.contains(&b_identity), "{text}");
            assert!(text.contains("nothing is marked"), "{text}");
        }
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert!(
            pair.node_a
                .trust()
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );

        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert_eq!(
            idle.0.lock().len(),
            1,
            "the served request restates nothing: {:#?}",
            idle.0.lock()
        );
        pair.stop_node_a().await;
    }

    /// The same identity-tier rotation under `mesh.collision_protection: true`: no record
    /// carries the instance, but the peer table does, so B's announce earns the owner one
    /// `error:` line naming both identities and `.mesh access trust session <B's destination>`, and B's
    /// `/status` request is refused `NoAccess` until then. Nothing is marked, `trust.yaml`
    /// is untouched, and the refused request restates nothing. The refusal outlives the
    /// table: with both rows swept at `PEER_TTL`, B's next request is refused the same way
    /// from the remembered line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn collision_protection_refuses_a_presence_detected_rotation_at_runtime() {
        let earlier = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-collision-presence-protected",
            |config| config.collision_protection = true,
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .identity(&earlier.to_hex_string(), true)
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let name_hash = hex_lower(&pair.responder.origin().0);
        let earlier_destination = destination_address(&pair.responder.origin().0, &earlier);
        pair.node_a.peers().observe(
            PeerSighting {
                destination_hash: earlier_destination.to_hex_string(),
                identity_hash: earlier.to_hex_string(),
                name_hash,
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::read(&trust_path).unwrap();

        pair.introduce_b_to_a().await;
        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            assert_eq!(notes[0].source, Source::Mesh);
            assert_eq!(
                notes[0].origin,
                NoticeOrigin::Peer(b_identity[..8].to_string())
            );
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains(&earlier.to_hex_string()), "{text}");
            assert!(text.contains(&b_identity), "{text}");
            assert!(text.contains("is refused when it asks"), "{text}");
            assert!(!text.contains("is served while it asks"), "{text}");
            assert!(text.contains("nothing is marked"), "{text}");
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "{text}"
            );
        }

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert!(
            pair.node_a
                .trust()
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );
        assert_eq!(
            idle.0.lock().len(),
            1,
            "the refused request restates nothing: {:#?}",
            idle.0.lock()
        );

        let swept = pair.node_a.peers().sweep(SystemTime::now() + PEER_TTL);
        assert!(
            swept.contains(&earlier_destination.to_hex_string()) && swept.contains(&b_instance),
            "both rows are gone: {swept:?}"
        );
        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            RequestError::Refused(RefusalCode::NoAccess),
            "the refusal is remembered with no row left to scan"
        );
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// The one action the `error:` line names ends the presence refusal.
    /// Under `mesh.collision_protection: true` node A refuses B's `/status` (B, trusted
    /// for all destinations, presents an instance A's peer table holds under another such
    /// identity). The human runs the named `.mesh access trust session <B's destination>`: B's next
    /// `/status` is served, the record written is B's own destination grant with no
    /// key-change mark, and the owner hears nothing further: the destination allow is
    /// judged before the identity allow, so the peer table is not consulted for B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusting_the_named_destination_ends_a_presence_refusal_under_protection() {
        let earlier = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-presence-protected-then-trusted",
            |config| config.collision_protection = true,
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .identity(&earlier.to_hex_string(), true)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let name_hash = hex_lower(&pair.responder.origin().0);
        let earlier_destination = destination_address(&pair.responder.origin().0, &earlier);
        pair.node_a.peers().observe(
            PeerSighting {
                destination_hash: earlier_destination.to_hex_string(),
                identity_hash: earlier.to_hex_string(),
                name_hash,
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::read(&trust_path).unwrap();

        pair.introduce_b_to_a().await;
        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        let line = idle.0.lock()[0].text.plain();
        assert!(line.starts_with("error: "), "{line}");
        assert!(
            line.contains(&format!(".mesh access trust session {b_instance}")),
            "the line names the action: {line}"
        );

        let outcome = pair
            .node_a
            .trust()
            .trust_destination(
                slot.as_ref(),
                &b_instance,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(outcome.change, crate::mesh::trust::TrustChange::Added);
        assert!(
            outcome.superseded.is_empty(),
            "no record carried the instance, so nothing is superseded: {:?}",
            outcome.superseded
        );

        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_eq!(
            pair.node_a
                .trust()
                .authorize_origin(
                    &pair.responder.desc.identity.address_hash,
                    &pair.responder.origin().0
                )
                .verdict,
            crate::mesh::trust::Verdict {
                decision: crate::mesh::trust::Decision::Allow,
                rule: Rule::DestinationTrusted,
            }
        );
        let records = pair.node_a.trust().records();
        let b_record = records
            .iter()
            .find(|record| record.hash == b_instance)
            .unwrap_or_else(|| panic!("B's destination grant missing from {records:#?}"));
        assert_eq!(b_record.identity.as_deref(), Some(b_identity.as_str()));
        assert!(b_record.key_changed.is_none(), "{b_record:#?}");
        assert!(records.iter().all(|record| record.key_changed.is_none()));
        assert_ne!(
            fs::read(&trust_path).unwrap(),
            before,
            "the grant is on disk"
        );
        assert_eq!(
            idle.0.lock().len(),
            1,
            "trusting and the served request say nothing further: {:#?}",
            idle.0.lock()
        );
        pair.stop_node_a().await;
    }

    /// The collision rung judges what the node SERVES, never what it sends.
    /// Under `mesh.collision_protection: true` node A hears B, trusted for all
    /// destinations, announce the instance a trust record binds to another identity:
    /// A serves B's requests by the origin verdict, refused by identity changed, yet
    /// A's own `/status` request to B still goes out, judged by the grant alone. Sending
    /// marks nothing further and earns the owner no second line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_colliding_identity_the_node_refuses_to_serve_is_still_one_it_sends_to() {
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-served-verdict-outbound",
            |config| config.collision_protection = true,
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");

        // B's announce is the inbound event: the record is marked and the owner hears
        // the one error line for it.
        pair.introduce_b_to_a().await;
        wait_until("the collision line to surface", || {
            !idle.0.lock().is_empty()
        })
        .await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains("is refused when it asks"), "{text}");
        }
        let marked = pair
            .node_a
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone())
        );
        let after_mark = fs::read(&trust_path).unwrap();

        // What A serves B is the origin verdict.
        let trust = pair.node_a.trust();
        assert_eq!(
            trust
                .authorize_origin(
                    &pair.responder.desc.identity.address_hash,
                    &pair.responder.origin().0
                )
                .verdict,
            crate::mesh::trust::Verdict {
                decision: crate::mesh::trust::Decision::Refuse,
                rule: Rule::IdentityChanged,
            }
        );
        // The grant alone, which gates what A sends and labels B's row, allows B.
        assert_eq!(
            trust.authorize(&b_identity, &b_instance).decision,
            crate::mesh::trust::Decision::Allow
        );

        let seen_before = pair.recorder_b.seen_count();
        let outcome = pair
            .node_a
            .request_status_with(&pair.responder.desc, short_options())
            .await;

        assert!(
            pair.recorder_b.seen_count() > seen_before,
            "A's /status request never reached B: {outcome:?}"
        );
        let seen = pair.recorder_b.last();
        assert_eq!(seen.path_hash, PathHash::of(STATUS_PATH));
        assert_eq!(
            seen.identity.map(|hash| hash.to_hex_string()),
            Some(pair.a_desc.identity.address_hash.to_hex_string()),
            "A asked as itself"
        );
        assert_eq!(
            fs::read(&trust_path).unwrap(),
            after_mark,
            "sending rewrites no trust record"
        );
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// A trusted instance asking `/status` without any collision is the hot path: the card
    /// is served, `trust.yaml` is not rewritten (not even with identical bytes) and the
    /// human hears nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_non_colliding_allow_writes_no_trust_file_and_says_nothing() {
        let pair = NodePair::start_with("request-probe-allow-no-write", |_| {}, trusting_b).await;
        let (_slot, idle) = installed_slot(&pair);
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::metadata(&trust_path).unwrap().modified().unwrap();
        let before_bytes = fs::read(&trust_path).unwrap();
        // A coarse clock still separates a rewrite from the start's own write.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");

        assert_eq!(
            fs::metadata(&trust_path).unwrap().modified().unwrap(),
            before,
            "a served request over a clean record rewrites nothing"
        );
        assert_eq!(fs::read(&trust_path).unwrap(), before_bytes);
        assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
        assert!(
            pair.node_a
                .trust()
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );
        pair.stop_node_a().await;
    }

    /// The whole served-collision flow for an identity trusted for all destinations with
    /// protection off: B's announce marks the bound record and warns once; B's `/status`
    /// is served and neither re-marks nor warns again (first wins); the human trusts B's
    /// new destination, which is the one action that clears the mark; B's next `/status` is
    /// served over a record B now holds, so nothing is marked or said.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusting_the_new_destination_after_a_served_collision_clears_and_stays_quiet() {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-served-then-trust",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let record = |hash: &str| {
            pair.node_a
                .trust()
                .records()
                .into_iter()
                .find(|record| record.hash == hash)
        };

        // The announce path marks and warns.
        pair.introduce_b_to_a().await;
        wait_until("the announce to mark the bound record", || {
            record(&bound).unwrap().key_changed.is_some()
        })
        .await;
        wait_until("the warning to surface", || !idle.0.lock().is_empty()).await;
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        assert!(idle.0.lock()[0].text.plain().starts_with("warning: "));
        let marked_at = fs::metadata(&trust_path).unwrap().modified().unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // The link path serves the already-marked collision without a second mark or line.
        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_debug_logged(": served: IdentityTrusted");
        assert_eq!(
            record(&bound).unwrap().key_changed.map(|m| m.seen_identity),
            Some(b_identity.clone())
        );
        assert_eq!(
            fs::metadata(&trust_path).unwrap().modified().unwrap(),
            marked_at,
            "a standing mark is not written again"
        );
        assert_eq!(idle.0.lock().len(), 1, "first wins: {:#?}", idle.0.lock());

        // Trusting the new destination is the one clearing action.
        let granted = pair
            .node_a
            .trust()
            .trust_destination(
                slot.as_ref(),
                &b_instance,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(granted.identity_hash, b_identity);
        assert_eq!(
            granted
                .superseded
                .iter()
                .map(|conflict| conflict.destination_hash.clone())
                .collect::<Vec<_>>(),
            vec![bound.clone()],
            "the grant names the record it supersedes even though B is trusted for all"
        );
        assert!(record(&bound).unwrap().key_changed.is_none(), "cleared");
        assert_eq!(
            record(&bound).unwrap().identity.as_deref(),
            Some(bound_to.to_hex_string().as_str()),
            "the old grant still belongs to the old key"
        );

        // B now holds the instance: served by its destination, nothing marked, nothing said.
        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_debug_logged(": served: DestinationTrusted");
        assert!(record(&bound).unwrap().key_changed.is_none());
        assert!(record(&b_instance).unwrap().key_changed.is_none());
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// Under protection B's announce marks the bound record and surfaces the one error,
    /// whose advice names the holder and the clearing trust; the refusal that follows
    /// files no knock (the knock cache stays empty) and neither re-marks nor re-surfaces.
    /// The same identity trusted for the new destination explicitly is then served in
    /// protected mode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_refusal_files_no_knock_and_a_destination_allow_lifts_it() {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-protected-knockless",
            |config| config.collision_protection = true,
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        pair.introduce_b_to_a().await;
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_debug_logged(": refused: IdentityChanged");
        assert!(
            pair.node_a
                .knock_gate()
                .cache()
                .list(SystemTime::now())
                .unwrap()
                .is_empty(),
            "no knock is filed for a collision"
        );
        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains(&b_identity), "names the peer: {text}");
            assert!(
                text.contains(&bound_to.to_hex_string()),
                "names the bound identity: {text}"
            );
            assert!(
                text.contains("holder") && text.contains("out of band"),
                "advises confirming with the identity's holder: {text}"
            );
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "{text}"
            );
            assert!(
                text.contains(&format!(".mesh access block user {b_identity}")),
                "{text}"
            );
        }
        let record = |hash: &str| {
            pair.node_a
                .trust()
                .records()
                .into_iter()
                .find(|record| record.hash == hash)
                .unwrap()
        };
        assert_eq!(
            record(&bound).key_changed.map(|m| m.seen_identity),
            Some(b_identity.clone())
        );

        // An explicit destination allow admits in protected mode and clears the mark.
        pair.node_a
            .trust()
            .trust_destination(
                slot.as_ref(),
                &b_instance,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        assert!(record(&bound).key_changed.is_none());
        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_debug_logged(": served: DestinationTrusted");
        assert!(record(&bound).key_changed.is_none());
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// A known identity (not trusted for all) presenting an instance bound to another
    /// identity while its own derived destination is on the deny list: deny wins the
    /// verdict, and the collision is still observed in the Envelope, so the bound record
    /// is marked and the human told.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denied_requester_over_a_colliding_record_still_marks_it() {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-denied-requester",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
                    .deny(&responder.desc.address_hash.to_hex_string())
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_debug_logged(": refused: DestinationDenied");
        let marked = pair
            .node_a
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert_eq!(
            marked.key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone()),
            "a collision observed in an Envelope marks the bound record whatever the verdict"
        );
        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        assert!(idle.0.lock()[0].text.plain().starts_with("error: "));
        pair.stop_node_a().await;
    }

    /// The rotated peer's *new* key holds no grant at all. Its announce is the observation
    /// that marks the bound record and earns the owner exactly one error naming both keys
    /// and advising the out-of-band check; the stranger itself then hears nothing when it
    /// asks (it is silenced before the collision rung) and files no knock; the mark
    /// survives that request. The one action that lifts it is the human's trust of the
    /// recomputed destination, after which the peer is served over a record it now holds
    /// and nothing more is said.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranger_announcing_a_bound_instance_marks_once_hears_nothing_and_trust_of_the_new_destination_lifts_it()
     {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-stranger-over-record",
            |_| {},
            |responder| {
                TrustList::default().destination(
                    &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                    &bound_to.to_hex_string(),
                )
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();
        let record = |hash: &str| {
            pair.node_a
                .trust()
                .records()
                .into_iter()
                .find(|record| record.hash == hash)
                .unwrap()
        };
        assert!(record(&bound).key_changed.is_none());

        pair.introduce_b_to_a().await;

        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            assert_eq!(notes[0].source, Source::Mesh);
            assert_eq!(
                notes[0].origin,
                NoticeOrigin::Peer(b_identity[..8].to_string())
            );
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains(&b_identity), "names the stranger: {text}");
            assert!(
                text.contains(&bound_to.to_hex_string()),
                "names the bound identity: {text}"
            );
            assert!(
                text.contains("holder") && text.contains("out of band"),
                "advises confirming with the identity's holder: {text}"
            );
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "names the clearing trust: {text}"
            );
        }
        assert_eq!(
            record(&bound).key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone()),
            "the announce alone marks the bound record"
        );

        // The stranger asks: silence, no knock, and the mark stands.
        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(STATUS_PATH), "a stranger hears nothing");
        assert!(
            pair.node_a
                .knock_gate()
                .cache()
                .list(SystemTime::now())
                .unwrap()
                .is_empty(),
            "an unknown identity never knocks"
        );
        assert_eq!(
            record(&bound).key_changed.map(|mark| mark.seen_identity),
            Some(b_identity.clone())
        );
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());

        // The human confirms the rotation by trusting the recomputed destination.
        let outcome = pair
            .node_a
            .trust()
            .trust_destination(
                slot.as_ref(),
                &b_instance,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(
            outcome
                .superseded
                .iter()
                .map(|old| old.destination_hash.clone())
                .collect::<Vec<_>>(),
            vec![bound.clone()],
            "the trust names the record it supersedes"
        );
        assert!(record(&bound).key_changed.is_none(), "the mark is cleared");
        let card = pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_eq!(card.display_name, None, "a card came back");
        assert_debug_logged(": served: DestinationTrusted");
        assert!(record(&bound).key_changed.is_none());
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// The identity-tier twin of the stranger case. Node A has heard B's instance under
    /// another identity trusted for all destinations and B's key holds no grant: there is
    /// no record to mark, so the presence cache is the only witness, and the owner gets
    /// one error that names both keys and matches what B then gets: silence. `trust.yaml`
    /// is left byte for byte and the request raises no second line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranger_presenting_an_instance_heard_under_an_all_destinations_identity_is_an_error_and_hears_nothing()
     {
        install_log_collector();
        let earlier = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-stranger-presence",
            |_| {},
            |_| TrustList::default().identity(&earlier.to_hex_string(), true),
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let name_hash = hex_lower(&pair.responder.origin().0);
        let earlier_destination = destination_address(&pair.responder.origin().0, &earlier);
        pair.node_a.peers().observe(
            PeerSighting {
                destination_hash: earlier_destination.to_hex_string(),
                identity_hash: earlier.to_hex_string(),
                name_hash,
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::read(&trust_path).unwrap();

        pair.introduce_b_to_a().await;

        wait_until("the error to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:#?}");
            assert_eq!(
                notes[0].origin,
                NoticeOrigin::Peer(b_identity[..8].to_string())
            );
            let text = notes[0].text.plain();
            assert!(text.starts_with("error: "), "{text}");
            assert!(text.contains(&earlier.to_hex_string()), "{text}");
            assert!(text.contains(&b_identity), "{text}");
            assert!(
                text.contains("holder") && text.contains("out of band"),
                "advises confirming with the identity's holder: {text}"
            );
        }
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert!(
            pair.node_a
                .trust()
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "nothing to mark, nothing marked"
        );

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(STATUS_PATH), "the line said refused; it is");
        assert_eq!(idle.0.lock().len(), 1, "{:#?}", idle.0.lock());
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        pair.stop_node_a().await;
    }

    /// A blocked identity's announce over a bound record is the one collision that is
    /// neither marked nor told; the human has already answered that key. Through the
    /// started node: B's announce is filed as a peer, the bound record stays clean,
    /// `trust.yaml` is left byte for byte, the sink hears nothing, and B's request is silence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_identity_announcing_a_bound_instance_marks_nothing_and_is_not_told() {
        install_log_collector();
        let bound_to = TransportIdentity::new_from_rand(OsRng)
            .as_identity()
            .address_hash;
        let pair = NodePair::start_with(
            "request-probe-blocked-over-record",
            |_| {},
            |responder| {
                TrustList::default()
                    .destination(
                        &destination_address(&responder.origin().0, &bound_to).to_hex_string(),
                        &bound_to.to_hex_string(),
                    )
                    .block(&responder.desc.identity.address_hash.to_hex_string())
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let bound = destination_address(&pair.responder.origin().0, &bound_to).to_hex_string();
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let before = fs::read(&trust_path).unwrap();

        pair.introduce_b_to_a().await;
        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            STATUS_PATH,
            pair.responder.envelope(Value::Nil),
            short_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            timed_out(STATUS_PATH),
            "a blocked identity hears nothing"
        );

        let record = pair
            .node_a
            .trust()
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .unwrap();
        assert!(
            record.key_changed.is_none(),
            "a blocked identity marks nothing"
        );
        assert_eq!(fs::read(&trust_path).unwrap(), before);
        assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// A knock is refused without waiting for the gate: X's knock holds the surface behind
    /// the gate on a barrier, and Y's knock, timed while X's is still stalled there, is
    /// refused within the request timeout all the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_knock_surface_never_delays_the_refusal() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester_x, desc) = pair(recorder.clone()).await;
        let mut requester_y = Requester::connect(responder.port, LEGACY_LINK_MTU).await;
        responder.announce(None).await;
        requester_y.learn(&responder.desc.address_hash).await;
        let surface = Arc::new(BlockingSurface {
            barrier: Barrier::new(2),
            entered: AtomicUsize::new(0),
            released: AtomicBool::new(false),
        });
        let rig = knock_rig(
            &responder,
            &TrustList::default()
                .identity(&identity_hex(&requester_x), false)
                .identity(&identity_hex(&requester_y), false),
            "request-knock-stalled-surface",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );
        let link = identified_link(&requester_x, &responder, &desc).await;

        let err = request_on(
            &requester_x,
            &link,
            KNOCK_PATH,
            KnockIntro::new("knock knock").unwrap().to_request_body(),
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the gate to reach the stalled surface", || {
            surface.entered.load(Ordering::SeqCst) == 1
        })
        .await;

        let started = Instant::now();
        let err = link::request(
            &requester_y.transport,
            &requester_y.identity,
            &desc,
            KNOCK_PATH,
            requester_y.envelope(KnockIntro::new("anyone home").unwrap().to_request_body()),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert!(started.elapsed() < SHORT_REQUEST_TIMEOUT);
        assert!(!surface.released.load(Ordering::SeqCst));
        assert_eq!(surface.entered.load(Ordering::SeqCst), 1);
        assert_eq!(
            rig.gate.cache().list(SystemTime::now()).unwrap().len(),
            1,
            "X's knock was filed before the surface was asked to show it; Y's waits behind it"
        );
        assert_eq!(
            rig.gate.tracked_identities().len(),
            1,
            "the gate's state is readable while the surface is stalled"
        );
        surface.barrier.wait();
        wait_until("the surface to be released", || {
            surface.released.load(Ordering::SeqCst)
        })
        .await;
        wait_until("the gate to reach the surface with Y's knock", || {
            surface.entered.load(Ordering::SeqCst) == 2
        })
        .await;
        assert_eq!(rig.gate.cache().list(SystemTime::now()).unwrap().len(), 2);
        assert_eq!(rig.gate.tracked_identities().len(), 2);
        surface.barrier.wait();
        rig.cancel.cancel();
        requester_x.stop().await;
        requester_y.stop().await;
        responder.stop().await;
    }

    /// Every line the serving path logs names a peer by a truncated hash only. After one
    /// peer has been knocked for through the sink the runtime installs, refused as
    /// unverifiable, told a path has no provider and served, neither its full identity
    /// hash nor its full instance hash appears anywhere in the debug or warn log.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serving_path_logs_never_carry_a_full_identity_or_instance_hash() {
        install_log_collector();
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let identity = identity_hex(&requester);
        let instance = requester_destination_hex(&requester);
        let gate_with_logging_sink = |list: &TrustList, tag: &str| {
            let (trust, tmp) = list.open(tag);
            let dispatcher = Dispatcher::new(trust, Arc::new(LoggingKnockSink));
            assert!(
                dispatcher
                    .register(TEST_PATH, recorder.clone())
                    .unwrap()
                    .is_none()
            );
            responder.adapter.set_handler(Arc::new(dispatcher));
            tmp
        };

        let _knock_tmp = gate_with_logging_sink(
            &TrustList::default().identity(&identity, false),
            "request-log-hashes-knock",
        );
        let err = requester
            .request(&desc, TEST_PATH, Value::from("knock"))
            .await
            .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        let err = requester
            .request(&desc, KNOCK_PATH, Value::from("an introduction"))
            .await
            .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));

        let _served_tmp = gate_with_logging_sink(
            &TrustList::default().identity(&identity, true),
            "request-log-hashes-served",
        );
        let link = identified_link(&requester, &responder, &desc).await;
        let err = request_on_link(
            &requester.transport,
            &link,
            TEST_PATH,
            Value::Nil,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        let outcome = request_on(
            &requester,
            &link,
            STATUS_PATH,
            Value::Nil,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            DispatchError::from_value(&outcome),
            Some(DispatchError::NoProvider {
                path: STATUS_PATH.to_string()
            })
        );
        let outcome = request_on(
            &requester,
            &link,
            TEST_PATH,
            Value::from("served"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("served"));
        assert_eq!(recorder.seen_count(), 1);

        let logs: Vec<String> = debug_snapshot()
            .into_iter()
            .chain(warn_snapshot())
            .collect();
        let truncated = format!("from {} on link", &identity[..8]);
        assert!(
            logs.iter().any(|m| m.contains(&truncated)),
            "the scan must see the serving path's own lines"
        );
        assert!(
            logs.iter().any(|m| m.contains("Mesh knock from")),
            "the scan must see the runtime's knock sink"
        );
        let offenders: Vec<&String> = logs
            .iter()
            .filter(|m| m.contains(&identity) || m.contains(&instance))
            .collect();
        assert!(
            offenders.is_empty(),
            "log lines carry a full peer hash: {offenders:#?}"
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// Handler slots come back when a handler finishes normally, not only when it times
    /// out: a full house of concurrent requests all answer, every permit returns, and the
    /// next request over the same link is served rather than dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_slots_return_after_every_normal_completion() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let link = open_link(&requester.transport, &desc, "/echo", link_deadline())
            .await
            .unwrap();

        let in_flight: Vec<_> = (0..MAX_CONCURRENT_INBOUND_REQUESTS)
            .map(|n| {
                let transport = requester.transport.clone();
                let link = link.clone();
                tokio::spawn(async move {
                    request_on_link(
                        &transport,
                        &link,
                        "/echo",
                        Value::from(format!("req-{n}")),
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                })
            })
            .collect();
        for (n, task) in in_flight.into_iter().enumerate() {
            let outcome = task.await.unwrap().unwrap();
            assert_eq!(outcome, Value::from(format!("req-{n}")));
        }
        assert_eq!(recorder.seen_count(), MAX_CONCURRENT_INBOUND_REQUESTS);
        wait_until("every handler slot to return", || {
            responder.adapter.available_permits() == MAX_CONCURRENT_INBOUND_REQUESTS
        })
        .await;

        let outcome = request_on(
            &requester,
            &link,
            "/echo",
            Value::from("one more"),
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Value::from("one more"));
        assert_eq!(recorder.seen_count(), MAX_CONCURRENT_INBOUND_REQUESTS + 1);
        requester.stop().await;
        responder.stop().await;
    }

    /// A settled reply too big for a packet is handed back under the handler's slot and
    /// sent by the library as a resource once the slot is free: the response outcome,
    /// which confirms the settlement, is awaited off it. The settlement counts the free
    /// slots the moment it is confirmed, so the order of the two is what is asserted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_settled_resource_reply_frees_its_slot_before_the_transfer_confirms_it() {
        struct SlotsWhenSent {
            adapter: Arc<LibraryHandler>,
            free: Arc<Mutex<Option<usize>>>,
        }
        impl Settlement for SlotsWhenSent {
            fn sent(self: Box<Self>) {
                *self.free.lock() = Some(self.adapter.available_permits());
            }
        }
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, desc) = pair(recorder.clone()).await;
        let free = Arc::new(Mutex::new(None));
        recorder.queue(Script::Reply(Reply::Settled {
            value: card(),
            settlement: Box::new(SlotsWhenSent {
                adapter: responder.adapter.clone(),
                free: free.clone(),
            }),
        }));

        let outcome = requester.request(&desc, "/echo", Value::Nil).await.unwrap();

        assert_eq!(outcome, card());
        wait_until("the completed transfer to confirm the settlement", || {
            free.lock().is_some()
        })
        .await;
        assert_eq!(
            *free.lock(),
            Some(MAX_CONCURRENT_INBOUND_REQUESTS),
            "the slot was free before the transfer confirmed the settlement"
        );
        assert_eq!(
            responder.adapter.available_permits(),
            MAX_CONCURRENT_INBOUND_REQUESTS
        );
        requester.stop().await;
        responder.stop().await;
    }

    /// A link opened on a deadline whose caller already sent a path request does not ask
    /// again: a destination without a path fails as `LinkNotOpened` naming no known path at
    /// once, long before the link deadline a second path request would have waited on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_whose_path_was_already_asked_for_fails_at_once_without_asking_again() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, _) = pair(recorder.clone()).await;
        let (_, ghost) = ghost_destination();
        let ghost_hex = ghost.address_hash.to_hex_string();

        let asked = Instant::now();
        let opened = open_link(
            &requester.transport,
            &ghost,
            TEST_PATH,
            Deadline::after(Duration::from_secs(3)).with_path_requested(true),
        )
        .await;
        let waited = asked.elapsed();

        let Err(RequestError::LinkNotOpened(reason)) = opened else {
            panic!("expected LinkNotOpened for a destination without a path");
        };
        assert_eq!(reason, format!("session {ghost_hex} is not reachable"));
        assert!(
            waited < Duration::from_millis(500),
            "a link whose path was already asked for does not wait: {waited:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
        responder.stop().await;
    }

    /// A link deadline already spent sends no path request nothing would wait on: a
    /// destination without a path fails at once with the same no-known-path text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_on_a_spent_deadline_fails_at_once_naming_no_known_path() {
        let recorder = Arc::new(Recorder::default());
        let (responder, requester, _) = pair(recorder.clone()).await;
        let (_, ghost) = ghost_destination();
        let ghost_hex = ghost.address_hash.to_hex_string();

        let asked = Instant::now();
        let opened = open_link(
            &requester.transport,
            &ghost,
            TEST_PATH,
            Deadline::after(Duration::ZERO),
        )
        .await;
        let waited = asked.elapsed();

        let Err(RequestError::LinkNotOpened(reason)) = opened else {
            panic!("expected LinkNotOpened for a destination without a path");
        };
        assert_eq!(reason, format!("session {ghost_hex} is not reachable"));
        assert!(
            waited < Duration::from_millis(500),
            "a spent deadline does not wait: {waited:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
        responder.stop().await;
    }
}
