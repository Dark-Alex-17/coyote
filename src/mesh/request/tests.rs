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

/// A code reads by its integer value whatever width the decoder gave it; text that spells
/// a code is still a body.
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

/// Every refusal code has a next step, worded for the person reading it: plain ASCII,
/// never the bare byte.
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
        if name == "error.rs" || in_message_module || source_scan::is_test_file(&path) {
            continue;
        }
        let production = &if name == "message.rs" {
            let mesh = path.parent().unwrap();
            source_scan::module_text(mesh, "message")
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
pub(crate) mod network {
    /// How a refusal names a peer nobody named: its short user and session hashes.
    fn unnamed_who(identity: &str, destination: &str) -> String {
        format!(
            "{} / {}",
            identity[..8].to_ascii_lowercase(),
            destination[..8].to_ascii_lowercase()
        )
    }

    use super::super::dispatch::{
        ACCESS_PATH, AdmittedRequest, DispatchError, Dispatcher, FETCH_PATH, Handler, KNOCK_PATH,
        KNOWN_PATHS, KnockEvent, KnockSink, LIST_PATH, LoggingKnockSink, MAX_FETCH_RESPONSE_BYTES,
        MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH, ReservedPath, STATUS_PATH,
    };
    use super::super::error::{RefusalCode, RequestError};
    use super::super::frame::{Envelope, NAME_HASH_LEN, OriginName, PathHash, RequestId};
    use super::super::handler::{
        Admission, HANDLER_TIMEOUT, InboundRequest, LibraryHandler,
        MAX_CONCURRENT_INBOUND_REQUESTS, Reply, RequestHandler, Settlement,
    };
    use super::super::link;
    use super::super::link::{
        DEFAULT_LINK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, Deadline, RequestOptions, SizeBranch,
        identify, open_link, request_on_link,
    };
    use super::request_frame;
    use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
    use crate::config::{ForkRekey, MeshConfig, Session};
    use crate::hooks::HookEvent;
    use crate::mesh::access::{
        AccessError, AccessMessage, AccessOptions, AccessOutcome, AccessRequestOutcome, GrantKind,
        ValidAccess, decode_access_message, validate_access,
    };
    use crate::mesh::announce::{AnnounceAppData, PATH_REQUEST_TIMEOUT};
    use crate::mesh::brief::Digest;
    use crate::mesh::card::{
        BRANCH_MAX_CHARS, CardSource, DISPLAY_NAME_MAX_CHARS, OBJECTIVE_MAX_CHARS,
        REPO_NAME_MAX_CHARS, STATE_IDLE, StatusCard, StatusError, StatusHandler,
        TODO_GOAL_MAX_CHARS, build_card,
    };
    use crate::mesh::decline::{DeclineKind, PeerDecline};
    use crate::mesh::envoy::{EnvoyJob, EnvoySink};
    use crate::mesh::envoy_sessions::{EnvoyRole, EnvoyTurn, RememberedOf};
    use crate::mesh::events::{MeshHookSink, MeshHooks, RecordingHookSink};
    use crate::mesh::file_share::{
        FILE_FETCH_REQUEST_TIMEOUT, Fetched, FileShareError, ListedFile,
    };
    use crate::mesh::identity::load_or_mint_identity;
    use crate::mesh::idle::{IdleNotify, IdleSink, Origin};
    use crate::mesh::knock::{
        ChannelKnockSink, KNOCK_QUEUE_CAPACITY, KnockError, KnockFallback, KnockGate, KnockIntro,
        KnockMessage, KnockOutcome, KnockSurface, KnockVia, decode_knock_message, drain_knocks,
    };
    use crate::mesh::knocks::KnockCache;
    use crate::mesh::limits::{PeerRefusal, RefusalReason};
    use crate::mesh::message::{
        Departure, Disposition, LxmfPeer, OutboundPeer, PEER_LINK_TIMEOUT, PEER_WIRE_VERSION, Part,
        PartLimits, PeerKind, PeerLxmf, PeerSendOptions, PeerVia, RawPart, RecipientOutcome, Route,
        SendError, SendOutcome, decode_peer_lxmf, from_request_body, is_received_reply,
        received_reply, to_request_body,
    };
    use crate::mesh::node::{
        DRAINED_ON_ABANDON, FullEnvoy, KnockOptions, MeshRuntime, MeshSlot, RecordingEnvoy,
        SHUTDOWN_GRACE, fail_next_announce_of,
    };
    use crate::mesh::notify::Source;
    use crate::mesh::peers::{FarewellTime, LeftMark, PEER_TTL, PeerSighting, PeerTable};
    use crate::mesh::pending::{
        CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, WaitOutcome,
    };
    use crate::mesh::propagation::test_support::{FakeNode, stored_message};
    use crate::mesh::propagation::{PropagationNode, PropagationOptions, pn_announce_app_data};
    use crate::mesh::propagation_fetch::InboundMessage;
    use crate::mesh::protocol::{MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION};
    use crate::mesh::session_destination_name;
    use crate::mesh::shares::WriteScope;
    use crate::mesh::snapshot::{MeshSnapshot, RepoInfo, TurnState};
    use crate::mesh::test_support::{
        Connector, INTEROP_TIMEOUT, LEGACY_LINK_MTU, Listener, POLL, TempDir, TestNode,
        TestNodeAttempt, TransportRelay, TrustList, contains_bytes, loopback_relay, map,
        mesh_paths, rnsd_config, snapshot_fixture, started_runtime, t_epoch, wait_until,
    };
    use crate::mesh::trust::{
        IdentityStanding, InstancePresence, KeyChange, Mark, Rule, ServedBy, TRUST_FILE_VERSION,
        TrustChange, TrustOptions, TrustRecord, TrustStore,
    };
    use crate::mesh::{Rfc3339, destination_address, hex_lower, mesh_config_dir, short};
    use crate::supervisor::mailbox::EnvelopePayload;
    use crate::testing::{debug_snapshot, install_log_collector, warn_snapshot};

    use async_trait::async_trait;
    use parking_lot::Mutex;
    use rmpv::Value;
    use rns_transport::PacketContext;
    use rns_transport::destination::link::{Link, LinkEvent, LinkEventData, LinkId};
    use rns_transport::destination::request::{
        RequestOptions as LibraryRequestOptions, ResponseFrame,
    };
    use rns_transport::destination::{DestinationDesc, DestinationName, SingleInputDestination};
    use rns_transport::hash::{AddressHash, Hash};
    use rns_transport::identity::Identity;
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    use rns_transport::identity_bridge::{
        to_core_identity, to_core_private_identity, to_transport_private_identity,
    };
    use rns_transport::iface::tcp_client::TcpClient;
    use rns_transport::iface::tcp_server::TcpServer;
    use rns_transport::rand_core::{OsRng, RngCore};
    use rns_transport::resource::{LINK_PACKET_MDU, ResourceEvent, ResourceEventKind};
    use rns_transport::transport::{AnnounceEvent, Transport};
    use sha2::{Digest as _, Sha256};
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Weak};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tokio::sync::broadcast;
    use tokio::task::JoinHandle;
    use tokio::time::{sleep, timeout};
    use tokio_util::sync::CancellationToken;

    /// How long a dropped `Script::Hang` handler takes to go away; see `Abandoned`.
    const ABANDON_DELAY: Duration = Duration::from_millis(250);
    /// How long a request these tests never answer waits before it gives up.
    pub(crate) const SHORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
    /// How long a request these tests answer with a `MAX_REQUEST_PAYLOAD_BYTES` resource waits.
    /// The budget covers the whole Resource transfer the library assembles before the
    /// receipt resolves. The 525-part random body takes under a second over loopback on an
    /// idle machine and closer to two at a third of one core, and the receiver's window
    /// shrinks on every part it judges late, so the budget is several times the slowest
    /// transfer measured.
    const TRANSFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
    /// How long a request answered with a `MAX_FETCH_RESPONSE_BYTES` resource waits: the
    /// body compresses to a few parts, but the receiver still decompresses and assembles
    /// 4 MiB, and a loaded CI worker is given several times what idle loopback needs.
    const FETCH_TRANSFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
    /// Bytes of array header, request id and bin32 header around a response frame's body.
    const RESPONSE_FRAME_OVERHEAD: usize = 24;
    /// Bytes of array header, time, path hash and bin32 header around a request frame's body.
    pub(crate) const REQUEST_FRAME_OVERHEAD: usize = 33;

    pub(crate) fn link_deadline() -> Deadline {
        Deadline::after(DEFAULT_LINK_TIMEOUT)
    }

    fn fresh_destination_name() -> DestinationName {
        let instance_id = Session::default().ensure_mesh_instance_id().to_string();
        session_destination_name(&instance_id)
    }

    /// What the handler observed about one request, kept in plain data for assertions.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Seen {
        pub(crate) link_id: LinkId,
        pub(crate) request_id: RequestId,
        pub(crate) identity: Option<AddressHash>,
        /// The requester's instance as the dispatcher derived it; `None` when the recorder
        /// stands in for the dispatcher and nothing derived one.
        pub(crate) destination: Option<AddressHash>,
        pub(crate) path_hash: PathHash,
    }

    pub(crate) enum Script {
        Reply(Reply),
        /// Acknowledges whatever `/message` body arrives by its own id, as a node would.
        Acknowledge,
        Hang,
    }

    /// Counts hung handlers the server dropped, which is how it cancels them. The drop blocks
    /// for `ABANDON_DELAY` first so a stop that returns without waiting for the drop is
    /// caught: without the delay the drop is quicker than the rest of the teardown.
    struct Abandoned<'a>(&'a AtomicUsize);

    impl Drop for Abandoned<'_> {
        fn drop(&mut self) {
            std::thread::sleep(ABANDON_DELAY);
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Echoes the request body unless a scripted reply is queued; records every request and
    /// every hung handler that was dropped.
    #[derive(Default)]
    pub(crate) struct Recorder {
        seen: Mutex<Vec<Seen>>,
        bodies: Mutex<Vec<Value>>,
        script: Mutex<VecDeque<Script>>,
        abandoned: AtomicUsize,
    }

    impl Recorder {
        pub(crate) fn queue(&self, script: Script) {
            self.script.lock().push_back(script);
        }

        pub(crate) fn seen_count(&self) -> usize {
            self.seen.lock().len()
        }

        pub(crate) fn abandoned_count(&self) -> usize {
            self.abandoned.load(Ordering::SeqCst)
        }

        pub(crate) fn last(&self) -> Seen {
            self.seen
                .lock()
                .last()
                .cloned()
                .expect("a request was seen")
        }

        /// The body of the last request, out of its envelope.
        pub(crate) fn last_body(&self) -> Value {
            self.bodies
                .lock()
                .last()
                .cloned()
                .expect("a request was seen")
        }

        /// The requests seen on `path`, with their bodies out of the envelope, oldest
        /// first.
        pub(crate) fn seen_on(&self, path: &str) -> Vec<(Seen, Value)> {
            let path = PathHash::of(path);
            let seen = self.seen.lock().clone();
            let bodies = self.bodies.lock().clone();
            seen.into_iter()
                .zip(bodies)
                .filter(|(seen, _)| seen.path_hash == path)
                .collect()
        }

        /// Every request seen off `path` is the status-card fetch that a message from a
        /// session the other node trusts prompts, at most once.
        pub(crate) fn assert_only_a_card_fetch_besides(&self, path: &str) {
            let path = PathHash::of(path);
            let others: Vec<PathHash> = self
                .seen
                .lock()
                .iter()
                .map(|seen| seen.path_hash)
                .filter(|hash| *hash != path)
                .collect();
            assert!(
                others.iter().all(|hash| *hash == PathHash::of(STATUS_PATH)) && others.len() <= 1,
                "requests besides the expected ones: {others:?}"
            );
        }

        async fn record(&self, seen: Seen, body: Value) -> Reply {
            self.seen.lock().push(seen);
            self.bodies.lock().push(body.clone());
            let next = self.script.lock().pop_front();
            match next {
                Some(Script::Reply(reply)) => reply,
                Some(Script::Acknowledge) => match from_request_body(&body) {
                    Ok(peer) => Reply::Value(received_reply(&peer.id)),
                    Err(_) => Reply::Code(RefusalCode::InvalidData),
                },
                Some(Script::Hang) => {
                    let _abandoned = Abandoned(&self.abandoned);
                    std::future::pending().await
                }
                None => Reply::Value(body),
            }
        }
    }

    /// In place of the dispatcher, the recorder sees raw bodies: it echoes the body out of
    /// an envelope when the requester sent one and the bytes as they came otherwise.
    #[async_trait]
    impl RequestHandler for Recorder {
        fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
            Admission::Admit
        }

        async fn handle(&self, request: InboundRequest) -> Reply {
            let seen = Seen {
                link_id: request.link_id,
                request_id: request.request_id,
                identity: request.identity.map(|identity| identity.address_hash),
                destination: None,
                path_hash: request.path_hash,
            };
            let body = match Envelope::from_value(request.data.clone()) {
                Ok(envelope) => envelope.body,
                Err(_) => request.data,
            };
            self.record(seen, body).await
        }
    }

    /// The same recorder behind the dispatcher's seam, on whichever test path it is given.
    #[async_trait]
    impl Handler for Recorder {
        async fn handle(&self, request: AdmittedRequest) -> Reply {
            let seen = Seen {
                link_id: request.link_id,
                request_id: request.request_id,
                identity: Some(request.identity.address_hash),
                destination: Some(request.destination_hash),
                path_hash: request.path_hash,
            };
            self.record(seen, request.body).await
        }
    }

    /// Never answers and never finishes, without the drop delay `Recorder` adds, for tests
    /// that park many handlers at once.
    #[derive(Default)]
    pub(crate) struct Stall {
        pub(crate) entered: AtomicUsize,
    }

    #[async_trait]
    impl RequestHandler for Stall {
        fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
            Admission::Admit
        }

        async fn handle(&self, _request: InboundRequest) -> Reply {
            self.entered.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }
    }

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

    #[derive(Default)]
    pub(crate) struct SpySink {
        knocks: Mutex<Vec<KnockEvent>>,
    }

    impl SpySink {
        pub(crate) fn count(&self) -> usize {
            self.knocks.lock().len()
        }

        fn only(&self) -> (String, String, PathHash, Option<Value>) {
            let knocks = self.knocks.lock();
            assert_eq!(knocks.len(), 1, "exactly one knock");
            let knock = &knocks[0];
            (
                knock.identity_hash.clone(),
                knock.destination_hash.clone(),
                knock.path_hash,
                knock.data.clone(),
            )
        }

        fn only_name_hash(&self) -> String {
            let knocks = self.knocks.lock();
            assert_eq!(knocks.len(), 1, "exactly one knock");
            knocks[0].name_hash.clone()
        }
    }

    impl KnockSink for SpySink {
        fn knock(&self, knock: KnockEvent) {
            self.knocks.lock().push(knock);
        }
    }

    pub(crate) const TEST_PATH: &str = "/test";

    /// Every path a `Responder` answers on: the node's own and the ones these tests ask
    /// for by name. A path outside this list is never delivered to the handler, which is
    /// what the unregistered-path tests rely on.
    pub(crate) const TEST_PATHS: [&str; 13] = [
        KNOCK_PATH,
        STATUS_PATH,
        MESSAGE_PATH,
        LIST_PATH,
        FETCH_PATH,
        ACCESS_PATH,
        TEST_PATH,
        "/echo",
        "/big",
        "/slow",
        "/sync",
        "/who",
        "/card",
    ];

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

    /// A `Listener` serving a fresh Coyote destination.
    pub(crate) struct Responder {
        pub(crate) transport: Arc<Transport>,
        pub(crate) adapter: Arc<LibraryHandler>,
        dest: Arc<tokio::sync::Mutex<SingleInputDestination>>,
        pub(crate) desc: DestinationDesc,
        identity: TransportIdentity,
        iface: AddressHash,
        pub(crate) port: u16,
    }

    impl Responder {
        pub(crate) async fn listen(handler: Arc<dyn RequestHandler>, client_mtu: usize) -> Self {
            Self::listen_with_timeout(handler, client_mtu, HANDLER_TIMEOUT).await
        }

        /// `listen` with the handler bound by `handler_timeout` instead of `HANDLER_TIMEOUT`.
        pub(crate) async fn listen_with_timeout(
            handler: Arc<dyn RequestHandler>,
            client_mtu: usize,
            handler_timeout: Duration,
        ) -> Self {
            let identity = TransportIdentity::new_from_rand(OsRng);
            let Listener {
                transport,
                adapter,
                dest,
                desc,
                iface,
                port,
            } = Listener::listen_with_timeout(
                handler,
                client_mtu,
                identity.clone(),
                fresh_destination_name(),
                &TEST_PATHS,
                handler_timeout,
            )
            .await;
            Self {
                transport,
                adapter,
                dest,
                desc,
                identity,
                iface,
                port,
            }
        }

        pub(crate) async fn announce(&self, app_data: Option<&[u8]>) {
            let packet = self.dest.lock().await.announce(OsRng, app_data).unwrap();
            self.transport.send_packet(packet).await;
        }

        /// Turns announce ingress control off on every interface of this transport, which
        /// on an interface this young would otherwise hold a second announce for minutes.
        pub(crate) async fn hear_every_announce(&self) {
            let manager = self.transport.iface_manager();
            let mut manager = manager.lock().await;
            for iface in manager.interface_hashes() {
                let mut config = manager.shared_config(&iface).cloned().unwrap_or_default();
                config.ingress_control = Some(false);
                manager.set_shared_config(iface, config);
            }
        }

        fn origin(&self) -> OriginName {
            OriginName::of(&self.desc.name)
        }

        /// `body` as this node sends it when it is the one requesting.
        pub(crate) fn envelope(&self, body: Value) -> Envelope {
            Envelope::new(self.origin(), body)
        }

        pub(crate) async fn stop(self) {
            self.stop_listening().await;
        }

        /// Stops this responder's listener without consuming it, so nothing answers for
        /// its destination any more.
        pub(crate) async fn stop_listening(&self) {
            self.transport
                .iface_manager()
                .lock()
                .await
                .stop_interface(self.iface);
        }
    }

    /// A `Connector` with no destination of its own; `origin` is the instance it claims
    /// in every request.
    pub(crate) struct Requester {
        pub(crate) transport: Arc<Transport>,
        pub(crate) identity: TransportIdentity,
        pub(crate) origin: OriginName,
        announces: broadcast::Receiver<AnnounceEvent>,
        pub(crate) iface: AddressHash,
        iface_task: JoinHandle<()>,
    }

    impl Requester {
        pub(crate) async fn connect(port: u16, mtu: usize) -> Self {
            let Connector {
                transport,
                identity,
                announces,
                iface,
                iface_task,
            } = Connector::connect(port, mtu).await;
            Self {
                transport,
                identity,
                origin: OriginName::of(&fresh_destination_name()),
                announces,
                iface,
                iface_task,
            }
        }

        /// Consumes announces until the one for `hash` arrives and returns its description,
        /// which is what a requester links to.
        pub(crate) async fn learn(&mut self, hash: &AddressHash) -> DestinationDesc {
            let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
            loop {
                let event = tokio::time::timeout_at(deadline, self.announces.recv())
                    .await
                    .expect("the requester must hear the responder's announce")
                    .unwrap();
                let desc = event.destination.lock().await.desc;
                if desc.address_hash == *hash {
                    return desc;
                }
            }
        }

        pub(crate) fn envelope(&self, body: Value) -> Envelope {
            Envelope::new(self.origin, body)
        }

        /// Turns announce ingress control off on this requester's interface, which on an
        /// interface this young would otherwise hold a second announce for minutes.
        pub(crate) async fn hear_every_announce(&self) {
            let manager = self.transport.iface_manager();
            let mut manager = manager.lock().await;
            let mut config = manager
                .shared_config(&self.iface)
                .cloned()
                .unwrap_or_default();
            config.ingress_control = Some(false);
            manager.set_shared_config(self.iface, config);
        }

        pub(crate) async fn request(
            &self,
            desc: &DestinationDesc,
            path: &str,
            data: Value,
        ) -> Result<Value, RequestError> {
            link::request(
                &self.transport,
                &self.identity,
                desc,
                path,
                self.envelope(data),
                RequestOptions::default(),
            )
            .await
        }

        pub(crate) async fn stop(self) {
            // Bounded so a transport that stalls on the stop cannot hang the test.
            let _ = timeout(SHUTDOWN_GRACE, self.transport.stop_interface(self.iface)).await;
            self.iface_task.abort();
        }
    }

    /// A bare responder and requester joined over a legacy-MTU loopback link.
    pub(crate) async fn pair(
        handler: Arc<dyn RequestHandler>,
    ) -> (Responder, Requester, DestinationDesc) {
        let responder = Responder::listen(handler, LEGACY_LINK_MTU).await;
        let mut requester = Requester::connect(responder.port, LEGACY_LINK_MTU).await;
        responder.announce(None).await;
        let desc = requester.learn(&responder.desc.address_hash).await;
        (responder, requester, desc)
    }

    pub(crate) fn identity_hex(requester: &Requester) -> String {
        requester
            .identity
            .as_identity()
            .address_hash
            .to_hex_string()
    }

    /// The requester's own instance, as the dispatcher derives it from the origin the
    /// requester names and the identity it proves. This is what a trust list keys on.
    fn requester_destination(requester: &Requester) -> AddressHash {
        destination_address(
            &requester.origin.0,
            &requester.identity.as_identity().address_hash,
        )
    }

    pub(crate) fn requester_destination_hex(requester: &Requester) -> String {
        requester_destination(requester).to_hex_string()
    }

    pub(crate) fn short_options() -> RequestOptions {
        RequestOptions {
            request_timeout: SHORT_REQUEST_TIMEOUT,
            ..RequestOptions::default()
        }
    }

    pub(crate) fn timed_out(path: &str) -> RequestError {
        timed_out_after(path, SHORT_REQUEST_TIMEOUT)
    }

    pub(crate) fn timed_out_after(path: &str, after: Duration) -> RequestError {
        RequestError::Timeout {
            path: path.to_string(),
            after,
        }
    }

    /// A link the requester has proven its identity on, as the responder sees it.
    pub(crate) async fn identified_link(
        requester: &Requester,
        responder: &Responder,
        desc: &DestinationDesc,
    ) -> Arc<tokio::sync::Mutex<Link>> {
        let transport = &requester.transport;
        let link = open_link(transport, desc, TEST_PATH, link_deadline())
            .await
            .unwrap();
        identify(
            transport,
            &link,
            &requester.identity,
            TEST_PATH,
            link_deadline(),
        )
        .await
        .unwrap();
        let link_id = *link.lock().await.id();
        wait_for_identity(responder, link_id).await;
        link
    }

    /// Waits until the responder's transport has recorded the peer's identity on
    /// `link_id`, which is where the library reads it from for every request.
    pub(crate) async fn wait_for_identity(responder: &Responder, link_id: LinkId) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        loop {
            if let Some(link) = responder.transport.find_in_link(&link_id).await
                && link.lock().await.identified_peer_identity().is_some()
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the responder to record the identity"
            );
            sleep(POLL).await;
        }
    }

    /// One request over `link` from the requester's own instance, as `Requester::request`
    /// sends it but without opening or identifying a link first.
    pub(crate) async fn request_on(
        requester: &Requester,
        link: &Arc<tokio::sync::Mutex<Link>>,
        path: &str,
        data: Value,
        request_timeout: Duration,
    ) -> Result<Value, RequestError> {
        request_on_link(
            &requester.transport,
            link,
            path,
            requester.envelope(data).into_value(),
            request_timeout,
        )
        .await
    }

    /// The response payloads `events` carries once at least `n` have arrived. The receipt
    /// resolves on the library's dispatch worker; the `LinkEvent::Data` for the same packet
    /// is published a tick later on a broadcast channel, so a snapshot taken right after the
    /// receipt can run ahead of it under load.
    pub(crate) async fn awaited_response_payloads(
        events: &mut broadcast::Receiver<LinkEventData>,
        n: usize,
    ) -> Vec<Vec<u8>> {
        let mut payloads = response_payloads(events);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while payloads.len() < n && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
            payloads.extend(response_payloads(events));
        }
        payloads
    }

    /// The response payloads `events` has carried so far, as the requester's transport
    /// received them.
    pub(crate) fn response_payloads(
        events: &mut broadcast::Receiver<LinkEventData>,
    ) -> Vec<Vec<u8>> {
        let mut payloads = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let LinkEvent::Data(payload) = event.event
                && payload.context() == PacketContext::Response
            {
                payloads.push(payload.as_slice().to_vec());
            }
        }
        payloads
    }

    /// Which way the library sent the one request made since `events` was subscribed, as
    /// the library itself reports it: a request that travels as a Resource ends in one
    /// of the sender-side resource events on the requester's transport, a request that
    /// fits a packet raises none. Inbound resource events (a response arriving as a
    /// Resource) are not sender-side and do not count. No wait is needed before reading:
    /// the library publishes the sender-side event while it processes the proof, which
    /// the single inbound worker dequeues before the response packet, so by the time the
    /// request has returned the event is already in the channel.
    pub(crate) fn request_went_as(events: &mut broadcast::Receiver<ResourceEvent>) -> SizeBranch {
        let mut outbound = false;
        loop {
            match events.try_recv() {
                Ok(event) => match event.kind {
                    ResourceEventKind::OutboundComplete
                    | ResourceEventKind::OutboundFailed
                    | ResourceEventKind::OutboundRejected { .. }
                    | ResourceEventKind::OutboundCancelled => outbound = true,
                    _ => {}
                },
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        if outbound {
            SizeBranch::Resource
        } else {
            SizeBranch::Packet
        }
    }

    pub(crate) fn assert_debug_logged(needle: &str) {
        let debugs = debug_snapshot();
        assert!(
            debugs.iter().any(|message| message.contains(needle)),
            "no debug message contains {needle:?}"
        );
    }

    pub(crate) fn assert_debug_logged_exactly(line: &str) {
        let debugs = debug_snapshot();
        assert!(
            debugs.iter().any(|message| message == line),
            "no debug message is {line:?}"
        );
    }

    /// Whether the requester logged sending `request_id` for `path` on `branch`: its own
    /// record of the packet-or-resource choice, which the responder's handler never sees.
    pub(crate) fn request_sent_as(request_id: RequestId, path: &str, branch: SizeBranch) -> bool {
        let branch = match branch {
            SizeBranch::Packet => "packet",
            SizeBranch::Resource => "resource",
        };
        let line = format!("Sending mesh request {request_id} for {path} as a {branch} (");
        debug_snapshot()
            .iter()
            .any(|message| message.starts_with(&line))
    }

    /// A body whose request frame, envelope included, encodes to exactly `target` bytes;
    /// the bin header grows at 256 bytes so the search is over lengths rather than
    /// arithmetic.
    pub(crate) fn request_body_of_encoded_len(origin: OriginName, target: usize) -> Value {
        (0..target)
            .map(|n| Value::Binary(vec![0xab; n]))
            .find(|body| {
                let enveloped = Envelope::new(origin, body.clone()).into_value();
                request_frame("/echo", enveloped).encode().len() == target
            })
            .unwrap_or_else(|| panic!("no body encodes a {target}-byte request frame"))
    }

    pub(crate) fn response_body_of_encoded_len(target: usize) -> Value {
        (0..target)
            .map(|n| Value::Binary(vec![0xcd; n]))
            .find(|body| {
                ResponseFrame::new(RequestId::from([0; 16]), body.clone())
                    .encode()
                    .len()
                    == target
            })
            .unwrap_or_else(|| panic!("no body encodes a {target}-byte response frame"))
    }

    /// Roughly what a peer card carries: enough to need a resource in either direction.
    fn card() -> Value {
        Value::Map(vec![
            (Value::from("display_name"), Value::from("Alex Clarke")),
            (
                Value::from("session"),
                Value::from("mesh-transport-pairing-session"),
            ),
            (Value::from("objective"), Value::from("o".repeat(320))),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("phase"), Value::from("implementing")),
                    (Value::from("tasks_done"), Value::from(7)),
                    (Value::from("notes"), Value::from("n".repeat(160))),
                ]),
            ),
        ])
    }

    /// Sends a `/slow` request the responder is scripted to hang on, with
    /// `SHORT_REQUEST_TIMEOUT`, and returns the in-flight request with what the responder
    /// saw of it.
    pub(crate) async fn hanging_request(
        requester: &Requester,
        recorder: &Recorder,
        desc: &DestinationDesc,
    ) -> (JoinHandle<Result<Value, RequestError>>, Seen) {
        hanging_request_on(requester, recorder, desc, "/slow", SHORT_REQUEST_TIMEOUT).await
    }

    /// `hanging_request` on `path` with `request_timeout`: `TRANSFER_REQUEST_TIMEOUT` when
    /// the test goes on to answer the request as a resource, `SHORT_REQUEST_TIMEOUT` when
    /// it never answers.
    async fn hanging_request_on(
        requester: &Requester,
        recorder: &Recorder,
        desc: &DestinationDesc,
        path: &'static str,
        request_timeout: Duration,
    ) -> (JoinHandle<Result<Value, RequestError>>, Seen) {
        recorder.queue(Script::Hang);
        let before = recorder.seen_count();
        let transport = requester.transport.clone();
        let identity = requester.identity.clone();
        let origin = requester.origin;
        let desc = *desc;
        let in_flight = tokio::spawn(async move {
            link::request(
                &transport,
                &identity,
                &desc,
                path,
                Envelope::new(origin, Value::Nil),
                RequestOptions {
                    request_timeout,
                    ..RequestOptions::default()
                },
            )
            .await
        });
        wait_until("the responder to receive the hanging request", || {
            recorder.seen_count() > before
        })
        .await;
        (in_flight, recorder.last())
    }

    pub(crate) fn timed_out_slow_request() -> RequestError {
        timed_out_after("/slow", SHORT_REQUEST_TIMEOUT)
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

    /// `answer_as_resource` for a `NodePair`: node B answers the request it `seen` from
    /// node A, holding node A's interface manager across the send for the reason given
    /// there.
    async fn answer_pair_as_resource(pair: &NodePair, seen: &Seen, bytes: Vec<u8>) {
        let transport = pair.node_a.transport().await.unwrap();
        let manager = transport.iface_manager();
        let held = manager.lock().await;
        pair.responder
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
    }

    /// A response frame for `request_id` that encodes to one byte over `max`.
    fn oversize_response(request_id: RequestId, body: Vec<u8>, max: usize) -> Vec<u8> {
        response_frame_of(request_id, body, max + 1)
    }

    /// A response frame for `request_id` that encodes to exactly `len` bytes.
    fn response_frame_of(request_id: RequestId, body: Vec<u8>, len: usize) -> Vec<u8> {
        let bytes = ResponseFrame::new(request_id, Value::Binary(body)).encode();
        assert_eq!(bytes.len(), len);
        bytes
    }

    /// A response body that encodes one byte over `max` and compresses to a single
    /// part: a repeating byte sequence rather than a constant, so a body reassembled out
    /// of order would not compare equal. For the per-path bound only the assembled length
    /// matters, and a one-part transfer keeps the window ladder, and the time it takes to
    /// climb on a loaded machine, out of a test about that bound.
    fn compressible_response_body(max: usize) -> Vec<u8> {
        compressible_body_framing_to(max + 1)
    }

    /// `compressible_response_body` for a response frame of exactly `len` bytes.
    fn compressible_body_framing_to(len: usize) -> Vec<u8> {
        (0..=u8::MAX)
            .cycle()
            .take(len - RESPONSE_FRAME_OVERHEAD)
            .collect()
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

    /// A started `MeshRuntime` (node A) connected to a bare responder (node B), so either
    /// side can request from the other.
    pub(crate) struct NodePair {
        pub(crate) responder: Responder,
        pub(crate) recorder_b: Arc<Recorder>,
        pub(crate) node_a: Arc<MeshRuntime>,
        recorder_a: Arc<Recorder>,
        pub(crate) a_desc: DestinationDesc,
        relay: Option<TransportRelay>,
        _tmp: TempDir,
    }

    impl NodePair {
        /// Node A with a recorder in place of the dispatcher `start` installs.
        pub(crate) async fn start(tag: &str) -> Self {
            let pair = Self::start_as_started(tag).await;
            pair.node_a.set_request_handler(pair.recorder_a.clone());
            pair
        }

        /// Node A exactly as `start` leaves it, serving through its own dispatcher.
        async fn start_as_started(tag: &str) -> Self {
            Self::start_with(tag, |_| {}, |_| TrustList::default()).await
        }

        /// `start_as_started` with node A's config adjusted by `configure` and its trust
        /// list built from the responder, written before the start that loads it.
        pub(crate) async fn start_with(
            tag: &str,
            configure: impl FnOnce(&mut MeshConfig),
            trust: impl FnOnce(&Responder) -> TrustList,
        ) -> Self {
            Self::start_joined(tag, &[], configure, trust).await
        }

        /// `start_with` with node A joined to a relay that dials the responder and every
        /// server on `ports`, so A reaches each of them through it.
        pub(crate) async fn start_via_relay(
            tag: &str,
            ports: &[u16],
            trust: impl FnOnce(&Responder) -> TrustList,
        ) -> Self {
            Self::start_joined(tag, ports, |_| {}, trust).await
        }

        async fn start_joined(
            tag: &str,
            ports: &[u16],
            configure: impl FnOnce(&mut MeshConfig),
            trust: impl FnOnce(&Responder) -> TrustList,
        ) -> Self {
            let recorder_b = Arc::new(Recorder::default());
            // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the responder matches it.
            let responder =
                Responder::listen(recorder_b.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
            let mut b_announces = responder.transport.recv_announces().await;
            let relay = if ports.is_empty() {
                None
            } else {
                let relay = TransportRelay::start().await;
                relay.dial(responder.port).await;
                for port in ports {
                    relay.dial(*port).await;
                }
                Some(relay)
            };

            let tmp = TempDir::new(tag);
            let paths = mesh_paths(&tmp);
            trust(&responder).write(&paths.config_dir);
            let mut config = rnsd_config(relay.as_ref().map_or(responder.port, |relay| relay.port));
            configure(&mut config);
            let mut session = Session::default();
            let node_a = TestNode::untagged()
                .config(config)
                .start_in(&tmp, &mut session)
                .await
                .unwrap();
            let recorder_a = Arc::new(Recorder::default());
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
            Self {
                responder,
                recorder_b,
                node_a,
                recorder_a,
                a_desc,
                relay,
                _tmp: tmp,
            }
        }

        /// Announces node B so node A has a path to it, waiting until A files B as a peer.
        /// B counts as heard in A's run already, so the announce starts no background
        /// card fetch that would take one of B's scripted replies.
        /// After the announce the row alone is enough to link: A files it from a direct
        /// loopback announce its transport has already taken B's path from. A trust grant
        /// made later can still start a fetch; `test_support::wait_for_peer` waits one out.
        pub(crate) async fn introduce_b_to_a(&self) {
            let b_app_data = AnnounceAppData {
                version: 1,
                display_name: Some("Bea".to_string()),
            }
            .encode()
            .unwrap();
            let b_hash = self.responder.desc.address_hash.to_hex_string();
            self.node_a.card_cadence().note_heard(&b_hash);
            self.responder.announce(Some(&b_app_data)).await;
            let peers = self.node_a.peers();
            wait_until("node A to file node B as a peer", || {
                peers
                    .snapshot()
                    .iter()
                    .any(|peer| peer.destination_hash == b_hash)
            })
            .await;
        }

        /// Node A's trust records less the grant its start seeds for its own identity.
        fn trust_records_of_others(&self) -> Vec<TrustRecord> {
            let own = self.node_a.fingerprint();
            self.node_a
                .trust()
                .records()
                .into_iter()
                .filter(|record| record.hash != own)
                .collect()
        }

        /// Node B asks node A for its status card as `identity`, sending `body`.
        async fn status_of_a(&self, identity: &TransportIdentity, body: Value) -> StatusCard {
            let reply = link::request(
                &self.responder.transport,
                identity,
                &self.a_desc,
                STATUS_PATH,
                self.responder.envelope(body),
                RequestOptions::default(),
            )
            .await
            .unwrap();
            StatusCard::from_value(&reply).unwrap()
        }

        /// Node B asks node A's `path` as itself.
        pub(crate) async fn b_asks_a(
            &self,
            path: &str,
            body: Value,
            options: RequestOptions,
        ) -> Value {
            self.b_asks_destination(&self.a_desc, path, body, options)
                .await
        }

        /// Node B asks `path` of `desc`, a destination of node A's other than the one it
        /// started as, the way `b_asks_a` asks the original.
        pub(crate) async fn b_asks_destination(
            &self,
            desc: &DestinationDesc,
            path: &str,
            body: Value,
            options: RequestOptions,
        ) -> Value {
            link::request(
                &self.responder.transport,
                &self.responder.identity,
                desc,
                path,
                self.responder.envelope(body),
                options,
            )
            .await
            .unwrap()
        }

        /// Node B's transport asks node A's `path` proving `identity` instead of B's own,
        /// the way `status_of_a` does: a second peer behind the same link endpoint.
        pub(crate) async fn asks_a_as(
            &self,
            identity: &TransportIdentity,
            path: &str,
            body: Value,
            options: RequestOptions,
        ) -> Value {
            link::request(
                &self.responder.transport,
                identity,
                &self.a_desc,
                path,
                self.responder.envelope(body),
                options,
            )
            .await
            .unwrap()
        }

        /// Stops node A through a slot, the way the REPL does, and returns how long it took.
        pub(crate) async fn stop_node_a(self) -> Duration {
            let slot = Arc::new(MeshSlot::default());
            slot.install(self.node_a).unwrap();
            let stopping = Instant::now();
            assert!(slot.stop().await.unwrap());
            let stopped_in = stopping.elapsed();
            self.responder.stop().await;
            stopped_in
        }

        /// Takes node B off the network while node A, and anything else A joined, stays
        /// up: B's listener stops and the relay, if A joined one, forgets its path to B, so
        /// nothing answers for B any more.
        pub(crate) async fn stop_b(&self) {
            self.responder.stop_listening().await;
            if let Some(relay) = &self.relay {
                relay
                    .expire_path(&self.responder.desc.address_hash.to_hex_string())
                    .await;
            }
        }

        /// Node A's config dir, where its global share list lives.
        fn config_dir_a(&self) -> PathBuf {
            mesh_paths(&self._tmp).config_dir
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

    /// The handler sees the peer's identity only once the peer has proven it on the link;
    /// before that the request reaches it anonymous.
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

    /// The library's warning that it refused a request advertisement on `link_id`, if it
    /// has. The link id renders the way `AddressHash`'s `Display` does, between slashes.
    pub(crate) fn library_request_refusal_on(link_id: LinkId) -> Option<String> {
        let opening = format!("reject_request_advertisement link={link_id} hash=");
        warn_snapshot()
            .into_iter()
            .find(|line| line.contains(&opening))
    }

    /// Whether the library has refused a request advertisement on `link_id` one byte over
    /// the destination's cap. The advertisement's hash sits between the link and the
    /// sizes, and the transfer size depends on compression, so only the data size and the
    /// limit are matched. The library warns on a link's first refusal; that line ends with
    /// the limit followed by `rejected=1`.
    pub(crate) fn library_refused_oversize_request(link_id: LinkId) -> bool {
        let sizes = format!("data_size={} transfer_size=", MAX_REQUEST_PAYLOAD_BYTES + 1);
        let limit = format!(" limit={MAX_REQUEST_PAYLOAD_BYTES} rejected=1");
        library_request_refusal_on(link_id)
            .is_some_and(|line| line.contains(&sizes) && line.ends_with(&limit))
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
                (id8.clone(), "refused: DefaultClosed (knocked)".to_string()),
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
    /// and the request after it is served too. Neither branch splits into a refusal with
    /// no line or a served request with an error line.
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
        assert_eq!(from, Origin::Peer(presenter_hex[..8].to_string()));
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
        assert_eq!(from, Origin::Peer(presenter_hex[..8].to_string()));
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
            "from {} on link {}: refused: DefaultClosed (knocked)",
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
                "The mesh announce for destination {} failed for the test",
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
                .any(|m| m.contains("refused: DefaultClosed (knocked)"))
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

        let removed = pair
            .node_a
            .trust()
            .block_identity(slot.as_ref(), &peer_hex, None, SystemTime::now())
            .unwrap();
        assert!(
            removed.is_empty(),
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
        let knocked_on =
            link_in_refusal_log(&b_identity_hex[..8], "refused: DefaultClosed (knocked)");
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

    /// Records every line the gate surfaces.
    #[derive(Default)]
    struct RecordingSurface {
        notes: Mutex<Vec<IdleNotify>>,
    }

    impl RecordingSurface {
        fn count(&self) -> usize {
            self.notes.lock().len()
        }

        fn only(&self) -> (Source, Origin, String) {
            let notes = self.notes.lock();
            assert_eq!(notes.len(), 1, "exactly one surfaced line");
            (
                notes[0].source,
                notes[0].origin.clone(),
                notes[0].text.plain(),
            )
        }
    }

    impl KnockSurface for RecordingSurface {
        fn surface(&self, note: IdleNotify) -> bool {
            self.notes.lock().push(note);
            true
        }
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

    /// The knock path as `MeshRuntime::start` wires it, in front of `responder`: the real
    /// dispatcher over `list`, a bounded channel, a drain task and a gate surfacing into
    /// `surface`.
    struct KnockRig {
        gate: Arc<KnockGate>,
        cancel: CancellationToken,
        _tmp: TempDir,
    }

    fn knock_rig(
        responder: &Responder,
        list: &TrustList,
        tag: &str,
        surface: Weak<dyn KnockSurface>,
    ) -> KnockRig {
        let (trust, tmp) = list.open(tag);
        let (sink, rx) = ChannelKnockSink::new(KNOCK_QUEUE_CAPACITY);
        responder
            .adapter
            .set_handler(Arc::new(Dispatcher::new(trust.clone(), sink)));
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = Arc::new(KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        ));
        gate.attach(surface);
        let cancel = CancellationToken::new();
        tokio::spawn(drain_knocks(rx, gate.clone(), cancel.clone()));
        KnockRig {
            gate,
            cancel,
            _tmp: tmp,
        }
    }

    fn short_knock_options() -> KnockOptions {
        KnockOptions {
            request: short_options(),
            ..KnockOptions::default()
        }
    }

    /// Node A knocks node B over a link. B's dispatcher answers `NoAccess`, which is the
    /// knock landing: A reports `Direct`, B surfaces one line naming both full hashes and
    /// the intro, and files the knock. A second knock lands too but is surfaced no more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knock_over_a_link_lands_as_direct_and_is_surfaced_once() {
        let pair = NodePair::start_as_started("request-knock-direct").await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default().identity(&a_identity, false),
            "request-knock-direct-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );
        assert!(
            pair.node_a.propagation_nodes().select().is_err(),
            "with no node heard, any fallback would have failed rather than reported Direct"
        );

        let outcome = pair
            .node_a
            .knock(
                Route::unasked(pair.responder.desc),
                &KnockIntro::new("hi from A").unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            KnockOutcome {
                via: KnockVia::Direct,
                fallback: None,
            }
        );
        wait_until("node B to surface the knock", || surface.count() == 1).await;
        let (source, origin, text) = surface.only();
        assert_eq!(source, Source::Knock);
        assert_eq!(origin, Origin::Peer(a_identity[..8].to_string()));
        assert!(
            text.contains(&format!(
                "{} / {} asks you to trust them: \"hi from A\"",
                &a_identity[..8],
                &a_instance[..8]
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access trust session {a_instance}")),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh people info {a_instance}")),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access block user {a_identity}")),
            "{text}"
        );
        let cached = rig.gate.cache().list(SystemTime::now()).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].identity_hash, a_identity);
        assert_eq!(cached[0].destination_hash, a_instance);
        assert_eq!(cached[0].intro.as_deref(), Some("hi from A"));

        let again = pair
            .node_a
            .knock(
                Route::unasked(pair.responder.desc),
                &KnockIntro::new("").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(again.via, KnockVia::Direct);
        wait_until("node B to file the second knock", || {
            rig.gate.cache().list(SystemTime::now()).unwrap().len() == 2
        })
        .await;
        assert_eq!(surface.count(), 1, "one line per instance per session");
        assert_eq!(
            rig.gate.cache().list(SystemTime::now()).unwrap()[0].intro,
            None
        );
        rig.cancel.cancel();
        pair.stop_node_a().await;
    }

    /// Node B knocks node A, where A is a started runtime with a slot installed over it:
    /// the dispatcher `start` wired, the gate `start` built and the surface `install`
    /// attached. B's identity is on A's list but its instance is not, so the knock is
    /// refused `NoAccess` and the one line it earns reaches the slot's idle sink.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knock_at_a_started_node_surfaces_through_its_installed_slot() {
        let pair = NodePair::start_with(
            "request-knock-installed-slot",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            KNOCK_PATH,
            pair.responder
                .envelope(KnockIntro::new("hello").unwrap().to_request_body()),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].source, Source::Knock);
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
            assert!(notes[0].model_note.is_none());
            let text = notes[0].text.plain();
            assert!(
                text.contains(&format!(
                    "{} / {} asks you to trust them: \"hello\"",
                    &b_identity[..8],
                    &b_instance[..8]
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(".mesh access trust session {b_instance}")),
                "{text}"
            );
        }
        pair.stop_node_a().await;
    }

    /// Node B knocks node A as itself, naming its own instance.
    async fn b_knocks_a(pair: &NodePair) -> Result<Value, RequestError> {
        link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            KNOCK_PATH,
            pair.responder
                .envelope(KnockIntro::new("hello").unwrap().to_request_body()),
            short_options(),
        )
        .await
    }

    /// How many knocks node A's knock file holds right now.
    fn cached_knocks(pair: &NodePair) -> usize {
        pair.node_a
            .knock_gate()
            .cache()
            .list(SystemTime::now())
            .unwrap()
            .len()
    }

    /// The dispatcher logged `outcome` for a request from `id8`; the two halves are
    /// separated by the link id, which the pair does not know.
    fn assert_debug_logged_from(id8: &str, outcome: &str) {
        let from = format!("from {id8} on link ");
        let debugs = debug_snapshot();
        assert!(
            debugs
                .iter()
                .any(|message| message.contains(&from) && message.ends_with(outcome)),
            "no debug message from {id8} ends with {outcome:?}"
        );
    }

    /// B's identity is known to A, so B's first knock is filed and surfaced. Once A denies
    /// B's instance, B's next knock is decoded and refused for the deny: nothing more is
    /// filed and nothing more reaches the idle sink.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_of_an_instance_refuses_its_knock_without_filing_or_surfacing_it() {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-knock-after-instance-deny",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();

        let err = b_knocks_a(&pair).await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the first knock to be filed", || cached_knocks(&pair) == 1).await;
        wait_until("the first knock to surface", || !idle.0.lock().is_empty()).await;
        trust
            .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
            .unwrap();

        let err = b_knocks_a(&pair).await.unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_debug_logged_from(&b_identity[..8], "refused: DestinationDenied");
        assert_eq!(
            trust.authorize(&b_identity, &b_instance),
            crate::mesh::trust::Verdict {
                decision: crate::mesh::trust::Decision::Refuse,
                rule: Rule::DestinationDenied,
            }
        );
        assert_eq!(
            cached_knocks(&pair),
            1,
            "a denied instance's knock is not filed"
        );
        assert_eq!(
            idle.0.lock().len(),
            1,
            "a denied instance's knock is not surfaced"
        );
        pair.stop_node_a().await;
    }

    /// Once A blocks B's identity, B's knock is dropped before decode: it times out on B's
    /// side, nothing is filed and nothing reaches the idle sink.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_of_an_identity_answers_its_knock_with_silence() {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-knock-after-identity-block",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        trust
            .block_identity(slot.as_ref(), &b_identity, None, SystemTime::now())
            .unwrap();

        let err = b_knocks_a(&pair).await.unwrap_err();

        assert_eq!(err, timed_out(KNOCK_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: blocked identity");
        assert_eq!(cached_knocks(&pair), 0, "a blocked identity never knocks");
        assert!(idle.0.lock().is_empty());
        assert!(pair.node_a.knock_gate().tracked_identities().is_empty());
        pair.stop_node_a().await;
    }

    /// B's identity is known to A and its knock has been filed. Forgetting the identity, as
    /// the forget verb does, erases the trust record and the knock, and B's next knock is a
    /// stranger's: dropped before decode, nothing filed, nothing surfaced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forget_of_an_identity_makes_its_later_knock_silent() {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-knock-after-forget",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        let gate = pair.node_a.knock_gate();

        let err = b_knocks_a(&pair).await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the first knock to be filed", || cached_knocks(&pair) == 1).await;
        wait_until("the first knock to surface", || !idle.0.lock().is_empty()).await;
        assert_eq!(gate.tracked_identities(), vec![b_identity.clone()]);
        let forgotten = trust
            .forget_identity(slot.as_ref(), &b_identity, false)
            .unwrap();
        assert!(forgotten.identity_record);
        assert_eq!(gate.forget_identity(&b_identity).unwrap(), 1);
        assert_eq!(cached_knocks(&pair), 0);
        assert!(gate.tracked_identities().is_empty());
        assert!(pair.trust_records_of_others().is_empty());

        let err = b_knocks_a(&pair).await.unwrap_err();

        assert_eq!(err, timed_out(KNOCK_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
        assert_eq!(cached_knocks(&pair), 0, "a stranger's knock is not filed");
        assert!(gate.tracked_identities().is_empty());
        assert_eq!(idle.0.lock().len(), 1, "a stranger's knock is not surfaced");
        pair.stop_node_a().await;
    }

    /// Denying B's instance and then lifting the deny trusts nothing: B's identity is still
    /// known, so its knock is filed and surfaced, and the instance is refused default-closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unblock_of_an_instance_leaves_the_peer_untrusted_and_knockable() {
        let pair = NodePair::start_with(
            "request-knock-after-instance-undeny",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        trust
            .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
            .unwrap();
        trust
            .undeny_destination(slot.as_ref(), &b_instance, false)
            .unwrap();
        assert!(trust.denied().is_empty());

        let err = b_knocks_a(&pair).await.unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;
        wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
        assert_eq!(
            trust.authorize(&b_identity, &b_instance),
            crate::mesh::trust::Verdict {
                decision: crate::mesh::trust::Decision::Refuse,
                rule: Rule::DefaultClosed,
            }
        );
        let records = pair.trust_records_of_others();
        assert_eq!(records.len(), 1, "{records:#?}");
        assert_eq!(records[0].hash, b_identity);
        assert!(!records[0].all_destinations);
        pair.stop_node_a().await;
    }

    /// B's identity is trusted for all destinations and B's own instance also carries a
    /// bound record. Revoking B as a user, as `.mesh access revoke user` does, takes the
    /// grant and the bound record: the identity entry stays on file granting nothing, so
    /// B is known but not trusted. B's status request is refused rather than dropped, and
    /// B's request to be trusted is filed and surfaced, so `.mesh access requests` lists it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn untrust_identity_takes_grant_and_record_and_files_the_users_knock() {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-untrust-identity-own-record",
            |_| {},
            |responder| {
                let b_identity = responder.desc.identity.address_hash.to_hex_string();
                TrustList::default()
                    .identity(&b_identity, true)
                    .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();

        pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert!(
            debug_snapshot().iter().any(|m| m
                .contains(&format!("from {} on link ", &b_identity[..8]))
                && m.contains("served: ")),
            "B is served before the grant is withdrawn: {:#?}",
            debug_snapshot()
        );

        let revoked = trust
            .untrust_identity(slot.as_ref(), &b_identity, false)
            .unwrap();
        assert!(revoked.was_granting);
        assert_eq!(revoked.removed, vec![b_instance.clone()]);
        let records = trust.records();
        let identity_record = records
            .iter()
            .find(|record| record.hash == b_identity)
            .expect("the identity entry stays, granting nothing");
        assert!(!identity_record.all_destinations, "{identity_record:#?}");
        assert!(
            !records.iter().any(|record| record.hash == b_instance),
            "the bound destination record goes: {records:#?}"
        );
        assert_eq!(
            trust.authorize(&b_identity, &b_instance).rule,
            Rule::DefaultClosed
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
            "a known user's request is refused, not dropped"
        );
        let err = b_knocks_a(&pair).await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the knock to be filed", || cached_knocks(&pair) >= 1).await;
        wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
        pair.stop_node_a().await;
    }

    /// B's identity is trusted for all destinations and nothing else of B is on file.
    /// Revoking B as a user with no instance bound keeps the identity entry, granting
    /// nothing, so B is known, not a stranger: its next status request is refused, and its
    /// request to be trusted is filed. Forgetting B makes the stranger whose request is
    /// dropped before decode (B times out), with nothing filed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn untrust_identity_with_nothing_bound_leaves_a_known_user_and_forget_a_stranger() {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-untrust-identity-nothing-bound",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), true)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let trust = pair.node_a.trust();

        pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_debug_logged_from(&b_identity[..8], "served: IdentityTrusted");

        let revoked = trust
            .untrust_identity(slot.as_ref(), &b_identity, false)
            .unwrap();
        assert!(revoked.was_granting && revoked.removed.is_empty());
        assert_eq!(
            trust.identity_standing(&b_identity),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        let err = b_knocks_a(&pair).await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;

        trust
            .forget_identity(slot.as_ref(), &b_identity, false)
            .unwrap();
        pair.node_a
            .knock_gate()
            .forget_identity(&b_identity)
            .unwrap();
        idle.0.lock().clear();
        let records = pair.trust_records_of_others();
        assert!(records.is_empty(), "{records:#?}");
        assert_eq!(
            trust.identity_standing(&b_identity),
            IdentityStanding::Unknown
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

        assert_eq!(err, timed_out(STATUS_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
        assert_eq!(cached_knocks(&pair), 0);
        assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
        pair.stop_node_a().await;
    }

    /// Names are display only: B named by A's owner, and by the names B's card
    /// advertised (recorded directly here), is still a stranger whose request A drops
    /// unanswered; the drop leaves the names on file and logs none of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_named_stranger_is_dropped_as_unknown() {
        install_log_collector();
        let pair =
            NodePair::start_with("request-named-stranger", |_| {}, |_| TrustList::default()).await;
        let (_slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_destination = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        let names = ["Quorra-rq1", "Quorra-rq2", "Quorra-rq3", "Quorra-rq4"];
        trust
            .set_person_alias(&b_identity, Some(names[0]), &[])
            .unwrap();
        trust
            .set_session_alias(&b_identity, &b_destination, Some(names[1]), &[])
            .unwrap();
        assert!(
            trust
                .record_advertised(&b_identity, &b_destination, Some(names[2]), Some(names[3]))
                .unwrap()
        );
        assert_eq!(
            trust.identity_standing(&b_identity),
            IdentityStanding::Unknown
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

        assert_eq!(err, timed_out(STATUS_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
        assert_eq!(cached_knocks(&pair), 0);
        assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());
        assert!(pair.trust_records_of_others().is_empty());
        let people = trust.people(&[]);
        assert_eq!(
            people.person(&b_identity).map(|alias| alias.text.as_str()),
            Some(names[0])
        );
        assert_eq!(
            people
                .session(&b_identity, &b_destination)
                .map(|alias| alias.text.as_str()),
            Some(names[1])
        );
        let logged: Vec<String> = crate::testing::debug_snapshot()
            .into_iter()
            .chain(crate::testing::info_snapshot())
            .chain(crate::testing::warn_snapshot())
            .collect();
        for name in names {
            assert!(
                !logged.iter().any(|line| line.contains(name)),
                "{name} was logged"
            );
        }
        pair.stop_node_a().await;
    }

    /// B's identity is trusted for all destinations and B's instance carries a bound
    /// record, but B has not been heard yet (no peer row). `block <destination>` removes
    /// the record and writes the deny; `unblock <destination>` lifts the deny and reports
    /// what serves the instance next. With the record gone and no peer row, nothing binds
    /// the hash to B's identity, so the lift cannot name the grant; it says so rather than
    /// "nothing", since B's very next status request is served under that grant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unblock_of_an_unheard_instance_under_a_standing_grant_reports_its_identity_as_unresolved()
     {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-unblock-unheard-under-grant",
            |_| {},
            |responder| {
                let b_identity = responder.desc.identity.address_hash.to_hex_string();
                TrustList::default()
                    .identity(&b_identity, true)
                    .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
            },
        )
        .await;
        let (slot, _idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        assert!(
            pair.node_a.peers().get(&b_instance).is_none(),
            "B has not announced, so A holds no peer row for it"
        );

        trust
            .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
            .unwrap();
        let row = trust
            .records()
            .into_iter()
            .find(|record| record.hash == b_instance)
            .expect("the deny shows as a row");
        assert!(
            row.denied && row.identity.is_none(),
            "block removed the record and left the deny alone: {row:#?}"
        );
        let served_by = trust
            .undeny_destination(slot.as_ref(), &b_instance, false)
            .unwrap();
        assert!(trust.denied().is_empty());

        pair.status_of_a(&pair.responder.identity, Value::Nil).await;
        assert_debug_logged_from(&b_identity[..8], "served: IdentityTrusted");
        assert_eq!(
            served_by,
            ServedBy::Unresolved,
            "the lift must not report a standing the next request contradicts"
        );
        pair.stop_node_a().await;
    }

    /// Every store node A keeps of B at once: the identity record, a destination record of
    /// another instance of B's with a deny over it, a filed knock, the gate's per-identity
    /// state and an envoy thread. Forgetting the identity, as the forget verb does, leaves
    /// none of them, and the trust file on disk names neither hash. A block is not seeded:
    /// a blocked identity's knock is silenced, so no knock could be filed beside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forget_of_an_identity_leaves_no_record_in_any_store() {
        let other_instance = hex_lower(&[0x5b; 16]);
        let pair = NodePair::start_with(
            "request-forget-sweeps-every-store",
            |config| config.envoy_memory.enabled = true,
            |responder| {
                let b_identity = responder.desc.identity.address_hash.to_hex_string();
                TrustList::default()
                    .identity(&b_identity, false)
                    .destination(&other_instance, &b_identity)
                    .deny(&other_instance)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        let gate = pair.node_a.knock_gate();
        let trust_path = mesh_config_dir(&pair.config_dir_a()).join("trust.yaml");
        let names_b = |record: &crate::mesh::trust::TrustRecord| {
            record.hash == b_identity
                || record.hash == other_instance
                || record.identity.as_deref() == Some(b_identity.as_str())
        };

        let err = b_knocks_a(&pair).await.unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        wait_until("the knock to be filed", || cached_knocks(&pair) == 1).await;
        wait_until("the knock to surface", || !idle.0.lock().is_empty()).await;
        pair.node_a
            .envoy_memory()
            .expect("an enabled store is opened at start")
            .save(
                &b_identity,
                crate::mesh::envoy_sessions::TEST_DESTINATION,
                "first",
                vec![
                    EnvoyTurn {
                        role: EnvoyRole::User,
                        text: "where were we?".to_string(),
                    },
                    EnvoyTurn {
                        role: EnvoyRole::Assistant,
                        text: "the build".to_string(),
                    },
                ],
                SystemTime::now(),
            )
            .unwrap();
        assert_eq!(
            trust
                .records()
                .iter()
                .filter(|record| names_b(record))
                .count(),
            2
        );
        assert_eq!(trust.denied().len(), 1);
        assert_eq!(gate.tracked_identities(), vec![b_identity.clone()]);
        assert_eq!(
            trust
                .remembered_envoy_threads(&b_identity)
                .unwrap()
                .unwrap(),
            RememberedOf {
                threads: 1,
                unreadable_stores: 0,
            }
        );
        let before = fs::read(&trust_path).unwrap();
        assert!(contains_bytes(&before, &b_identity));
        assert!(contains_bytes(&before, &other_instance));

        let forgotten = trust
            .forget_identity(slot.as_ref(), &b_identity, false)
            .unwrap();
        let knocks = gate.forget_identity(&b_identity).unwrap();

        assert_eq!(
            forgotten,
            crate::mesh::trust::Forgotten {
                identity_record: true,
                instances: vec![other_instance.clone()],
                denies: vec![other_instance.clone()],
                blocked: false,
                names: false,
            }
        );
        assert_eq!(knocks, 1);
        let records = trust.records();
        assert!(!records.iter().any(names_b), "{records:#?}");
        assert!(trust.denied().is_empty());
        assert!(trust.blocked().is_empty());
        assert!(
            gate.cache()
                .list(SystemTime::now())
                .unwrap()
                .iter()
                .all(|knock| knock.identity_hash != b_identity)
        );
        assert!(gate.tracked_identities().is_empty());
        assert_eq!(
            trust
                .remembered_envoy_threads(&b_identity)
                .unwrap()
                .unwrap(),
            RememberedOf {
                threads: 0,
                unreadable_stores: 0,
            }
        );
        let after = fs::read(&trust_path).unwrap();
        assert!(!contains_bytes(&after, &b_identity));
        assert!(!contains_bytes(&after, &other_instance));
        pair.stop_node_a().await;
    }

    /// B's identity is trusted for all destinations and B's own instance carries a bound
    /// record; A has heard B announce. A blocks the instance, then the whole identity, then
    /// lifts the instance block alone: the lift names the identity's block as what still
    /// refuses the instance, and B's status request is dropped in silence. Lifting the
    /// identity block trusts nothing (B is a stranger whose request is dropped), and the
    /// remedy the instance line named, `.mesh access trust session <destination>`, is accepted afterwards
    /// and serves B's next request on the destination tier.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unblock_of_an_instance_under_a_blocked_identity_names_the_block_and_its_remedy_works()
    {
        install_log_collector();
        let pair = NodePair::start_with(
            "request-unblock-under-identity-block",
            |_| {},
            |responder| {
                let b_identity = responder.desc.identity.address_hash.to_hex_string();
                TrustList::default()
                    .identity(&b_identity, true)
                    .destination(&responder.desc.address_hash.to_hex_string(), &b_identity)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let trust = pair.node_a.trust();
        pair.node_a.peers().observe(
            PeerSighting {
                destination_hash: b_instance.clone(),
                identity_hash: b_identity.clone(),
                name_hash: hex_lower(&pair.responder.origin().0),
                public_key: None,
                display_name: None,
                protocol_version: MESH_PROTOCOL_VERSION,
            },
            SystemTime::now(),
        );

        trust
            .deny_destination(slot.as_ref(), &b_instance, None, SystemTime::now(), false)
            .unwrap();
        trust
            .block_identity(slot.as_ref(), &b_identity, None, SystemTime::now())
            .unwrap();
        let served_by = trust
            .undeny_destination(slot.as_ref(), &b_instance, false)
            .unwrap();

        assert_eq!(
            served_by,
            ServedBy::IdentityBlocked(b_identity.clone()),
            "the lift names the block that still refuses the instance"
        );
        assert!(trust.denied().is_empty(), "the deny alone went");
        assert_eq!(
            trust.identity_standing(&b_identity),
            IdentityStanding::Blocked,
            "unblocking the instance does not touch the identity's block"
        );
        let status = || {
            link::request(
                &pair.responder.transport,
                &pair.responder.identity,
                &pair.a_desc,
                STATUS_PATH,
                pair.responder.envelope(Value::Nil),
                short_options(),
            )
        };
        assert_eq!(status().await.unwrap_err(), timed_out(STATUS_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: blocked identity");

        trust
            .unblock_identity(slot.as_ref(), &b_identity, false)
            .unwrap();

        assert_eq!(
            trust.identity_standing(&b_identity),
            IdentityStanding::Unknown,
            "lifting the identity block trusts nothing"
        );
        let records = pair.trust_records_of_others();
        assert!(records.is_empty(), "{records:#?}");
        assert_eq!(status().await.unwrap_err(), timed_out(STATUS_PATH));
        assert_debug_logged_from(&b_identity[..8], "dropped: unknown identity");
        assert_eq!(cached_knocks(&pair), 0);
        assert!(idle.0.lock().is_empty(), "{:#?}", idle.0.lock());

        let change = trust
            .trust_destination(
                slot.as_ref(),
                &b_instance,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect(
                "the remedy the unblock line names is accepted once the identity block is lifted",
            );
        assert_eq!(change.change, TrustChange::Added);

        pair.status_of_a(&pair.responder.identity, Value::Nil).await;

        assert_debug_logged_from(&b_identity[..8], "served: DestinationTrusted");
        pair.stop_node_a().await;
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
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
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
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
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
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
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
    /// A's own `/status` request to B still goes out, judged by the grant alone (the gate
    /// `mesh__peers with_status: true`, `send_peer` and every trust label use). Sending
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
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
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
            assert_eq!(notes[0].origin, Origin::Peer(b_identity[..8].to_string()));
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

    /// Node A is already trusted from the instance it knocks from. `/knock` still answers
    /// nil, but B's dispatcher hands nothing to its knock sink: no line, no cache file, no
    /// gate state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trusted_instance_calling_knock_is_acknowledged_and_never_reaches_the_sink() {
        install_log_collector();
        let pair = NodePair::start_as_started("request-knock-trusted").await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        let (trust, tmp) = TrustList::default()
            .destination(&a_instance, &a_identity)
            .open("request-knock-trusted-gate");
        let sink = Arc::new(SpySink::default());
        pair.responder
            .adapter
            .set_handler(Arc::new(Dispatcher::new(trust.clone(), sink.clone())));
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        );
        let surface = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);

        let outcome = pair
            .node_a
            .knock(
                Route::unasked(pair.responder.desc),
                &KnockIntro::new("already in").unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(outcome.via, KnockVia::Direct);
        assert_eq!(
            sink.count(),
            0,
            "the sink never hears from a trusted instance"
        );
        assert_eq!(surface.count(), 0);
        assert!(!gate.cache().path().exists());
        assert!(gate.tracked_identities().is_empty());
        assert_debug_logged(&format!("Mesh knock from {} on link ", &a_identity[..8]));
        assert_debug_logged(&format!(
            " is not a knock: already trusted from {}",
            &a_instance[..8]
        ));
        pair.stop_node_a().await;
    }

    /// A blocked identity hears nothing from the dispatcher, so its knock looks like an
    /// unanswered knock to the knocker; with no propagation node heard, the knock fails by
    /// name as unanswered, never as unreachable. Nothing reaches B's gate: no line, no
    /// cache file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_identity_knocking_over_a_link_is_answered_with_silence() {
        let pair = NodePair::start_as_started("request-knock-blocked").await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default()
                .identity(&a_identity, false)
                .block(&a_identity),
            "request-knock-blocked-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );

        let err = pair
            .node_a
            .knock_with(
                &pair.responder.desc,
                &KnockIntro::new("let me in").unwrap(),
                short_knock_options(),
            )
            .await
            .unwrap_err();

        let dest = pair.responder.desc.address_hash.to_hex_string();
        let who = pair.node_a.who_at(&dest).to_string();
        assert!(who.ends_with(&format!(" / {}", &dest[..8])), "{who}");
        assert_eq!(err, KnockError::Unanswered { who });
        assert!(!err.to_string().contains("unreachable"), "{err}");
        assert_eq!(pair.responder.adapter.admitted_count(), 0);
        assert_eq!(surface.count(), 0);
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        rig.cancel.cancel();
        pair.stop_node_a().await;
    }

    /// The live pair with an empty trust list on the receiver: node A is a stranger to B,
    /// so B drops the knock before decoding it, records nothing and says nothing, and the
    /// link that came up stays silent until A's timeout. With no propagation node heard,
    /// A is told the knock went unanswered and what a knock is for; the word
    /// "unreachable" never appears, since the path to B was fine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranger_knocking_over_a_link_is_told_the_knock_went_unanswered() {
        let pair = NodePair::start_as_started("request-knock-stranger").await;
        pair.introduce_b_to_a().await;
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default(),
            "request-knock-stranger-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );
        assert!(pair.node_a.propagation_nodes().select().is_err());

        let err = pair
            .node_a
            .knock_with(
                &pair.responder.desc,
                &KnockIntro::new("anyone home").unwrap(),
                short_knock_options(),
            )
            .await
            .unwrap_err();

        let dest = pair.responder.desc.address_hash.to_hex_string();
        let who = pair.node_a.who_at(&dest).to_string();
        assert!(who.ends_with(&format!(" / {}", &dest[..8])), "{who}");
        assert_eq!(err, KnockError::Unanswered { who: who.clone() });
        assert_eq!(
            err.to_string(),
            format!(
                "Asked {who} to trust you; no answer. A request to be trusted is heard only by a session whose user already knows you (they trusted you, or another session of yours, before); for first contact, exchange session hashes and run `.mesh access trust session <who>` on both sides. No propagation node is known yet to hold the request for it."
            )
        );
        assert_eq!(pair.responder.adapter.admitted_count(), 0);
        assert_eq!(surface.count(), 0);
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        rig.cancel.cancel();
        pair.stop_node_a().await;
    }

    /// The same silent receiver with a propagation node heard: the knock is stored as
    /// before, and the outcome says the link went unanswered rather than that the peer
    /// was out of reach, so the caller's report can say what a knock is for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranger_knock_with_a_propagation_node_is_stored_as_unanswered() {
        install_log_collector();
        let (pair, mut node) = pair_with_propagation_node("request-knock-stranger-fallback").await;
        pair.introduce_b_to_a().await;
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default(),
            "request-knock-stranger-fallback-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );

        let outcome = pair
            .node_a
            .knock_with(
                &pair.responder.desc,
                &KnockIntro::new("anyone home").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            KnockOutcome {
                via: KnockVia::StoreAndForward,
                fallback: Some(KnockFallback::Unanswered),
            }
        );
        let received = node.next_received().await;
        let knock = stored_knock(
            received.bytes(),
            &pair.responder.identity,
            &pair.a_desc.identity,
        );
        assert!(
            matches!(knock, KnockMessage::Knock { intro: Some(ref intro), .. } if intro == "anyone home"),
            "{knock:?}"
        );
        let dest8 = pair.responder.desc.address_hash.to_hex_string()[..8].to_string();
        assert_debug_logged(&format!(
            "Mesh knock to {dest8} drew no answer over the link (No response to the mesh request /knock within "
        ));
        assert!(
            !debug_snapshot()
                .iter()
                .any(|line| line.contains(&format!("Mesh knock to {dest8} could not be delivered"))),
            "a silent peer is not an undeliverable one"
        );
        assert_eq!(surface.count(), 0);
        node.nothing_else_received();
        rig.cancel.cancel();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// `short_knock_options` with the fallback's window shortened too: a post the node
    /// accepts spends the whole window waiting, and loopback needs far less of it.
    fn fallback_knock_options() -> KnockOptions {
        KnockOptions {
            request: short_options(),
            propagation: PropagationOptions {
                reject_window: Duration::from_millis(300),
                ..Default::default()
            },
        }
    }

    /// A destination nobody serves and node A has never heard announced.
    fn ghost_destination() -> (TransportIdentity, DestinationDesc) {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let desc =
            SingleInputDestination::new(identity.clone(), session_destination_name("ghost")).desc;
        (identity, desc)
    }

    /// A `NodePair` whose node A is also joined to a fake propagation node, announced
    /// with a zero stamp cost and already filed by A, so an unreachable knock has
    /// somewhere to fall back to.
    async fn pair_with_propagation_node(tag: &str) -> (NodePair, FakeNode) {
        pair_with_propagation_node_trusting(tag, |_| TrustList::default()).await
    }

    /// `pair_with_propagation_node` with node A's trust list built from the responder.
    async fn pair_with_propagation_node_trusting(
        tag: &str,
        trust: impl FnOnce(&Responder) -> TrustList,
    ) -> (NodePair, FakeNode) {
        let node = FakeNode::listen(TcpServer::DEFAULT_CLIENT_MTU).await;
        let pair = NodePair::start_via_relay(tag, &[node.port], trust).await;
        node.announce(&pn_announce_app_data(true, 0, 256)).await;
        let table = pair.node_a.propagation_nodes();
        wait_until("node A to learn the propagation node", || {
            table.select().is_ok()
        })
        .await;
        (pair, node)
    }

    /// The knock the fake node was handed, read as `ghost`'s node would read it off a
    /// fetch: decrypted with the ghost's key, checked against `knocker`'s signature and
    /// then decoded as the fetch path decodes it.
    fn stored_knock(bytes: &[u8], ghost: &TransportIdentity, knocker: &Identity) -> KnockMessage {
        let wire = stored_message(bytes, &to_core_private_identity(ghost));
        assert_eq!(wire.verify(&to_core_identity(knocker)), Ok(true));
        decode_knock_message(&InboundMessage {
            transient_id: [0u8; 32],
            message_id: [0u8; 32],
            source_identity_hash: knocker.address_hash.to_hex_string(),
            source_delivery_hash: String::new(),
            timestamp: wire.payload.timestamp,
            title: wire.payload.title.map(|bytes| bytes.into_vec()),
            content: wire.payload.content.map(|bytes| bytes.into_vec()),
            fields: wire.payload.fields,
            raw_fields: None,
            stamp_value: None,
        })
    }

    /// Node A knocks a destination it has no path to, with a propagation node learned:
    /// the knock is stored there, signed by A, decryptable by the ghost alone, and names
    /// A's origin so the ghost recomputes A's instance from it. A nearer node that takes
    /// no posts is passed over, as it is for a peer message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_knock_falls_back_to_the_propagation_node() {
        install_log_collector();
        let (pair, mut node) = pair_with_propagation_node("request-knock-fallback").await;
        let (ghost, ghost_desc) = ghost_destination();
        let (_, decoy_desc) = ghost_destination();
        let table = pair.node_a.propagation_nodes();
        table.observe(
            PropagationNode {
                destination: decoy_desc,
                stamp_cost: 0,
                per_transfer_limit_kb: 256,
                propagation_enabled: false,
            },
            0,
            SystemTime::now(),
        );
        assert_eq!(
            table.select().unwrap().destination.address_hash,
            decoy_desc.address_hash,
            "the fetch picker would take the decoy"
        );

        let outcome = pair
            .node_a
            .knock_with(
                &ghost_desc,
                &KnockIntro::new("let me in").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            KnockOutcome {
                via: KnockVia::StoreAndForward,
                fallback: Some(KnockFallback::Unreachable),
            }
        );
        let received = node.next_received().await;
        let knock = stored_knock(received.bytes(), &ghost, &pair.a_desc.identity);
        let origin = OriginName::of(&pair.a_desc.name);
        assert_eq!(
            knock,
            KnockMessage::Knock {
                name_hash: origin.0,
                intro: Some("let me in".to_string()),
            }
        );
        assert_eq!(
            destination_address(&origin.0, &pair.a_desc.identity.address_hash).to_hex_string(),
            pair.node_a.destination_hash().await
        );
        let ghost_hex = ghost_desc.address_hash.to_hex_string();
        let dest8 = &ghost_hex[..8];
        assert_debug_logged(&format!(
            "Mesh knock to {dest8} could not be delivered over a link (The mesh link failed: no known path to destination {dest8})"
        ));
        let offenders: Vec<String> = debug_snapshot()
            .into_iter()
            .chain(warn_snapshot())
            .filter(|line| line.contains(dest8))
            .collect();
        assert!(
            !offenders.iter().any(|line| line.contains(&ghost_hex)),
            "the fallback line must carry the destination truncated, never as a 32-hex run: {offenders:#?}"
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A refusal is the knock landing, so a reachable peer's `NoAccess` never reaches the
    /// propagation node even when one is known.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_knock_is_direct_and_leaves_the_propagation_node_alone() {
        let (pair, mut node) =
            pair_with_propagation_node("request-knock-refused-no-fallback").await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default().identity(&a_identity, false),
            "request-knock-refused-no-fallback-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );

        let outcome = pair
            .node_a
            .knock_with(
                &pair.responder.desc,
                &KnockIntro::new("hi from A").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap();

        assert_eq!(outcome.via, KnockVia::Direct);
        wait_until("node B to surface the knock", || surface.count() == 1).await;
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        rig.cancel.cancel();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A reachable peer answering `/knock` with any refusal other than `NoAccess` did not
    /// file the knock and is not unreachable either: the knocker gets the refusal back as
    /// a direct failure, and the propagation node known to it is never posted to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_other_than_no_access_is_a_direct_failure_and_never_stored() {
        install_log_collector();
        let (pair, mut node) =
            pair_with_propagation_node("request-knock-throttled-no-fallback").await;
        pair.introduce_b_to_a().await;
        pair.recorder_b
            .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));

        let err = pair
            .node_a
            .knock_with(
                &pair.responder.desc,
                &KnockIntro::new("hi from A").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap_err();

        assert_eq!(
            err,
            KnockError::Direct(RequestError::Refused(RefusalCode::Throttled))
        );
        assert_eq!(
            err.to_string(),
            "The request to be trusted could not be sent: That session refused the request: throttled (0xf6). Wait a minute and try again"
        );
        assert!(!err.to_string().contains(".mesh people list"), "{err}");
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(KNOCK_PATH));
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        // The log collector is process wide, so both lines are matched on this knock's
        // own destination: another test's fallback must not satisfy or spoil them.
        let dest8 = pair.responder.desc.address_hash.to_hex_string()[..8].to_string();
        assert_debug_logged(&format!(
            "Mesh knock to {dest8} was not filed over the link: "
        ));
        assert!(
            !debug_snapshot().iter().any(|line| {
                line.contains(&format!("Mesh knock to {dest8} could not be delivered"))
                    || (line.contains(&dest8) && line.contains("storing it with propagation node"))
            }),
            "no fallback may be attempted for a refusal"
        );
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// With no path to the peer and no propagation node heard, the knock fails by name
    /// and points at the command that lists the nodes heard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_knock_with_no_propagation_node_fails_by_name() {
        let started = started_runtime("request-knock-no-node").await;
        let (_, ghost_desc) = ghost_destination();
        assert!(started.runtime.propagation_nodes().select().is_err());

        let err = started
            .runtime
            .knock_with(
                &ghost_desc,
                &KnockIntro::new("anyone there").unwrap(),
                fallback_knock_options(),
            )
            .await
            .unwrap_err();

        assert_eq!(err, KnockError::NoPropagationNode);
        assert!(err.to_string().contains(".mesh people list"), "{err}");
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// `fallback_knock_options` for an access request.
    fn fallback_access_options() -> AccessOptions {
        AccessOptions {
            request: short_options(),
            propagation: PropagationOptions {
                reject_window: Duration::from_millis(300),
                ..Default::default()
            },
        }
    }

    fn access_request(id: &str, paths: &[&str], reason: &str) -> ValidAccess {
        validate_access(
            id,
            paths.iter().map(|path| (*path).to_string()).collect(),
            reason,
        )
        .unwrap()
    }

    /// The access request the fake node was handed, read as `ghost`'s node would read it
    /// off a fetch: decrypted with the ghost's key, checked against `requester`'s
    /// signature and then decoded as the fetch path decodes it.
    fn stored_access(
        bytes: &[u8],
        ghost: &TransportIdentity,
        requester: &Identity,
    ) -> AccessMessage {
        let wire = stored_message(bytes, &to_core_private_identity(ghost));
        assert_eq!(wire.verify(&to_core_identity(requester)), Ok(true));
        decode_access_message(&InboundMessage {
            transient_id: [0u8; 32],
            message_id: [0u8; 32],
            source_identity_hash: requester.address_hash.to_hex_string(),
            source_delivery_hash: String::new(),
            timestamp: wire.payload.timestamp,
            title: wire.payload.title.map(|bytes| bytes.into_vec()),
            content: wire.payload.content.map(|bytes| bytes.into_vec()),
            fields: wire.payload.fields,
            raw_fields: None,
            stamp_value: None,
        })
    }

    /// Node A asks a destination it has no path to for access, with a propagation node
    /// learned: the request is stored there, signed by A, decryptable by the ghost alone,
    /// carrying the id, the paths and the reason, and naming A's origin so the ghost
    /// recomputes A's instance from it. The requester reads it as pending.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_access_request_falls_back_to_the_propagation_node() {
        let (pair, mut node) = pair_with_propagation_node("request-access-fallback").await;
        let (ghost, ghost_desc) = ghost_destination();
        let request = access_request("acc-1", &["src/x.rs", "docs/y.md"], "need the struct");

        let outcome = pair
            .node_a
            .request_access_wire(&ghost_desc, &request, fallback_access_options())
            .await
            .unwrap();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-1".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::StoreAndForward,
                departed: None,
            }
        );
        let received = node.next_received().await;
        let stored = stored_access(received.bytes(), &ghost, &pair.a_desc.identity);
        let origin = OriginName::of(&pair.a_desc.name);
        assert_eq!(
            stored,
            AccessMessage::Access {
                name_hash: origin.0,
                request,
            }
        );
        assert_eq!(
            destination_address(&origin.0, &pair.a_desc.identity.address_hash).to_hex_string(),
            pair.node_a.destination_hash().await
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A reachable peer answering `/access` with a refusal code did not file the request
    /// and is not unreachable either: the requester gets the refusal back as a typed
    /// failure, and the propagation node known to it is never posted to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_access_request_is_a_direct_failure_and_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node("request-access-refused-no-fallback").await;
        pair.introduce_b_to_a().await;
        pair.recorder_b
            .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));
        let request = access_request("acc-1", &["src/x.rs"], "");

        let err = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap_err();

        let destination = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(
            err.to_string(),
            format!(
                "{} refused it: it is busy with a request from you (one at a time per user). Try again in a minute.",
                &destination[..8]
            )
        );
        assert_eq!(err, AccessError::Throttled { destination });
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B answers the access request with a response frame one byte over the path
    /// cap, sent as a Resource. The library refuses the advertisement, so the request
    /// fails as `ResponseOversize` naming the cap; the exchange reached the peer,
    /// so it is a direct failure with nothing stored, and the propagation node known to A
    /// is never posted to.
    ///
    /// The over-cap reply is the only way to reach a direct failure from this surface. A
    /// request from a live node never travels as a Resource: nodes join at the TCP client
    /// default MTU, so the link MDU is far above every per-field cap on an access
    /// request. And a packet-form request over the responder's cap is dropped by the
    /// library without an answer, which times out and does fall back. So a rejected
    /// request advertisement cannot be pinned here; the over-cap reply pins the same
    /// class.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_oversize_access_reply_is_a_direct_failure_and_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node("request-access-oversize-no-fallback").await;
        pair.introduce_b_to_a().await;
        pair.recorder_b.queue(Script::Hang);
        let request = access_request("acc-1", &["src/x.rs"], "");
        let before = pair.recorder_b.seen_count();

        let node_a = pair.node_a.clone();
        let desc = pair.responder.desc;
        let in_flight = tokio::spawn(async move {
            node_a
                .request_access_wire(&desc, &request, fallback_access_options())
                .await
        });
        wait_until("node B to hold the request", || {
            pair.recorder_b.seen_count() > before
        })
        .await;
        let seen = pair.recorder_b.last();
        assert_eq!(seen.path_hash, PathHash::of(ACCESS_PATH));
        let body = compressible_response_body(MAX_REQUEST_PAYLOAD_BYTES);
        answer_pair_as_resource(
            &pair,
            &seen,
            oversize_response(seen.request_id, body, MAX_REQUEST_PAYLOAD_BYTES),
        )
        .await;
        let answered = Instant::now();
        let err = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();

        assert!(
            answered.elapsed() < SHORT_REQUEST_TIMEOUT,
            "the refusal is immediate, not a timeout"
        );
        assert_eq!(
            err,
            AccessError::Direct(RequestError::ResponseOversize {
                max: MAX_REQUEST_PAYLOAD_BYTES,
            })
        );
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B answers the access request with a resource whose bytes are no response
    /// frame at all. The reply reached node A, so this is not one of the peer-unreachable
    /// classes: the request fails directly as `Decode` naming the response frame, and the
    /// propagation node known to A is never posted to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_undecodable_access_reply_is_a_direct_failure_and_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node("request-access-undecodable-no-fallback").await;
        pair.introduce_b_to_a().await;
        pair.recorder_b.queue(Script::Hang);
        let request = access_request("acc-1", &["src/x.rs"], "");
        let before = pair.recorder_b.seen_count();

        let node_a = pair.node_a.clone();
        let desc = pair.responder.desc;
        let in_flight = tokio::spawn(async move {
            node_a
                .request_access_wire(&desc, &request, fallback_access_options())
                .await
        });
        wait_until("node B to hold the request", || {
            pair.recorder_b.seen_count() > before
        })
        .await;
        let seen = pair.recorder_b.last();
        assert_eq!(seen.path_hash, PathHash::of(ACCESS_PATH));
        // 0xc1 is the one byte msgpack never assigns, so no decoder reads a frame here.
        answer_pair_as_resource(&pair, &seen, vec![0xc1; 64]).await;
        let answered = Instant::now();
        let err = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();

        assert!(
            answered.elapsed() < SHORT_REQUEST_TIMEOUT,
            "the failure is immediate, not a timeout"
        );
        assert_eq!(
            err,
            AccessError::Direct(RequestError::Decode("response frame".to_string()))
        );
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// With no path to the peer and no propagation node heard, the request fails by name
    /// and points at the command that lists the nodes heard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_access_request_with_no_propagation_node_fails_by_name() {
        let started = started_runtime("request-access-no-node").await;
        let (_, ghost_desc) = ghost_destination();
        assert!(started.runtime.propagation_nodes().select().is_err());
        let request = access_request("acc-1", &["src/x.rs"], "");

        let err = started
            .runtime
            .request_access_wire(&ghost_desc, &request, fallback_access_options())
            .await
            .unwrap_err();

        assert_eq!(err, AccessError::NoPropagationNode);
        assert!(err.to_string().contains(".mesh people list"), "{err}");
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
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

    /// A `CardSource` of plain data, standing in for the slot behind a status provider.
    #[derive(Default)]
    struct FixtureSource {
        snapshot: Option<MeshSnapshot>,
        objective_override: Option<String>,
        display_name: Option<String>,
    }

    impl FixtureSource {
        /// Distinctive literals in every field the card carries, so a byte scan of a
        /// refusal can prove none of them left the node.
        fn secretive() -> Self {
            let mut snapshot = snapshot_fixture();
            snapshot.objective = Some("OBJ-SECRET-7".into());
            snapshot.repo = Some(RepoInfo {
                root: PathBuf::from("/home/u/REPO-SECRET-8"),
                branch: Some("main".into()),
            });
            Self {
                snapshot: Some(snapshot),
                objective_override: None,
                display_name: Some("Zed Quill".into()),
            }
        }

        /// Every text field at its cap once sanitised, so the card is as large as it gets.
        fn maximal() -> Self {
            let mut snapshot = snapshot_fixture();
            snapshot.objective = Some("o".repeat(OBJECTIVE_MAX_CHARS + 50));
            snapshot.state = TurnState::working_now();
            snapshot.repo = Some(RepoInfo {
                root: PathBuf::from("/r").join("r".repeat(REPO_NAME_MAX_CHARS + 50)),
                branch: Some("b".repeat(BRANCH_MAX_CHARS + 50)),
            });
            snapshot.todo.goal = "g".repeat(TODO_GOAL_MAX_CHARS + 50);
            snapshot.todo.add("one");
            Self {
                snapshot: Some(snapshot),
                objective_override: None,
                display_name: Some("n".repeat(DISPLAY_NAME_MAX_CHARS + 50)),
            }
        }

        /// The card the provider is expected to serve from this source as of `now`.
        fn card(&self, now: SystemTime) -> StatusCard {
            build_card(
                self.snapshot.as_ref(),
                self.objective_override.as_deref(),
                None,
                self.display_name.as_deref(),
                None,
                &[],
                now,
            )
        }
    }

    impl CardSource for FixtureSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            self.snapshot.clone().map(Arc::new)
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            self.objective_override.clone().map(Arc::new)
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            None
        }

        fn display_name(&self) -> Option<String> {
            self.display_name.clone()
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            None
        }

        fn shared_session(&self) -> Option<String> {
            None
        }

        fn caps(&self) -> Vec<String> {
            Vec::new()
        }
    }

    /// The real status provider behind a call counter, so a test can prove it never ran.
    struct CountingStatus {
        inner: StatusHandler,
        calls: AtomicUsize,
    }

    impl CountingStatus {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Handler for CountingStatus {
        async fn handle(&self, request: AdmittedRequest) -> Reply {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.handle(request).await
        }
    }

    /// Puts the real dispatcher over `list` in front of `responder`, serving `STATUS_PATH`
    /// from `source` through a counting wrapper.
    fn status_gate(
        responder: &Responder,
        source: &Arc<FixtureSource>,
        list: &TrustList,
        tag: &str,
    ) -> (Arc<CountingStatus>, TempDir) {
        let (trust, tmp) = list.open(tag);
        let dispatcher = Dispatcher::new(trust, Arc::new(LoggingKnockSink));
        let handler = Arc::new(CountingStatus {
            inner: StatusHandler::new(Arc::downgrade(source) as Weak<dyn CardSource>),
            calls: AtomicUsize::new(0),
        });
        assert!(
            dispatcher
                .register(STATUS_PATH, handler.clone())
                .unwrap()
                .is_none()
        );
        responder.adapter.set_handler(Arc::new(dispatcher));
        (handler, tmp)
    }

    /// The parts of a card that do not depend on when it was served.
    fn timeless(mut card: StatusCard) -> StatusCard {
        card.served_at_secs = 0;
        card.snapshot_age_secs = None;
        card
    }

    const CARD_SECRETS: [&str; 3] = ["Zed Quill", "OBJ-SECRET-7", "REPO-SECRET-8"];

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_is_never_served_to_unknown_or_untrusted_requesters() {
        let source = Arc::new(FixtureSource::secretive());
        let (responder, requester, desc) = pair(Arc::new(Recorder::default())).await;
        let identity = identity_hex(&requester);
        let destination = requester_destination_hex(&requester);

        let (handler, _tmp) = status_gate(
            &responder,
            &source,
            &TrustList::default().destination(&destination, &identity),
            "request-status-unidentified",
        );
        let mut events = requester.transport.out_link_events();
        let anonymous = open_link(&requester.transport, &desc, STATUS_PATH, link_deadline())
            .await
            .unwrap();
        let err = request_on(
            &requester,
            &anonymous,
            STATUS_PATH,
            Value::Nil,
            SHORT_REQUEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, timed_out(STATUS_PATH));
        assert_eq!(
            handler.calls(),
            0,
            "a link with no proven identity never reaches the provider"
        );
        assert!(
            response_payloads(&mut events).is_empty(),
            "an unidentified link hears nothing"
        );

        let (handler, _tmp) = status_gate(
            &responder,
            &source,
            &TrustList::default(),
            "request-status-unknown",
        );
        let mut events = requester.transport.out_link_events();
        let link = identified_link(&requester, &responder, &desc).await;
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
        assert_eq!(
            handler.calls(),
            0,
            "an unknown identity never reaches the provider"
        );
        assert!(
            response_payloads(&mut events).is_empty(),
            "an unknown identity hears nothing"
        );

        let (handler, _tmp) = status_gate(
            &responder,
            &source,
            &TrustList::default().block(&identity),
            "request-status-blocked",
        );
        let mut events = requester.transport.out_link_events();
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
        assert_eq!(
            handler.calls(),
            0,
            "a blocked identity never reaches the provider"
        );
        assert!(
            response_payloads(&mut events).is_empty(),
            "a blocked identity hears nothing"
        );

        let (handler, _tmp) = status_gate(
            &responder,
            &source,
            &TrustList::default().identity(&identity, false),
            "request-status-untrusted",
        );
        let mut events = requester.transport.out_link_events();
        let err = requester
            .request(&desc, STATUS_PATH, Value::Nil)
            .await
            .unwrap_err();
        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            handler.calls(),
            0,
            "an untrusted instance never reaches the provider"
        );
        let payloads = awaited_response_payloads(&mut events, 1).await;
        assert_eq!(payloads.len(), 1, "one refusal per request");
        let payload = &payloads[0];
        assert_eq!(&payload[payload.len() - 2..], &[0xcc, 0xf1]);
        for secret in CARD_SECRETS {
            assert!(!contains_bytes(payload, secret), "{secret} left the node");
        }

        let (handler, _tmp) = status_gate(
            &responder,
            &source,
            &TrustList::default().destination(&destination, &identity),
            "request-status-trusted",
        );
        let mut events = requester.transport.out_link_events();
        let now = SystemTime::now();
        let outcome = requester
            .request(&desc, STATUS_PATH, Value::Nil)
            .await
            .unwrap();
        assert_eq!(handler.calls(), 1);
        let card = StatusCard::from_value(&outcome).unwrap();
        assert_eq!(timeless(card.clone()), timeless(source.card(now)));
        assert_eq!(card.display_name.as_deref(), Some("Zed Quill"));
        assert_eq!(
            card.repo.as_ref().map(|repo| repo.name.as_str()),
            Some("REPO-SECRET-8")
        );
        assert!(card.served_at_secs > 0);
        let payloads = awaited_response_payloads(&mut events, 1).await;
        assert!(!payloads.is_empty(), "the served card crossed the wire");
        for payload in &payloads {
            assert!(
                !contains_bytes(payload, "/home/u"),
                "the repo path left the node inside a served card"
            );
        }
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversize_status_card_round_trips_as_a_resource() {
        let source = Arc::new(FixtureSource::maximal());
        let (responder, requester, desc) = pair(Arc::new(Recorder::default())).await;
        let list = TrustList::default().destination(
            &requester_destination_hex(&requester),
            &identity_hex(&requester),
        );
        let (handler, _tmp) = status_gate(&responder, &source, &list, "request-status-oversize");

        let now = SystemTime::now();
        let outcome = requester
            .request(&desc, STATUS_PATH, Value::Nil)
            .await
            .unwrap();
        assert_eq!(handler.calls(), 1);
        let card = StatusCard::from_value(&outcome).unwrap();
        assert_eq!(timeless(card.clone()), timeless(source.card(now)));
        assert_eq!(
            card.objective.as_ref().map(|text| text.chars().count()),
            Some(OBJECTIVE_MAX_CHARS)
        );

        let minimal = Arc::new(FixtureSource::default());
        let (handler, _tmp) = status_gate(&responder, &minimal, &list, "request-status-minimal");
        let outcome = requester
            .request(&desc, STATUS_PATH, Value::Nil)
            .await
            .unwrap();
        assert_eq!(handler.calls(), 1);
        let card = StatusCard::from_value(&outcome).unwrap();
        assert_eq!(
            timeless(card),
            timeless(build_card(None, None, None, None, None, &[], now))
        );
        requester.stop().await;
        responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_status_is_typed_and_never_store_and_forward() {
        let pair = NodePair::start("request-status-client").await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_destination = pair.node_a.destination_hash().await;
        let trusts_a = TrustList::default().destination(&a_destination, &a_identity);
        let source = Arc::new(FixtureSource {
            display_name: Some("Bea".into()),
            ..FixtureSource::secretive()
        });

        let (handler, _tmp) = status_gate(
            &pair.responder,
            &source,
            &trusts_a,
            "request-status-client-served",
        );
        let card = pair
            .node_a
            .request_status(Route::unasked(pair.responder.desc))
            .await
            .unwrap();
        assert_eq!(handler.calls(), 1);
        assert_eq!(card.display_name.as_deref(), Some("Bea"));
        assert_eq!(card.objective.as_deref(), Some("OBJ-SECRET-7"));
        // The card a peer last answered with is kept for completion, keyed by destination.
        let b_hex = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(pair.node_a.last_card(&b_hex), Some(card));
        assert_eq!(
            pair.node_a.last_card("0000000000000000000000000000dead"),
            None
        );

        let (handler, _tmp) = status_gate(
            &pair.responder,
            &source,
            &TrustList::default(),
            "request-status-client-stranger",
        );
        let err = pair
            .node_a
            .request_status_with(&pair.responder.desc, short_options())
            .await
            .unwrap_err();
        // Pins the decline's kind; keep it an exact comparison, not a matches!.
        assert_eq!(
            err,
            StatusError::Declined(pair.node_a.decline(DeclineKind::Silent, &b_hex))
        );
        assert_eq!(handler.calls(), 0);

        let (trust, _tmp) = trusts_a.open("request-status-client-placeholder");
        pair.responder
            .adapter
            .set_handler(Arc::new(Dispatcher::new(trust, Arc::new(LoggingKnockSink))));
        let err = pair
            .node_a
            .request_status(Route::unasked(pair.responder.desc))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            StatusError::NotServed(DispatchError::NoProvider {
                path: STATUS_PATH.to_string(),
            })
        );

        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        let err = pair
            .node_a
            .request_status(Route::unasked(pair.responder.desc))
            .await
            .unwrap_err();
        assert_eq!(err, StatusError::Transport(RequestError::NotRunning));
        pair.responder.stop().await;
    }

    /// Node A trusts node B and asks for its card; B has A's identity on its list but not
    /// this instance, so it answers `NoAccess`. A reads which side has not trusted whom,
    /// B by its announced name and A by the full hash B's owner would trust, and that a
    /// status request is never queued; the wire code appears nowhere in it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_refusal_by_a_peer_that_has_not_trusted_this_instance_names_both_sides() {
        let pair =
            NodePair::start_with("request-status-not-trusted-by-peer", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let source = Arc::new(FixtureSource {
            display_name: Some("Bea".into()),
            ..FixtureSource::secretive()
        });
        let (handler, _tmp) = status_gate(
            &pair.responder,
            &source,
            &TrustList::default().identity(&a_identity, false),
            "request-status-not-trusted-by-peer-gate",
        );

        let err = pair
            .node_a
            .request_status_with(&pair.responder.desc, short_options())
            .await
            .unwrap_err();

        assert_eq!(handler.calls(), 0);
        // Pins the decline's kind; keep it an exact comparison, not a matches!.
        assert_eq!(
            err,
            StatusError::Declined(PeerDecline::refused(
                &b_instance,
                Some(&unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )),
                a_instance.clone(),
            ))
        );
        let text = err.to_string();
        assert!(
            text.starts_with(&format!(
                "\"{}\" refused the request: it has not trusted this session ({a_instance}).",
                unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access trust session {a_instance}")),
            "{text}"
        );
        assert!(
            text.contains("(You do trust them.) A status request"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "A status request is answered live or not at all; nothing queues it for later."
            ),
            "{text}"
        );
        assert!(!text.contains("0xf1"), "{text}");
        assert_eq!(pair.node_a.last_card(&b_instance), None);
        pair.responder.stop().await;
    }

    /// The listing and fetch twin of the status refusal: node B has node A's identity on
    /// its list but not this instance, so its dispatcher answers `/list` and `/fetch` with
    /// `NoAccess` before any provider is asked. A reads the same refusal from both, naming
    /// B by its announced name and A by the full hash B's owner would trust; a transport
    /// error it is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_and_fetch_refusals_by_a_peer_that_has_not_trusted_this_instance_name_both_sides()
    {
        let pair =
            NodePair::start_with("request-files-not-trusted-by-peer", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .identity(&a_identity, false)
            .open("request-files-not-trusted-by-peer-gate");
        pair.responder
            .adapter
            .set_handler(Arc::new(Dispatcher::new(trust, Arc::new(LoggingKnockSink))));
        let b_who = unnamed_who(
            &pair.responder.desc.identity.address_hash.to_hex_string(),
            &b_instance,
        );
        let expected = PeerDecline::refused(&b_instance, Some(&b_who), a_instance.clone());

        let listed = pair
            .node_a
            .list_shares(Route::unasked(pair.responder.desc), Some("docs/"), None)
            .await
            .unwrap_err();
        let fetched = pair
            .node_a
            .fetch_file(Route::unasked(pair.responder.desc), "docs/a.md", None)
            .await
            .unwrap_err();

        for err in [listed, fetched] {
            // Pins the decline's kind; keep the exact payload comparison, not a matches!.
            let FileShareError::Declined(refusal) = &err else {
                panic!("a peer's refusal is not a transport failure: {err:?}");
            };
            assert_eq!(*refusal, expected);
            let text = err.to_string();
            assert!(
                text.starts_with(&format!(
                    "\"{b_who}\" refused the request: it has not trusted this session ({a_instance})."
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(".mesh access trust session {a_instance}")),
                "{text}"
            );
            assert!(!text.contains("0xf1"), "{text}");
            assert!(!text.contains("no access"), "{text}");
        }
        assert!(pair.node_a.last_listing(&b_instance).is_none());
        pair.responder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn installing_a_runtime_registers_the_status_provider() {
        let started = started_runtime("request-status-install").await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();

        assert!(
            started
                .runtime
                .dispatcher()
                .register(STATUS_PATH, Arc::new(Recorder::default()))
                .unwrap()
                .is_some(),
            "install must have put a provider where the placeholder was"
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// The production path end to end: node A serves `/status` through the dispatcher
    /// `start` installed, from the slot it was installed into, over a trust list that
    /// admits node B's instance.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slot_installed_runtime_serves_the_published_snapshot_with_the_override() {
        let b_identity = TransportIdentity::new_from_rand(OsRng);
        let b_identity_hash = b_identity.as_identity().address_hash;
        let pair = NodePair::start_with(
            "request-status-slot",
            |config| config.display_name = Some("Ada".into()),
            |responder| {
                let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
                TrustList::default().destination(
                    &b_destination.to_hex_string(),
                    &b_identity_hash.to_hex_string(),
                )
            },
        )
        .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.objective = Some("from the todo goal".into());
        snapshot.captured_at = SystemTime::now() - Duration::from_secs(5);
        slot.publish(snapshot);
        slot.set_objective_override(Some("from the override".into()));

        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.objective.as_deref(), Some("from the override"));
        assert_eq!(card.display_name.as_deref(), Some("Ada"));
        assert!(
            card.snapshot_age_secs.is_some_and(|age| age >= 5),
            "{:?} must be the age of the published snapshot",
            card.snapshot_age_secs
        );
        assert_eq!(card.state.code, STATE_IDLE);

        slot.set_objective_override(None);
        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.objective.as_deref(), Some("from the todo goal"));

        let with_body = pair.status_of_a(&b_identity, Value::from("ping")).await;
        assert_eq!(
            timeless(with_body),
            timeless(card),
            "the status provider ignores the request body"
        );

        assert!(slot.stop().await.unwrap());
        pair.responder.stop().await;
    }

    /// On the production path: node A started from a config with `mesh.about` serves a
    /// card whose `about` is that text through the one `display_text` sanitiser (trimmed,
    /// control sequences stripped) and advertises `fetch` in `caps`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_node_serves_its_configured_about_sanitised_and_advertises_fetch() {
        let b_identity = TransportIdentity::new_from_rand(OsRng);
        let b_identity_hash = b_identity.as_identity().address_hash;
        let pair = NodePair::start_with(
            "request-status-about",
            |config| {
                config.display_name = Some("Ada".into());
                config.about = Some("  Ask me about the \u{1b}[31mmesh\u{1b}[0m  ".into());
            },
            |responder| {
                let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
                TrustList::default().destination(
                    &b_destination.to_hex_string(),
                    &b_identity_hash.to_hex_string(),
                )
            },
        )
        .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        slot.publish(snapshot_fixture());

        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.display_name.as_deref(), Some("Ada"));
        assert_eq!(card.about.as_deref(), Some("Ask me about the mesh"));
        assert_eq!(card.caps, ["fetch"]);
        let Value::Map(entries) = card.to_value() else {
            panic!("a card is a map");
        };
        assert!(
            entries.iter().any(|(key, _)| key.as_str() == Some("caps")),
            "caps is on the wire"
        );
        assert!(
            entries.iter().any(|(key, _)| key.as_str() == Some("about")),
            "about is on the wire"
        );

        assert!(slot.stop().await.unwrap());
        pair.responder.stop().await;
    }

    /// On the production path: node A started with `mesh.person_name` and the default
    /// `share_session_name` serves both names cleaned. Before a snapshot the session name
    /// is read live; once one is published the card carries the name it was published
    /// with until the next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_node_serves_its_person_name_and_the_session_name_its_snapshot_carries() {
        let b_identity = TransportIdentity::new_from_rand(OsRng);
        let b_identity_hash = b_identity.as_identity().address_hash;
        let pair = NodePair::start_with(
            "request-status-names",
            |config| {
                config.person_name = Some("  Alexandra\u{1b}[1m  ".into());
            },
            |responder| {
                let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
                TrustList::default().destination(
                    &b_destination.to_hex_string(),
                    &b_identity_hash.to_hex_string(),
                )
            },
        )
        .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        slot.rename_session("first-name");

        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.session.as_deref(), Some("first-name"));
        assert_eq!(card.person_name.as_deref(), Some("Alexandra"));

        slot.publish(MeshSnapshot {
            session: CardSource::shared_session(slot.as_ref()),
            ..snapshot_fixture()
        });
        slot.rename_session("second-name");
        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(
            card.session.as_deref(),
            Some("first-name"),
            "the card is built from the snapshot, which still carries the name it was published with"
        );
        slot.publish(MeshSnapshot {
            session: CardSource::shared_session(slot.as_ref()),
            ..snapshot_fixture()
        });
        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.session.as_deref(), Some("second-name"));
        let Value::Map(entries) = card.to_value() else {
            panic!("a card is a map");
        };
        let keys: Vec<&str> = entries.iter().filter_map(|(key, _)| key.as_str()).collect();
        assert_eq!(&keys[..3], ["v", "session", "person_name"]);

        assert!(slot.stop().await.unwrap());
        pair.responder.stop().await;
    }

    /// `share_session_name: false` keeps the session name off the card and out of the
    /// snapshot; with no `mesh.person_name` there is no `person_name` either, whatever
    /// the display name is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_that_does_not_share_its_session_name_serves_neither_name() {
        let b_identity = TransportIdentity::new_from_rand(OsRng);
        let b_identity_hash = b_identity.as_identity().address_hash;
        let pair = NodePair::start_with(
            "request-status-no-names",
            |config| {
                config.share_session_name = false;
                config.display_name = Some("Ada".into());
            },
            |responder| {
                let b_destination = destination_address(&responder.origin().0, &b_identity_hash);
                TrustList::default().destination(
                    &b_destination.to_hex_string(),
                    &b_identity_hash.to_hex_string(),
                )
            },
        )
        .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(pair.node_a.clone()).unwrap();
        slot.rename_session("codename");
        assert_eq!(CardSource::shared_session(slot.as_ref()), None);

        let card = pair.status_of_a(&b_identity, Value::Nil).await;
        assert_eq!(card.display_name.as_deref(), Some("Ada"));
        assert_eq!((card.session, card.person_name), (None, None));

        assert!(slot.stop().await.unwrap());
        pair.responder.stop().await;
    }

    /// Node A's trust list with node B's own instance on it, which is what B's requests
    /// derive to when B asks as itself, and what A's sends to B check.
    pub(crate) fn trusting_b(responder: &Responder) -> TrustList {
        TrustList::default().destination(
            &responder.desc.address_hash.to_hex_string(),
            &responder.desc.identity.address_hash.to_hex_string(),
        )
    }

    /// An idle sink that keeps every line it is given.
    #[derive(Default)]
    pub(crate) struct RecordingIdle(Mutex<Vec<IdleNotify>>);

    impl IdleSink for RecordingIdle {
        fn push(&self, note: IdleNotify) -> Result<(), IdleNotify> {
            self.0.lock().push(note);
            Ok(())
        }

        fn request_sync(&self) {}
    }

    /// Node A installed into a slot with a recording idle sink in front of it.
    pub(crate) fn installed_slot(pair: &NodePair) -> (Arc<MeshSlot>, Arc<RecordingIdle>) {
        let slot = Arc::new(MeshSlot::default());
        let idle = Arc::new(RecordingIdle::default());
        slot.set_idle(idle.clone() as Arc<dyn IdleSink>);
        slot.install(pair.node_a.clone()).unwrap();
        (slot, idle)
    }

    /// `short_options` for the direct attempt and a short fallback window, as
    /// `fallback_knock_options` shortens a knock's.
    fn peer_send_options() -> PeerSendOptions {
        PeerSendOptions {
            request: short_options(),
            propagation: PropagationOptions {
                reject_window: Duration::from_millis(300),
                ..Default::default()
            },
            store_and_forward: true,
        }
    }

    /// Node B sends `message` to node A's `/message` as itself, naming its own instance.
    async fn b_sends_to_a(pair: &NodePair, message: &OutboundPeer) -> Result<Value, RequestError> {
        link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            MESSAGE_PATH,
            pair.responder
                .envelope(to_request_body(message, 1_700_000_000.5)),
            short_options(),
        )
        .await
    }

    fn only_peer(
        envelopes: &[crate::supervisor::mailbox::Envelope],
    ) -> &crate::mesh::message::PeerMessage {
        assert_eq!(envelopes.len(), 1, "exactly one envelope: {envelopes:?}");
        match &envelopes[0].payload {
            EnvelopePayload::Peer(message) => message,
            other => panic!("not a peer envelope: {other:?}"),
        }
    }

    /// The question `ask` opens with node B, filed as the asking tool files it: before
    /// the send, so a reply that beats the acknowledgement still matches.
    fn pending_for(ask: &OutboundPeer, responder: &Responder) -> PendingRecord {
        let now = SystemTime::now();
        PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: ask.id.clone(),
            peer_destination: responder.desc.address_hash.to_hex_string(),
            peer_identity: responder.desc.identity.address_hash.to_hex_string(),
            thread: ask.id.clone(),
            question: ask.content.clone(),
            sent_at: Rfc3339::at(now),
            timeout_at: Rfc3339::at(now + Duration::from_secs(30)),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
        }
    }

    /// The peer message the fake node was handed, read as `recipient` would read it off
    /// a fetch: decrypted with its key, checked against `sender`'s signature and decoded
    /// as the fetch path decodes it.
    fn stored_peer(bytes: &[u8], recipient: &TransportIdentity, sender: &Identity) -> PeerLxmf {
        let wire = stored_message(bytes, &to_core_private_identity(recipient));
        assert_eq!(wire.verify(&to_core_identity(sender)), Ok(true));
        decode_peer_lxmf(&InboundMessage {
            transient_id: [0u8; 32],
            message_id: [0u8; 32],
            source_identity_hash: sender.address_hash.to_hex_string(),
            source_delivery_hash: String::new(),
            timestamp: wire.payload.timestamp,
            title: wire.payload.title.map(|bytes| bytes.into_vec()),
            content: wire.payload.content.map(|bytes| bytes.into_vec()),
            fields: wire.payload.fields,
            raw_fields: None,
            stamp_value: None,
        })
    }

    /// Node B sends node A a message over a link. A's dispatcher admits B's instance, the
    /// slot's handler acknowledges by id, and the message lands in the slot's inbox with
    /// its routing recomputed from what B proved, a note for the model and one line for
    /// the person at the keyboard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_message_over_a_link_lands_in_the_installed_slots_inbox() {
        let pair = NodePair::start_with("request-peer-direct", |_| {}, trusting_b).await;
        let (slot, idle) = installed_slot(&pair);
        let message = OutboundPeer::new(
            PeerKind::Message,
            "hello from B",
            Some("Hi"),
            None,
            Some(serde_json::json!({ "k": "v" })),
        )
        .unwrap();

        let outcome = b_sends_to_a(&pair, &message).await.unwrap();

        assert!(is_received_reply(&outcome, &message.id), "{:?}", outcome);
        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        let received = only_peer(&envelopes);
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(received.source_identity, b_identity);
        assert_eq!(received.source_destination, b_instance);
        assert_eq!(
            received.source_destination,
            destination_address(
                &pair.responder.origin().0,
                &pair.responder.identity.as_identity().address_hash
            )
            .to_hex_string(),
            "the source instance is derived from the origin and the proven identity"
        );
        assert_eq!(received.destination, pair.node_a.current_destination_hash());
        assert_eq!(received.via, PeerVia::Direct);
        assert_eq!(received.kind, PeerKind::Message);
        assert_eq!(received.message_id, message.id);
        assert_eq!(received.title.as_deref(), Some("Hi"));
        assert_eq!(received.content, "hello from B");
        assert_eq!(received.fields, Some(serde_json::json!({ "k": "v" })));
        assert_eq!(received.timestamp, 1_700_000_000.5);
        assert_eq!(envelopes[0].from, b_instance);

        let notes = slot.take_model_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event(), "peer_message");
        assert_eq!(notes[0].id().unwrap(), format!("peer:{}", &b_instance[..8]));
        assert_eq!(notes[0].next_action(), "mesh__check_inbox");

        {
            let lines = idle.0.lock();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].source, Source::Message);
            assert_eq!(lines[0].origin, Origin::Peer(b_identity[..8].to_string()));
            assert_eq!(
                lines[0].text.plain(),
                format!(
                    "{} / {} says: hello from B",
                    &b_identity[..8],
                    &b_instance[..8]
                ),
                "nobody named B, so its user and session read as their short hashes"
            );
        }
        pair.stop_node_a().await;
    }

    /// Node A asks node B a question and files it; B answers with the reply the send tool
    /// would build, the question's id as `in_reply_to` and no thread of its own, so the
    /// slot answers the correlation, wakes the waiter and hands the answer over once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ask_is_answered_by_a_reply_that_resolves_the_correlation() {
        let pair = NodePair::start_with("request-peer-ask-reply", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, _idle) = installed_slot(&pair);
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let ask = OutboundPeer::new(PeerKind::Ask, "what is up", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&ask.id))));
        slot.correlations()
            .open(pending_for(&ask, &pair.responder))
            .unwrap();

        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &ask, peer_send_options())
            .await
            .unwrap();
        assert_eq!(
            sent,
            SendOutcome {
                id: ask.id.clone(),
                via: PeerVia::Direct,
                departed: None,
            }
        );
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
        assert!(slot.correlations().is_open(&ask.id));

        let reply =
            OutboundPeer::new(PeerKind::Reply, "all good here", None, Some(&ask.id), None).unwrap();
        assert_eq!(reply.kind, PeerKind::Reply);
        let outcome = b_sends_to_a(&pair, &reply).await.unwrap();
        assert!(is_received_reply(&outcome, &reply.id));

        let waited = slot
            .correlations()
            .wait(&ask.id, Duration::from_secs(5))
            .await;
        let WaitOutcome::Replied(answer) = waited else {
            panic!("the reply must answer the question: {waited:?}");
        };
        assert_eq!(answer.message_id, reply.id);
        assert_eq!(answer.in_reply_to.as_deref(), Some(ask.id.as_str()));
        assert_eq!(answer.content, "all good here");
        assert_eq!(answer.source_destination, b_instance);

        let (envelopes, _) = slot.peer_inbox().drain();
        assert_eq!(only_peer(&envelopes).message_id, reply.id);
        let notes = slot.take_model_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event(), "peer_reply");
        assert_eq!(notes[0].id().unwrap(), ask.id);
        assert_eq!(
            notes[0].next_action(),
            format!("mesh__collect --id {}", ask.id)
        );
        assert_eq!(
            slot.correlations()
                .take_answer(&ask.id)
                .map(|answer| answer.message_id),
            Some(reply.id.clone())
        );
        assert_eq!(
            slot.correlations().take_answer(&ask.id),
            None,
            "an answer is handed over once"
        );
        pair.stop_node_a().await;
    }

    /// Node A asks in thread `t-1`; node B answers with the reply the send tool would
    /// build, the question's id as `in_reply_to` and no thread of its own. B knows
    /// nothing of the ask beyond its id, so `inherit_reply_thread` finds no thread and
    /// the wire carries none.
    /// A files the answer under `t-1` from its own correlation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_naming_no_thread_lands_in_the_thread_the_ask_was_sent_in() {
        let pair = NodePair::start_with("request-peer-reply-thread", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, _idle) = installed_slot(&pair);
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let ask = OutboundPeer::new(PeerKind::Ask, "which thread", None, None, None)
            .unwrap()
            .with_thread(Some("t-1".into()))
            .unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&ask.id))));
        slot.correlations()
            .open(PendingRecord {
                thread: "t-1".into(),
                ..pending_for(&ask, &pair.responder)
            })
            .unwrap();
        pair.node_a
            .send_peer_with(&b_instance, &ask, peer_send_options())
            .await
            .unwrap();

        let reply = MeshSlot::default()
            .inherit_reply_thread(
                OutboundPeer::new(PeerKind::Reply, "this one", None, Some(&ask.id), None).unwrap(),
            )
            .unwrap();
        assert_eq!(reply.thread, None, "B knows no thread to put on the wire");
        let outcome = b_sends_to_a(&pair, &reply).await.unwrap();
        assert!(is_received_reply(&outcome, &reply.id));

        let waited = slot
            .correlations()
            .wait(&ask.id, Duration::from_secs(5))
            .await;
        let WaitOutcome::Replied(answer) = waited else {
            panic!("the reply must answer the question: {waited:?}");
        };
        assert_eq!(answer.thread(), "t-1");
        let (envelopes, _) = slot.peer_inbox().drain();
        assert_eq!(only_peer(&envelopes).thread.as_deref(), Some("t-1"));
        assert_eq!(
            slot.correlations()
                .take_answer(&ask.id)
                .and_then(|answer| answer.thread),
            Some("t-1".to_string())
        );
        pair.stop_node_a().await;
    }

    /// Node B sends node A a threaded message with an inline file. A's slot stages the
    /// bytes under its own instance's inbox, keyed by B's instance, and the inbox
    /// envelope carries the thread, the staged path and no dropped count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_threaded_message_with_an_inline_file_is_staged_under_the_installed_slots_inbox() {
        let pair = NodePair::start_with("request-peer-file-part", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let bytes = b"# notes\n".to_vec();
        let message = OutboundPeer::with_parts(
            PeerKind::Message,
            "see attached",
            None,
            None,
            None,
            vec![RawPart::File {
                name: "docs/notes.md".into(),
                size: bytes.len() as u64,
                sha256: Sha256::digest(&bytes).into(),
                bytes: Some(bytes.clone()),
                reference: None,
            }],
            &PartLimits::default(),
        )
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap();

        let outcome = b_sends_to_a(&pair, &message).await.unwrap();

        assert!(is_received_reply(&outcome, &message.id));
        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        let received = only_peer(&envelopes);
        assert_eq!(received.thread.as_deref(), Some("t-1"));
        assert_eq!(received.dropped_parts, 0);
        let [
            Part::File {
                name,
                size,
                sha256,
                staged: Some(staged),
                reference: None,
            },
        ] = received.parts.as_slice()
        else {
            panic!("one staged file part: {:?}", received.parts);
        };
        assert_eq!(name, "docs/notes.md");
        assert_eq!(*size, bytes.len() as u64);
        assert_eq!(*sha256, hex_lower(&Sha256::digest(&bytes)));
        let inbox_root = dunce::canonicalize(
            pair.node_a
                .cache_dir()
                .join("mesh")
                .join("inbox")
                .join(pair.node_a.current_instance_id()),
        )
        .unwrap();
        assert!(
            staged.starts_with(&inbox_root),
            "{staged:?} under {inbox_root:?}"
        );
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        assert!(
            staged.ends_with(
                PathBuf::from(b_instance.to_lowercase())
                    .join("docs")
                    .join("notes.md")
            ),
            "{staged:?}"
        );
        assert_eq!(fs::read(staged).unwrap(), bytes);
        pair.stop_node_a().await;
    }

    /// An envoy whose queue is always full, so every message offered to it comes back as
    /// a typed refusal and the slot tells the peer.
    struct BusyEnvoy;

    impl EnvoySink for BusyEnvoy {
        fn accept(&self, _job: EnvoyJob) -> Result<(), PeerRefusal> {
            Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy))
        }

        fn answer(&self, _id: &str, _text: &str) -> bool {
            false
        }

        fn holds(&self, _id: &str) -> bool {
            false
        }

        fn interrupt(&self) {}
    }

    /// Node A's envoy refuses node B's message, so A files it and sends B a reply that
    /// closes the message with the refusal: its thread, a `budget_exhausted` disposition
    /// and how long to wait, with the typed reason still in `fields`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_message_is_answered_with_a_budget_exhausted_disposition_and_retry_after() {
        let pair = NodePair::start_with("request-peer-refusal-reply", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, _idle) = installed_slot(&pair);
        slot.set_envoy(Arc::new(BusyEnvoy) as Arc<dyn EnvoySink>);
        let message = OutboundPeer::new(PeerKind::Message, "anyone free?", None, None, None)
            .unwrap()
            .with_thread(Some("t-1".into()))
            .unwrap();

        let outcome = b_sends_to_a(&pair, &message).await.unwrap();

        assert!(is_received_reply(&outcome, &message.id));
        wait_until("node A to send node B the refusal", || {
            pair.recorder_b.seen_on(MESSAGE_PATH).len() == 1
        })
        .await;
        pair.recorder_b
            .assert_only_a_card_fetch_besides(MESSAGE_PATH);
        let (_, body) = pair.recorder_b.seen_on(MESSAGE_PATH).remove(0);
        let reply = from_request_body(&body).unwrap();
        assert_eq!(reply.kind, PeerKind::Reply);
        assert_eq!(reply.in_reply_to.as_deref(), Some(message.id.as_str()));
        assert_eq!(reply.thread.as_deref(), Some("t-1"));
        assert_eq!(reply.disposition, Some(Disposition::BudgetExhausted));
        assert!(reply.retry_after.is_some_and(|secs| secs >= 1), "{reply:?}");
        let refusal = PeerRefusal::capacity(RefusalReason::EnvoyBusy);
        assert_eq!(reply.fields, Some(refusal.fields()));
        assert_eq!(reply.content, RefusalReason::EnvoyBusy.peer_text());
        let (envelopes, _) = slot.peer_inbox().drain();
        assert_eq!(only_peer(&envelopes).message_id, message.id);
        pair.stop_node_a().await;
    }

    /// Node B's identity as node A's limiter keys it.
    fn b_identity(pair: &NodePair) -> String {
        pair.responder.desc.identity.address_hash.to_hex_string()
    }

    /// A message refused on its link left no trace on node A: nothing in the inbox or
    /// the pending store, nothing counted against the sender's hour, nothing sent back
    /// beyond the code itself.
    fn nothing_filed(pair: &NodePair, slot: &MeshSlot) {
        assert_eq!(slot.peer_inbox().len(), 0);
        let pending = slot
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap();
        assert!(pending.is_empty(), "{pending:?}");
        assert_eq!(
            slot.limits()
                .window_of(&b_identity(pair), Instant::now())
                .unwrap()
                .messages,
            0,
            "a refused message is not counted"
        );
        assert_eq!(pair.recorder_b.seen_count(), 0, "no reply follows the code");
    }

    /// Node B already has a run with node A's envoy, so B's next message is refused on
    /// its link with the bare `Throttled` code before any acknowledgement: nothing is
    /// filed, nothing counted, no reply sent, and the person at the keyboard gets the
    /// one folded line. Once the run ends the same message is acknowledged and handed
    /// to the envoy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_message_from_an_identity_with_a_run_in_flight_is_refused_before_the_ack() {
        let pair = NodePair::start_with("request-peer-link-in-flight", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let held = slot
            .limits()
            .try_reserve(&b_identity(&pair), Instant::now())
            .unwrap();
        let message =
            OutboundPeer::new(PeerKind::Message, "still there?", None, None, None).unwrap();

        let refused = b_sends_to_a(&pair, &message).await.unwrap_err();

        assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
        assert!(envoy.job_ids().is_empty());
        nothing_filed(&pair, &slot);
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("peer_concurrency"), "{lines:?}");

        drop(held);
        let outcome = b_sends_to_a(&pair, &message).await.unwrap();
        assert!(is_received_reply(&outcome, &message.id));
        wait_until("the envoy to take the message", || {
            envoy.job_ids() == [message.id.clone()]
        })
        .await;
        assert_eq!(
            pair.recorder_b.seen_on(MESSAGE_PATH).len(),
            0,
            "no reply followed the refusal while the run was in flight"
        );
        pair.recorder_b
            .assert_only_a_card_fetch_besides(MESSAGE_PATH);
        pair.stop_node_a().await;
    }

    /// Node A's envoy queue is full, so node B's question is refused on its link with the
    /// bare `Throttled` code before any acknowledgement and nothing is filed; the envoy
    /// is never offered it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_message_is_refused_before_the_ack_while_the_envoy_queue_is_full() {
        let pair = NodePair::start_with("request-peer-link-queue-full", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        slot.set_envoy(Arc::new(FullEnvoy) as Arc<dyn EnvoySink>);
        let ask = OutboundPeer::new(PeerKind::Ask, "anyone free?", None, None, None).unwrap();

        let refused = b_sends_to_a(&pair, &ask).await.unwrap_err();

        assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
        sleep(Duration::from_millis(500)).await;
        nothing_filed(&pair, &slot);
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("envoy_busy"), "{lines:?}");
        pair.stop_node_a().await;
    }

    /// Node B has already spent its hour's token ceiling at node A, so B's next message
    /// is refused on its link with the bare `Throttled` code before any acknowledgement
    /// and nothing is filed; the overshoot reply belongs to the run that crossed the
    /// ceiling, not to a message that never ran.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_message_from_an_identity_whose_token_window_is_spent_is_refused_before_the_ack()
    {
        let pair = NodePair::start_with("request-peer-link-tokens-spent", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let ceiling = slot.limits().config().tokens_per_hour;
        slot.limits()
            .debit(&b_identity(&pair), ceiling, None, Instant::now());
        let message = OutboundPeer::new(PeerKind::Message, "one more", None, None, None).unwrap();

        let refused = b_sends_to_a(&pair, &message).await.unwrap_err();

        assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
        assert!(envoy.job_ids().is_empty());
        sleep(Duration::from_millis(500)).await;
        nothing_filed(&pair, &slot);
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("token_ceiling"), "{lines:?}");
        pair.stop_node_a().await;
    }

    /// The gates before the acknowledgement are for what the envoy would run. With node
    /// B's run in flight at node A, B's bulletin, its interim notice on a question (a
    /// message carrying `in_reply_to`) and its reply to a question A asked are all
    /// acknowledged and filed as ever; only the hourly count saw the first two, and the
    /// correlated reply not even that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_in_flight_does_not_refuse_bulletins_notices_or_correlated_replies_on_the_link() {
        let pair =
            NodePair::start_with("request-peer-link-not-for-envoy", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let identity = b_identity(&pair);
        let _held = slot
            .limits()
            .try_reserve(&identity, Instant::now())
            .unwrap();
        let ask = OutboundPeer::new(PeerKind::Ask, "what is up", None, None, None).unwrap();
        slot.correlations()
            .open(pending_for(&ask, &pair.responder))
            .unwrap();

        let bulletin =
            OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
        let notice = OutboundPeer::new(
            PeerKind::Message,
            "still thinking",
            None,
            Some("a-question-of-yours"),
            None,
        )
        .unwrap();
        let reply =
            OutboundPeer::new(PeerKind::Reply, "all good here", None, Some(&ask.id), None).unwrap();
        assert_eq!(reply.kind, PeerKind::Reply);
        for message in [&bulletin, &notice, &reply] {
            let outcome = b_sends_to_a(&pair, message).await.unwrap();
            assert!(
                is_received_reply(&outcome, &message.id),
                "{:?}: {:?}",
                message.kind,
                outcome
            );
        }
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert!(
            lines.iter().all(|line| !line.contains("refus")),
            "{lines:?}"
        );

        let question =
            OutboundPeer::new(PeerKind::Message, "and this one?", None, None, None).unwrap();
        assert_eq!(
            b_sends_to_a(&pair, &question).await.unwrap_err(),
            RequestError::Refused(RefusalCode::Throttled),
            "the same identity's own message is still gated"
        );

        assert!(envoy.job_ids().is_empty());
        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        let filed: Vec<&str> = envelopes
            .iter()
            .map(|envelope| match &envelope.payload {
                EnvelopePayload::Peer(message) => message.message_id.as_str(),
                other => panic!("not a peer envelope: {other:?}"),
            })
            .collect();
        assert_eq!(filed, [&bulletin.id, &notice.id, &reply.id]);
        assert_eq!(
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .messages,
            2,
            "the bulletin and the notice are counted, the correlated reply is not"
        );
        pair.stop_node_a().await;
    }

    /// The cost window gates a link message before the acknowledgement like the token
    /// window does. Node B has spent its hour's cost ceiling at node A, so
    /// B's next question is refused on its link with the bare `Throttled` code before any
    /// acknowledgement and nothing is filed or counted; a bulletin from the same identity,
    /// which no envoy would run, is still acknowledged and filed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_message_from_an_identity_whose_cost_window_is_spent_is_refused_before_the_ack()
    {
        let pair = NodePair::start_with(
            "request-peer-link-cost-spent",
            |config| config.peer_max_cost_usd_per_hour = 0.5,
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        assert_eq!(slot.limits().config().cost_usd_per_hour, 0.5);
        slot.limits()
            .debit(&b_identity(&pair), 1, Some(0.5), Instant::now());
        let ask = OutboundPeer::new(PeerKind::Ask, "how much?", None, None, None).unwrap();

        let refused = b_sends_to_a(&pair, &ask).await.unwrap_err();

        assert_eq!(refused, RequestError::Refused(RefusalCode::Throttled));
        assert!(envoy.job_ids().is_empty());
        sleep(Duration::from_millis(500)).await;
        nothing_filed(&pair, &slot);
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("cost_ceiling"), "{lines:?}");
        assert!(lines[0].contains("refused on its link"), "{lines:?}");

        let bulletin = OutboundPeer::new(PeerKind::Bulletin, "fyi", None, None, None).unwrap();
        let outcome = b_sends_to_a(&pair, &bulletin).await.unwrap();
        assert!(is_received_reply(&outcome, &bulletin.id));
        let (envelopes, _) = slot.peer_inbox().drain();
        assert_eq!(only_peer(&envelopes).message_id, bulletin.id);
        assert_eq!(
            slot.limits()
                .window_of(&b_identity(&pair), Instant::now())
                .unwrap()
                .messages,
            1,
            "the bulletin is counted, the refused question never was"
        );
        assert!(envoy.job_ids().is_empty());
        pair.stop_node_a().await;
    }

    /// The gates before the acknowledgement exist for what the envoy would run,
    /// so with no envoy attached a spent token window refuses nothing.
    /// Node B's question is acknowledged, filed for the human and counted against the
    /// hour like any message, and no refusal line is shown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_an_envoy_a_spent_token_window_refuses_nothing_on_the_link() {
        let pair =
            NodePair::start_with("request-peer-link-no-envoy-spent", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let identity = b_identity(&pair);
        let ceiling = slot.limits().config().tokens_per_hour;
        slot.limits()
            .debit(&identity, ceiling, None, Instant::now());
        assert!(
            slot.limits()
                .check_run_admissible(&identity, Instant::now())
                .is_err(),
            "the window really is spent"
        );
        let ask = OutboundPeer::new(PeerKind::Ask, "anyone there?", None, None, None).unwrap();

        let outcome = b_sends_to_a(&pair, &ask).await.unwrap();

        assert!(is_received_reply(&outcome, &ask.id), "{:?}", outcome);
        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        assert_eq!(only_peer(&envelopes).message_id, ask.id);
        assert_eq!(
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .messages,
            1
        );
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert!(
            lines.iter().all(|line| !line.contains("refus")),
            "{lines:?}"
        );
        pair.stop_node_a().await;
    }

    /// A full envoy queue gates only what the envoy would run. With node
    /// A's queue full, node B's bulletin and its interim notice are acknowledged, filed
    /// and counted; B's question is refused `Throttled` before the acknowledgement and
    /// never offered to the envoy; a message from B that is a correlated reply to A's own
    /// question is acknowledged and not counted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_envoy_queue_gates_only_what_the_envoy_would_run() {
        let pair =
            NodePair::start_with("request-peer-link-queue-full-kinds", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        slot.set_envoy(Arc::new(FullEnvoy) as Arc<dyn EnvoySink>);
        let identity = b_identity(&pair);
        let ours = OutboundPeer::new(PeerKind::Ask, "from A", None, None, None).unwrap();
        slot.correlations()
            .open(pending_for(&ours, &pair.responder))
            .unwrap();

        let bulletin =
            OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
        let notice = OutboundPeer::new(
            PeerKind::Message,
            "still thinking",
            None,
            Some("a-question-of-yours"),
            None,
        )
        .unwrap();
        let reply =
            OutboundPeer::new(PeerKind::Reply, "here you go", None, Some(&ours.id), None).unwrap();
        for message in [&bulletin, &notice, &reply] {
            let outcome = b_sends_to_a(&pair, message).await.unwrap();
            assert!(
                is_received_reply(&outcome, &message.id),
                "{:?}: {:?}",
                message.kind,
                outcome
            );
        }
        let question = OutboundPeer::new(PeerKind::Message, "and this?", None, None, None).unwrap();
        assert_eq!(
            b_sends_to_a(&pair, &question).await.unwrap_err(),
            RequestError::Refused(RefusalCode::Throttled)
        );

        let (envelopes, dropped) = slot.peer_inbox().drain();
        assert_eq!(dropped, 0);
        let filed: Vec<&str> = envelopes
            .iter()
            .map(|envelope| match &envelope.payload {
                EnvelopePayload::Peer(message) => message.message_id.as_str(),
                other => panic!("not a peer envelope: {other:?}"),
            })
            .collect();
        assert_eq!(filed, [&bulletin.id, &notice.id, &reply.id]);
        assert_eq!(
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .messages,
            2,
            "the bulletin and the notice are counted; the reply and the refused question are not"
        );
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        let refusals: Vec<&String> = lines.iter().filter(|line| line.contains("refus")).collect();
        assert_eq!(refusals.len(), 1, "{lines:?}");
        assert!(refusals[0].contains("envoy_busy"), "{lines:?}");
        pair.stop_node_a().await;
    }

    /// The gate before the acknowledgement counts the sender's runs against
    /// `peer_max_concurrent`, not against one. With node A allowing two
    /// runs per identity and one of node B's in flight, B's question is acknowledged and
    /// handed to the envoy; with two in flight the next is refused on its link with the
    /// bare `Throttled` code, nothing filed and nothing counted, and the keyboard hears
    /// one `peer_concurrency` line. Once a run ends, B is admitted again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_link_gate_admits_a_second_run_when_two_are_allowed() {
        let pair = NodePair::start_with(
            "request-peer-link-two-allowed",
            |config| config.peer_max_concurrent = 2,
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        assert_eq!(slot.limits().config().concurrency, 2);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let identity = b_identity(&pair);
        let first = slot
            .limits()
            .try_reserve(&identity, Instant::now())
            .unwrap();

        let ask = OutboundPeer::new(PeerKind::Ask, "room for one more?", None, None, None).unwrap();
        let outcome = b_sends_to_a(&pair, &ask).await.unwrap();
        assert!(
            is_received_reply(&outcome, &ask.id),
            "one run in flight under a cap of two is acknowledged: {:?}",
            outcome
        );
        wait_until("the envoy to take the question", || {
            envoy.job_ids() == [ask.id.clone()]
        })
        .await;
        let messages = || {
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .messages
        };
        assert_eq!(messages(), 1);

        let second = slot
            .limits()
            .try_reserve(&identity, Instant::now())
            .unwrap();
        let again = OutboundPeer::new(PeerKind::Ask, "and another?", None, None, None).unwrap();
        assert_eq!(
            b_sends_to_a(&pair, &again).await.unwrap_err(),
            RequestError::Refused(RefusalCode::Throttled),
            "two in flight under a cap of two is refused before the ack"
        );
        sleep(Duration::from_millis(500)).await;
        assert_eq!(
            envoy.job_ids(),
            std::slice::from_ref(&ask.id),
            "the envoy is not offered it"
        );
        assert_eq!(messages(), 1, "a refused message is not counted");
        assert_eq!(
            pair.recorder_b.seen_on(MESSAGE_PATH).len(),
            0,
            "no reply follows the code"
        );
        pair.recorder_b
            .assert_only_a_card_fetch_besides(MESSAGE_PATH);
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        let refusals: Vec<&String> = lines.iter().filter(|line| line.contains("refus")).collect();
        assert_eq!(refusals.len(), 1, "{lines:?}");
        assert!(refusals[0].contains("peer_concurrency"), "{lines:?}");
        assert!(refusals[0].contains("refused on its link"), "{lines:?}");

        drop(second);
        let outcome = b_sends_to_a(&pair, &again).await.unwrap();
        assert!(is_received_reply(&outcome, &again.id));
        assert_eq!(messages(), 2);
        drop(first);
        pair.stop_node_a().await;
    }

    /// `peer_max_concurrent: 0` lifts the concurrency gate before the ack.
    /// With three of node B's runs already in flight at node A, B's next question is
    /// acknowledged, handed to the envoy and counted, and no refusal line is folded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_link_gate_acknowledges_a_run_under_unlimited_concurrency() {
        let pair = NodePair::start_with(
            "request-peer-link-unlimited-concurrency",
            |config| config.peer_max_concurrent = 0,
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        assert_eq!(slot.limits().config().concurrency, 0);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let identity = b_identity(&pair);
        let held: Vec<_> = (0..3)
            .map(|_| {
                slot.limits()
                    .try_reserve(&identity, Instant::now())
                    .unwrap()
            })
            .collect();
        assert_eq!(
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .in_flight,
            3
        );

        let ask = OutboundPeer::new(PeerKind::Ask, "room for a fourth?", None, None, None).unwrap();
        let outcome = b_sends_to_a(&pair, &ask).await.unwrap();
        assert!(
            is_received_reply(&outcome, &ask.id),
            "three in flight under no cap is acknowledged: {:?}",
            outcome
        );
        wait_until("the envoy to take the question", || {
            envoy.job_ids() == [ask.id.clone()]
        })
        .await;
        assert_eq!(
            slot.limits()
                .window_of(&identity, Instant::now())
                .unwrap()
                .messages,
            1
        );
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert!(
            lines.iter().all(|line| !line.contains("refus")),
            "{lines:?}"
        );
        drop(held);
        pair.stop_node_a().await;
    }

    /// `peer_max_tokens_per_hour: 0` lifts the token gate before the ack. A
    /// window already charged far past any default ceiling still has B's message
    /// acknowledged and handed to the envoy, where the default refuses it with
    /// `token_ceiling` (`a_link_message_from_an_identity_whose_token_window_is_spent_is_refused_before_the_ack`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_link_gate_acknowledges_a_run_under_unlimited_tokens() {
        let pair = NodePair::start_with(
            "request-peer-link-unlimited-tokens",
            |config| config.peer_max_tokens_per_hour = 0,
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        assert_eq!(slot.limits().config().tokens_per_hour, 0);
        let envoy = RecordingEnvoy::new(true, false);
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        slot.limits()
            .debit(&b_identity(&pair), 10_000_000, None, Instant::now());
        let message = OutboundPeer::new(PeerKind::Message, "one more", None, None, None).unwrap();

        let outcome = b_sends_to_a(&pair, &message).await.unwrap();

        assert!(is_received_reply(&outcome, &message.id), "{:?}", outcome);
        wait_until("the envoy to take the message", || {
            envoy.job_ids() == [message.id.clone()]
        })
        .await;
        let lines: Vec<String> = idle.0.lock().iter().map(|note| note.text.plain()).collect();
        assert!(
            lines.iter().all(|line| !line.contains("token_ceiling")),
            "{lines:?}"
        );
        pair.stop_node_a().await;
    }

    /// Both timers at the cap `validate` allows (one year) carry a live
    /// request to its reply. Node A, configured at the cap, sends node B a message and
    /// asks for its status over real links: both complete, the deadlines node A handed
    /// its client are the one-year ones on both governed paths, and the link opened,
    /// identified and answered under them with no clock arithmetic giving out. The
    /// unit-level `timers_at_the_cap_still_make_a_deadline` only builds the `Deadline`;
    /// this drives it through `link_to` and `request_on_link`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timers_at_the_cap_carry_a_live_request_to_its_reply() {
        use crate::config::mesh_config::MAX_TIMEOUT_SECS;

        let pair = NodePair::start_with(
            "request-peer-timers-at-cap",
            |config| {
                config.request_timeout_secs = Some(MAX_TIMEOUT_SECS);
                config.link_timeout_secs = Some(MAX_TIMEOUT_SECS);
            },
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();

        pair.recorder_b.queue(Script::Acknowledge);
        let message =
            OutboundPeer::new(PeerKind::Message, "a year to answer", None, None, None).unwrap();
        let sent = pair.node_a.send_peer(&b_instance, &message).await.unwrap();
        assert_eq!(
            sent.via,
            PeerVia::Direct,
            "answered on the link, not stored"
        );
        assert_eq!(sent.id, message.id);

        let served = FixtureSource::secretive().card(SystemTime::now());
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(served.to_value())));
        let status = pair
            .node_a
            .request_status(Route::unasked(pair.responder.desc))
            .await
            .unwrap();
        assert_eq!(timeless(status), timeless(served));

        let year = RequestOptions {
            request_timeout: Duration::from_secs(MAX_TIMEOUT_SECS),
            link_timeout: Duration::from_secs(MAX_TIMEOUT_SECS),
            path_requested: false,
            foreground: false,
            first_contact: false,
        };
        assert_eq!(
            pair.node_a.requests_made(),
            vec![
                (MESSAGE_PATH.to_string(), year),
                (STATUS_PATH.to_string(), year)
            ],
            "both governed paths ran under the one-year deadlines"
        );
        assert_eq!(pair.recorder_b.seen_count(), 2);
        assert_eq!(
            pair.recorder_b.last().identity,
            Some(pair.a_desc.identity.address_hash),
            "the link identified node A before the request under the capped link deadline"
        );
        pair.stop_node_a().await;
    }

    /// Trust is checked before anything touches the wire: a destination node A has heard
    /// but does not trust, or has never heard at all, gets the same refusal and node B
    /// sees no request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_to_an_untrusted_destination_never_touches_the_wire() {
        let pair = NodePair::start_as_started("request-peer-untrusted-send").await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let message = OutboundPeer::new(PeerKind::Message, "hi", None, None, None).unwrap();

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap_err();
        assert_eq!(
            err,
            SendError::NotTrusted {
                destination: b_instance.clone(),
            }
        );
        assert!(
            err.to_string()
                .contains(&format!(".mesh access trust session {b_instance}")),
            "{err}"
        );

        let stranger = "5e".repeat(16);
        let err = pair
            .node_a
            .send_peer_with(&stranger, &message, peer_send_options())
            .await
            .unwrap_err();
        assert_eq!(
            err,
            SendError::NotTrusted {
                destination: stranger,
            }
        );
        assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
        pair.stop_node_a().await;
    }

    /// Node B has a path but never answers, so the direct attempt times out and node A
    /// stores the message with the propagation node: typed as a peer message, signed by
    /// A, decryptable by B alone, and naming A's origin so B recomputes A's instance.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_peer_message_is_stored_with_the_propagation_node_as_coyote_peer() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-fallback", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.recorder_b.queue(Script::Hang);
        let message = OutboundPeer::new(
            PeerKind::Message,
            "are you there",
            Some("ping"),
            None,
            Some(serde_json::json!({ "n": 1 })),
        )
        .unwrap();

        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::StoreAndForward,
                departed: None,
            }
        );
        let received = node.next_received().await;
        let stored = stored_peer(
            received.bytes(),
            &pair.responder.identity,
            &pair.a_desc.identity,
        );
        assert_eq!(
            stored,
            PeerLxmf::Peer(Box::new(LxmfPeer {
                name_hash: OriginName::of(&pair.a_desc.name).0,
                kind: PeerKind::Message,
                id: message.id.clone(),
                in_reply_to: None,
                title: Some("ping".to_string()),
                content: "are you there".to_string(),
                fields: Some(serde_json::json!({ "n": 1 })),
                thread: None,
                disposition: None,
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            }))
        );
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node A holds node B's description but its path to B has expired. B is still up,
    /// so the send's link asks the network once, B answers, and the message goes over the
    /// link: delivered directly, with nothing stored on the propagation node.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_whose_path_expired_is_asked_for_and_the_message_goes_direct() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-expired-direct", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        assert!(!transport.has_path(&b_hash).await);
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

        let asked = Instant::now();
        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();
        let waited = asked.elapsed();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::Direct,
                departed: None,
            }
        );
        assert!(
            waited < PATH_REQUEST_TIMEOUT,
            "B answered the path request: {waited:?}"
        );
        assert_eq!(pair.recorder_b.seen_count(), 1);
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// The same expired path with node B gone while node A and the propagation node stay
    /// up: the send's one path request goes unanswered, so the message is stored with the
    /// propagation node after one `PATH_REQUEST_TIMEOUT`, not at once, and the outcome
    /// says B has no route.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_whose_path_expired_and_who_is_gone_is_stored_after_one_path_request() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-expired-stored", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        let last_seen = pair.node_a.peers().get(&b_instance).unwrap().last_seen;
        pair.stop_b().await;
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();

        let asked = Instant::now();
        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();
        let waited = asked.elapsed();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::NoRoute { last_seen }),
            }
        );
        assert!(
            waited >= PATH_REQUEST_TIMEOUT
                && waited < PATH_REQUEST_TIMEOUT + Duration::from_secs(3),
            "the send waited {waited:?} before storing the message"
        );
        node.next_received().await;
        assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// The same expired path to a gone node B with no propagation node known: the send
    /// has nowhere to hold the message and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_whose_path_expired_and_who_is_gone_with_no_propagation_node_is_not_sent() {
        let pair = NodePair::start_with("request-peer-expired-no-node", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        pair.stop_b().await;
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap_err();

        assert_eq!(err, SendError::NoPropagationNode);
        assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
        pair.stop_node_a().await;
    }

    /// Node B said it was leaving and A's path to it has expired: node A tries no link to
    /// it, though B is still up and would answer, and waits for no path, since it still
    /// holds B's description. The message goes to the propagation node at once, and the
    /// outcome says B left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_that_said_it_left_is_not_tried_and_its_message_is_held_at_once() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-left-held", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        let left_at = SystemTime::now();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

        let asked = Instant::now();
        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();
        let waited = asked.elapsed();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::Left(left_at)),
            }
        );
        assert!(
            waited < PATH_REQUEST_TIMEOUT,
            "a held description is not waited on: {waited:?}"
        );
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        node.next_received().await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Drops A's path to B and asks the network for it again, so the path A then holds
    /// was heard after anything done before; B's mark, if any, is left in place.
    async fn path_to_b_heard_again(pair: &NodePair) {
        let b_hash = pair.responder.desc.address_hash;
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        assert!(
            transport
                .await_path(&b_hash, PATH_REQUEST_TIMEOUT, None)
                .await,
            "B answered A's path request"
        );
        assert!(
            pair.node_a
                .peers()
                .get(&b_hash.to_hex_string())
                .is_some_and(|row| row.left_at.is_some()),
            "a path response does not lift B's mark"
        );
    }

    /// Node B said it was leaving, and A still holds the path it heard before then: that
    /// path says nothing of whether B is still there, so no link is tried and nothing
    /// waits for one. The message goes to the propagation node at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_that_said_it_left_with_a_path_from_before_is_held_at_once() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-left-old-path", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let left_at = SystemTime::now();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        assert!(pair.node_a.path_known(&b_instance).await);
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

        let asked = Instant::now();
        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();
        let waited = asked.elapsed();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::Left(left_at)),
            }
        );
        assert!(waited < PATH_REQUEST_TIMEOUT, "{waited:?}");
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        node.next_received().await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B said it was leaving, but A has heard a path to it since: the message goes
    /// over the link and nothing reaches the propagation node. Delivering to B does not
    /// lift its mark; only a request from B does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_that_said_it_left_with_a_path_heard_since_is_reached_over_the_link() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-left-routed", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        path_to_b_heard_again(&pair).await;
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(
            sent,
            SendOutcome {
                id: message.id.clone(),
                via: PeerVia::Direct,
                departed: None,
            }
        );
        assert_eq!(pair.recorder_b.seen_count(), 1);
        assert!(
            pair.node_a
                .peers()
                .get(&b_instance)
                .is_some_and(|row| row.left_at.is_some()),
            "a delivery to B leaves its mark"
        );
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// The same peer with no path held and no propagation node known: nothing is tried
    /// and nothing is queued, and the sender gets the unreachable wording it gets for any
    /// peer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_that_said_it_left_with_no_propagation_node_reads_when_it_left() {
        let pair = NodePair::start_with("request-peer-left-no-node", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap_err();

        let who = pair
            .node_a
            .owner_namer()
            .who(pair.node_a.identity_at(&b_instance).as_deref(), &b_instance)
            .to_string();
        assert!(
            matches!(&err, SendError::LeftNoPropagationNode { who: named, .. } if *named == who),
            "{err:?}"
        );
        assert_eq!(err.class(), "no_propagation_node");
        let text = err.to_string();
        let age = text
            .strip_prefix(&format!("{who} left "))
            .and_then(|rest| rest.strip_suffix(" ago and no propagation node is known to hold the message, so it was not sent. It is delivered once a propagation node is heard or that session is back; .mesh people list shows both."))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            age.ends_with('s') && age[..age.len() - 1].parse::<u64>().is_ok(),
            "{text}"
        );
        assert!(!err.log_text().contains(&who), "{}", err.log_text());
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        pair.stop_node_a().await;
    }

    /// A bulletin is still tried over a link to a peer that said it left: its fan-out
    /// reports each recipient on its own row, so B, up and answering, gets it directly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bulletin_is_still_tried_over_a_link_to_a_peer_that_said_it_left() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-bulletin-left-direct", trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        let bulletin = OutboundPeer::new(PeerKind::Bulletin, "news", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&bulletin.id))));

        let sent = pair
            .node_a
            .send_peer_with(&b_instance, &bulletin, peer_send_options())
            .await
            .unwrap();

        assert_eq!(sent.via, PeerVia::Direct);
        assert_eq!(pair.recorder_b.seen_count(), 1);
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// An access request to a peer that said it left, with A's path to it expired, is not
    /// tried over a link either: it is stored with the propagation node at once and reads
    /// pending, saying B left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_to_a_peer_that_said_it_left_is_held_without_a_link() {
        let (pair, mut node) = pair_with_propagation_node("request-access-left-held").await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        let left_at = SystemTime::now();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let request = access_request("acc-left", &["src/x.rs"], "need it");

        let outcome = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-left".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::Left(left_at)),
            }
        );
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        node.next_received().await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// An access request to a peer that said it left, while A holds only the path it
    /// heard before then, is stored with the propagation node at once with no link tried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_to_a_peer_that_said_it_left_with_a_path_from_before_is_held() {
        let (pair, mut node) = pair_with_propagation_node("request-access-left-old-path").await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let left_at = SystemTime::now();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(left_at)),
            LeftMark::Marked
        );
        assert!(pair.node_a.path_known(&b_instance).await);
        let request = access_request("acc-left-old", &["src/x.rs"], "need it");

        let asked = Instant::now();
        let outcome = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap();
        let waited = asked.elapsed();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-left-old".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::Left(left_at)),
            }
        );
        assert!(waited < PATH_REQUEST_TIMEOUT, "{waited:?}");
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        node.next_received().await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// An access request to a peer that said it left, once A has heard a path to it
    /// since, goes over the link and reads the peer's own answer; nothing is stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_to_a_peer_that_said_it_left_with_a_path_heard_since_goes_over_the_link()
     {
        let (pair, mut node) = pair_with_propagation_node("request-access-left-routed").await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        path_to_b_heard_again(&pair).await;
        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("id", Value::from("acc-left-routed")),
            ("status", Value::from("pending")),
        ]))));
        let request = access_request("acc-left-routed", &["src/x.rs"], "need it");

        let outcome = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-left-routed".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::Direct,
                departed: None,
            }
        );
        assert_eq!(pair.recorder_b.seen_count(), 1);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// The same request with no path held and no propagation node known: no link is
    /// tried and nothing is queued; the requester gets the unreachable wording.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_to_a_peer_that_said_it_left_with_no_node_reads_unreachable() {
        let pair = NodePair::start("request-access-left-no-node").await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        assert_eq!(
            pair.node_a
                .peers()
                .mark_left(&b_instance, FarewellTime::Stamped(SystemTime::now())),
            LeftMark::Marked
        );
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let request = access_request("acc-left-none", &["src/x.rs"], "need it");

        let err = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap_err();

        assert_eq!(err, AccessError::NoPropagationNode);
        assert_eq!(pair.recorder_b.seen_count(), 0, "no link was tried to B");
        pair.stop_node_a().await;
    }

    /// An access request to a gone peer whose path expired is stored with the propagation
    /// node once no path comes back when asked for, and says B has no route.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_to_a_gone_peer_with_no_path_is_held_saying_it_has_no_route() {
        let (pair, mut node) = pair_with_propagation_node("request-access-no-route-held").await;
        pair.introduce_b_to_a().await;
        let b_hash = pair.responder.desc.address_hash;
        let b_instance = b_hash.to_hex_string();
        let last_seen = pair.node_a.peers().get(&b_instance).unwrap().last_seen;
        pair.stop_b().await;
        let transport = pair.node_a.transport_handle().await.unwrap();
        assert!(transport.expire_path(&b_hash).await, "A held a path to B");
        let request = access_request("acc-no-route", &["src/x.rs"], "need it");

        let outcome = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap();

        assert_eq!(
            outcome,
            AccessRequestOutcome {
                id: "acc-no-route".to_string(),
                status: AccessOutcome::Pending,
                via: PeerVia::StoreAndForward,
                departed: Some(Departure::NoRoute { last_seen }),
            }
        );
        node.next_received().await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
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
        assert_eq!(reason, format!("no known path to destination {ghost_hex}"));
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
        assert_eq!(reason, format!("no known path to destination {ghost_hex}"));
        assert!(
            waited < Duration::from_millis(500),
            "a spent deadline does not wait: {waited:?}"
        );
        assert_eq!(recorder.seen_count(), 0);
        requester.stop().await;
        responder.stop().await;
    }

    mod stalled_upload_fallback_tests {
        use super::*;

        /// What a request sent as a resource ends with when its upload never completes,
        /// as `a_request_whose_upload_never_completes_is_not_silence` stages it on a bare
        /// link. A live node's requests always fit one packet, so the tests here hand the
        /// node that error in place of the wire.
        fn stalled_upload(path: &str) -> RequestError {
            RequestError::RequestIncomplete {
                path: path.to_string(),
                after: SHORT_REQUEST_TIMEOUT,
            }
        }

        fn hello() -> OutboundPeer {
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap()
        }

        /// The peer never had the whole message, so storing it with the propagation node
        /// cannot deliver it twice: the send reads as store-and-forward, not the retry.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_message_whose_upload_stalled_is_stored_with_the_propagation_node() {
            let (pair, mut node) =
                pair_with_propagation_node_trusting("request-peer-stalled-upload", trusting_b)
                    .await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            let message = hello();
            pair.node_a.fail_next_request(stalled_upload("/message"));

            let sent = pair
                .node_a
                .send_peer_with(&b_instance, &message, peer_send_options())
                .await
                .unwrap();

            assert_eq!(
                sent,
                SendOutcome {
                    id: message.id.clone(),
                    via: PeerVia::StoreAndForward,
                    departed: None,
                }
            );
            let received = node.next_received().await;
            let stored = stored_peer(
                received.bytes(),
                &pair.responder.identity,
                &pair.a_desc.identity,
            );
            assert!(
                matches!(stored, PeerLxmf::Peer(ref peer) if peer.id == message.id),
                "{stored:?}"
            );
            assert_eq!(pair.recorder_b.seen_count(), 0, "nothing reached node B");
            node.nothing_else_received();
            pair.stop_node_a().await;
            node.stop().await;
        }

        /// The first link never came up and the retry's carried the message, unanswered:
        /// the send says it may have arrived, names the session and where a reply shows,
        /// and stores nothing with the propagation node, which would deliver it twice.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_message_sent_on_a_late_link_may_have_arrived_and_is_not_stored() {
            let (pair, mut node) =
                pair_with_propagation_node_trusting("request-peer-late-link", trusting_b).await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            pair.node_a
                .fail_next_request(RequestError::LateLinkUnanswered {
                    path: "/message".to_string(),
                    after: Duration::from_secs(30),
                });

            let err = pair
                .node_a
                .send_peer_with(&b_instance, &hello(), peer_send_options())
                .await
                .unwrap_err();

            let who = pair
                .node_a
                .owner_namer()
                .who(pair.node_a.identity_at(&b_instance).as_deref(), &b_instance)
                .to_string();
            assert_eq!(
                err,
                SendError::MayHaveArrived {
                    destination: b_instance.clone(),
                    who: who.clone(),
                    after: Duration::from_secs(30),
                }
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "Sent to {who} but no acknowledgement came within 30 s; it may have arrived - .mesh messaging inbox shows a reply"
                )
            );
            assert_eq!(err.class(), "may_have_arrived");
            assert!(
                err.log_text().contains(short(&b_instance)) && !err.log_text().contains(&who),
                "{}",
                err.log_text()
            );
            node.nothing_else_received();
            pair.stop_node_a().await;
            node.stop().await;
        }

        /// With no propagation node known, a stalled upload says nothing was queued
        /// rather than that the peer stayed silent.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_message_whose_upload_stalled_with_no_node_reports_no_propagation_node() {
            let pair =
                NodePair::start_with("request-peer-stalled-no-node", |_| {}, trusting_b).await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            pair.node_a.fail_next_request(stalled_upload("/message"));

            let err = pair
                .node_a
                .send_peer_with(&b_instance, &hello(), peer_send_options())
                .await
                .unwrap_err();

            assert_eq!(err, SendError::NoPropagationNode);
            pair.stop_node_a().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_access_request_whose_upload_stalled_is_stored_with_the_propagation_node() {
            let (pair, mut node) =
                pair_with_propagation_node("request-access-stalled-upload").await;
            let (ghost, ghost_desc) = ghost_destination();
            let request = access_request("acc-1", &["src/x.rs"], "need the struct");
            pair.node_a.fail_next_request(stalled_upload("/access"));

            let outcome = pair
                .node_a
                .request_access_wire(&ghost_desc, &request, fallback_access_options())
                .await
                .unwrap();

            assert_eq!(
                outcome,
                AccessRequestOutcome {
                    id: "acc-1".to_string(),
                    status: AccessOutcome::Pending,
                    via: PeerVia::StoreAndForward,
                    departed: None,
                }
            );
            let received = node.next_received().await;
            let stored = stored_access(received.bytes(), &ghost, &pair.a_desc.identity);
            assert!(
                matches!(stored, AccessMessage::Access { request: ref got, .. } if *got == request),
                "{stored:?}"
            );
            node.nothing_else_received();
            pair.stop_node_a().await;
            node.stop().await;
        }

        /// A knock the peer never had whole drew no answer, as a silent link does, so it
        /// is stored as unanswered rather than read as the peer being out of reach.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_knock_whose_upload_stalled_is_stored_as_unanswered() {
            let (pair, mut node) = pair_with_propagation_node("request-knock-stalled-upload").await;
            let (ghost, ghost_desc) = ghost_destination();
            pair.node_a.fail_next_request(stalled_upload("/knock"));

            let outcome = pair
                .node_a
                .knock_with(
                    &ghost_desc,
                    &KnockIntro::new("anyone home").unwrap(),
                    fallback_knock_options(),
                )
                .await
                .unwrap();

            assert_eq!(
                outcome,
                KnockOutcome {
                    via: KnockVia::StoreAndForward,
                    fallback: Some(KnockFallback::Unanswered),
                }
            );
            let received = node.next_received().await;
            let knock = stored_knock(received.bytes(), &ghost, &pair.a_desc.identity);
            assert!(
                matches!(knock, KnockMessage::Knock { intro: Some(ref intro), .. } if intro == "anyone home"),
                "{knock:?}"
            );
            node.nothing_else_received();
            pair.stop_node_a().await;
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_knock_whose_upload_stalled_with_no_node_is_unanswered() {
            let pair = NodePair::start("request-knock-stalled-no-node").await;
            let (_, ghost_desc) = ghost_destination();
            pair.node_a.fail_next_request(stalled_upload("/knock"));

            let err = pair
                .node_a
                .knock_with(
                    &ghost_desc,
                    &KnockIntro::new("anyone home").unwrap(),
                    fallback_knock_options(),
                )
                .await
                .unwrap_err();

            assert_eq!(
                err,
                KnockError::Unanswered {
                    who: pair
                        .node_a
                        .who_at(&ghost_desc.address_hash.to_hex_string())
                        .to_string(),
                }
            );
            pair.stop_node_a().await;
        }
    }

    /// Node B answers the message with a response frame one byte over the path cap, sent
    /// as a Resource. The library refuses the advertisement, so the send fails as
    /// `ResponseOversize` naming the cap; the exchange reached the peer, so it is
    /// a direct failure with nothing stored, and the propagation node known to A is never
    /// posted to.
    ///
    /// The over-cap reply is the only way to reach a direct failure from this surface. A
    /// request from a live node never travels as a Resource: nodes join at the TCP client
    /// default MTU, so the link MDU is far above every per-field cap on a message. And a
    /// packet-form request over the responder's cap is dropped by the library without an
    /// answer, which times out and does fall back. So a rejected request advertisement
    /// cannot be pinned here; the over-cap reply pins the same class.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_oversize_peer_message_reply_is_a_direct_failure_and_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-oversize-no-fallback", trusting_b)
                .await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.recorder_b.queue(Script::Hang);
        let message = OutboundPeer::new(
            PeerKind::Message,
            "are you there",
            Some("ping"),
            None,
            Some(serde_json::json!({ "n": 1 })),
        )
        .unwrap();
        let before = pair.recorder_b.seen_count();

        let node_a = pair.node_a.clone();
        let in_flight = tokio::spawn(async move {
            node_a
                .send_peer_with(&b_instance, &message, peer_send_options())
                .await
        });
        wait_until("node B to hold the request", || {
            pair.recorder_b.seen_count() > before
        })
        .await;
        let seen = pair.recorder_b.last();
        let body = compressible_response_body(MAX_REQUEST_PAYLOAD_BYTES);
        answer_pair_as_resource(
            &pair,
            &seen,
            oversize_response(seen.request_id, body, MAX_REQUEST_PAYLOAD_BYTES),
        )
        .await;
        let answered = Instant::now();
        let err = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();

        assert!(
            answered.elapsed() < SHORT_REQUEST_TIMEOUT,
            "the refusal is immediate, not a timeout"
        );
        assert_eq!(
            err,
            SendError::Direct(RequestError::ResponseOversize {
                max: MAX_REQUEST_PAYLOAD_BYTES,
            })
        );
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B offers the reply as a resource and cancels it straight after, both while
    /// node A's interface manager is held, so A reads the advertisement and the cancel
    /// back to back once the hold lifts: it takes the reply on, then sees it fail. A live
    /// node's link MDU is wide enough that a reply under the cap crosses in one part, so
    /// there is no mid-transfer moment to cancel in; this ordering is the one way a reply
    /// resource fails on a node after it was accepted. Returns the instant the hold lifted.
    async fn answer_pair_as_resource_then_cancel(
        pair: &NodePair,
        seen: &Seen,
        bytes: Vec<u8>,
    ) -> Instant {
        let transport = pair.node_a.transport().await.unwrap();
        let manager = transport.iface_manager();
        let held = manager.lock().await;
        let hash = pair
            .responder
            .transport
            .send_response_resource(
                &seen.link_id,
                seen.request_id.to_bytes().to_vec(),
                bytes,
                None,
            )
            .await
            .unwrap();
        let cancelled = pair
            .responder
            .transport
            .cancel_resource(&seen.link_id, hash)
            .await
            .unwrap();
        assert!(cancelled, "the reply was still being sent");
        let lifted = Instant::now();
        drop(held);
        lifted
    }

    /// Node B offers the message's reply as a resource and gives it up before node A has
    /// it, which is how a peer that goes away mid-answer looks from A. The failed transfer
    /// is a link failure, one of the three classes that mean the peer may not have heard,
    /// so the send falls back: the message is stored with the propagation node, the
    /// sender hears `StoreAndForward`, and it hears it when the transfer fails rather
    /// than when the direct budget runs out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_resource_that_fails_mid_transfer_stores_the_message_with_the_propagation_node()
    {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-reply-failed-fallback", trusting_b)
                .await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.recorder_b.queue(Script::Hang);
        let message = OutboundPeer::new(
            PeerKind::Message,
            "are you there",
            Some("ping"),
            None,
            Some(serde_json::json!({ "n": 1 })),
        )
        .unwrap();
        let expected_id = message.id.clone();
        let options = PeerSendOptions {
            request: RequestOptions {
                request_timeout: TRANSFER_REQUEST_TIMEOUT,
                ..RequestOptions::default()
            },
            propagation: PropagationOptions {
                reject_window: Duration::from_millis(300),
                ..Default::default()
            },
            store_and_forward: true,
        };
        let before = pair.recorder_b.seen_count();

        let node_a = pair.node_a.clone();
        let in_flight =
            tokio::spawn(
                async move { node_a.send_peer_with(&b_instance, &message, options).await },
            );
        wait_until("node B to hold the request", || {
            pair.recorder_b.seen_count() > before
        })
        .await;
        let seen = pair.recorder_b.last();
        let mut random = vec![0u8; MAX_REQUEST_PAYLOAD_BYTES / 2];
        RngCore::fill_bytes(&mut OsRng, &mut random);
        let bytes = ResponseFrame::new(seen.request_id, Value::Binary(random)).encode();
        assert!(bytes.len() <= MAX_REQUEST_PAYLOAD_BYTES);
        let cancelling = answer_pair_as_resource_then_cancel(&pair, &seen, bytes).await;
        let sent = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let settled_in = cancelling.elapsed();
        assert_eq!(
            sent,
            SendOutcome {
                id: expected_id.clone(),
                via: PeerVia::StoreAndForward,
                departed: None,
            }
        );
        assert!(
            settled_in < TRANSFER_REQUEST_TIMEOUT / 2,
            "the send waited out its direct budget instead of the failed transfer: {settled_in:?}"
        );
        let received = node.next_received().await;
        let stored = stored_peer(
            received.bytes(),
            &pair.responder.identity,
            &pair.a_desc.identity,
        );
        match stored {
            PeerLxmf::Peer(peer) => {
                assert_eq!(peer.kind, PeerKind::Message);
                assert_eq!(peer.id, expected_id);
                assert_eq!(peer.content, "are you there");
            }
            other => panic!("the node stored something other than the message: {other:?}"),
        }
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B answers the message with a resource whose bytes are no response frame at
    /// all. The reply reached node A, so this is not one of the peer-unreachable classes:
    /// the send fails directly as `Decode` naming the response frame, and the
    /// propagation node known to A is never posted to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_undecodable_peer_message_reply_is_a_direct_failure_and_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-undecodable-no-fallback", trusting_b)
                .await;
        pair.introduce_b_to_a().await;
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        pair.recorder_b.queue(Script::Hang);
        let message =
            OutboundPeer::new(PeerKind::Message, "are you there", None, None, None).unwrap();
        let before = pair.recorder_b.seen_count();

        let node_a = pair.node_a.clone();
        let in_flight = tokio::spawn(async move {
            node_a
                .send_peer_with(&b_instance, &message, peer_send_options())
                .await
        });
        wait_until("node B to hold the request", || {
            pair.recorder_b.seen_count() > before
        })
        .await;
        let seen = pair.recorder_b.last();
        // 0xc1 is the one byte msgpack never assigns, so no decoder reads a frame here.
        answer_pair_as_resource(&pair, &seen, vec![0xc1; 64]).await;
        let answered = Instant::now();
        let err = timeout(INTEROP_TIMEOUT, in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();

        assert!(
            answered.elapsed() < SHORT_REQUEST_TIMEOUT,
            "the failure is immediate, not a timeout"
        );
        assert_eq!(
            err,
            SendError::Direct(RequestError::Decode("response frame".to_string()))
        );
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// Node B's dispatcher knows node A's identity but trusts none of its instances, so
    /// the message is refused over the link; a refusal is the peer saying no, and nothing
    /// is stored behind its back even with a propagation node known. The refused request
    /// is itself A's knock on B, surfaced there without an intro. A reads which side has
    /// not trusted whom, by B's announced name and A's own full hash, never the wire code.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_peer_message_is_never_stored() {
        let (pair, mut node) =
            pair_with_propagation_node_trusting("request-peer-refused", trusting_b).await;
        pair.introduce_b_to_a().await;
        let a_identity = pair.a_desc.identity.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        let surface = Arc::new(RecordingSurface::default());
        let rig = knock_rig(
            &pair.responder,
            &TrustList::default().identity(&a_identity, false),
            "request-peer-refused-gate",
            Arc::downgrade(&surface) as Weak<dyn KnockSurface>,
        );
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let message = OutboundPeer::new(PeerKind::Message, "let me in", None, None, None).unwrap();

        let err = pair
            .node_a
            .send_peer_with(&b_instance, &message, peer_send_options())
            .await
            .unwrap_err();

        // Pins the decline's kind; keep it an exact comparison, not a matches!.
        assert_eq!(
            err,
            SendError::Declined(PeerDecline::refused(
                &b_instance,
                Some(&unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )),
                a_instance.clone(),
            ))
        );
        let text = err.to_string();
        assert!(
            text.starts_with(&format!(
                "\"{}\" refused the request: it has not trusted this session ({a_instance}).",
                unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access trust session {a_instance}")),
            "{text}"
        );
        assert!(text.ends_with("(You do trust them.)"), "{text}");
        assert!(!text.contains("0xf1"), "{text}");
        assert!(!text.contains("no access"), "{text}");
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        wait_until("node B to surface the refused request as a knock", || {
            surface.count() == 1
        })
        .await;
        let (source, origin, text) = surface.only();
        assert_eq!(source, Source::Knock);
        assert_eq!(origin, Origin::Peer(a_identity[..8].to_string()));
        assert!(
            !text.contains("let me in"),
            "the message body never reaches the knock gate: {text}"
        );
        rig.cancel.cancel();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A broadcast goes to every trusted peer node A has a path to. Node B acknowledges;
    /// node C has a path but never answers and no propagation node is known, so its
    /// report says unreachable while B's says delivered. Once C is on record as speaking
    /// another protocol, a second broadcast reports it refused without asking it again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broadcast_reaches_the_reachable_peer_and_reports_no_answer_from_the_silent_one() {
        let recorder_c = Arc::new(Recorder::default());
        let responder_c =
            Responder::listen(recorder_c.clone(), TcpServer::DEFAULT_CLIENT_MTU).await;
        let c_port = responder_c.port;
        let c_instance = responder_c.desc.address_hash.to_hex_string();
        let c_identity = responder_c.desc.identity.address_hash.to_hex_string();
        let pair = NodePair::start_via_relay("request-peer-broadcast", &[c_port], |responder| {
            trusting_b(responder).destination(&c_instance, &c_identity)
        })
        .await;
        pair.introduce_b_to_a().await;
        let c_app_data = AnnounceAppData {
            version: 1,
            display_name: Some("Cy".to_string()),
        }
        .encode()
        .unwrap();
        // Heard already in A's run, as `introduce_b_to_a` has B, so its announce starts no
        // background card fetch.
        pair.node_a.card_cadence().note_heard(&c_instance);
        responder_c.announce(Some(&c_app_data)).await;
        let peers = pair.node_a.peers();
        wait_until("node A to file node C as a peer", || {
            peers
                .snapshot()
                .iter()
                .any(|peer| peer.destination_hash == c_instance)
        })
        .await;
        assert!(
            pair.node_a
                .propagation_nodes()
                .select_for_posting()
                .is_err()
        );
        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let message = OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));
        recorder_c.queue(Script::Hang);

        let outcome = pair
            .node_a
            .broadcast_with(&message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(outcome.id, message.id);
        assert_eq!(outcome.recipients.len(), 2, "{:?}", outcome.recipients);
        let report = |instance: &str| {
            outcome
                .recipients
                .iter()
                .find(|report| report.destination == instance)
                .unwrap_or_else(|| panic!("no report for {instance}: {:?}", outcome.recipients))
        };
        let b_report = report(&b_instance);
        assert_eq!(b_report.outcome, RecipientOutcome::Delivered);
        assert_eq!(b_report.display_name.as_deref(), Some("Bea"));
        let c_report = report(&c_instance);
        // Pins the variant-to-kind pairing; keep it an exact comparison, not a matches!.
        assert_eq!(
            c_report.outcome,
            RecipientOutcome::NoAnswer(pair.node_a.decline(DeclineKind::Silent, &c_instance))
        );
        assert_eq!(c_report.display_name.as_deref(), Some("Cy"));
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
        assert_eq!(
            recorder_c.seen_count(),
            1,
            "C heard the request it never answered"
        );

        peers.mark_incompatible(&c_instance, 2);
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(received_reply(&message.id))));
        let outcome = pair
            .node_a
            .broadcast_with(&message, peer_send_options())
            .await
            .unwrap();

        assert_eq!(outcome.recipients.len(), 2, "{:?}", outcome.recipients);
        let report = |instance: &str| {
            outcome
                .recipients
                .iter()
                .find(|report| report.destination == instance)
                .unwrap_or_else(|| panic!("no report for {instance}: {:?}", outcome.recipients))
        };
        assert_eq!(report(&b_instance).outcome, RecipientOutcome::Delivered);
        let RecipientOutcome::Refused { reason } = &report(&c_instance).outcome else {
            panic!("C was not refused: {:?}", report(&c_instance).outcome);
        };
        assert!(reason.contains("1..=1"), "{reason}");
        assert_eq!(
            recorder_c.seen_count(),
            1,
            "the gate refused C before any link was opened"
        );
        pair.stop_node_a().await;
        responder_c.stop().await;
    }

    mod broadcast_throttle_tests {
        use super::*;

        /// A peer answering `Throttled` reads the same in a broadcast as in a single send:
        /// its own row carrying the single send's sentence, counted throttled and never
        /// refused or unreachable.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_throttled_peer_is_its_own_broadcast_row_as_in_a_single_send() {
            let pair =
                NodePair::start_with("request-broadcast-throttled", |_| {}, trusting_b).await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            let message =
                OutboundPeer::new(PeerKind::Bulletin, "all hands", None, None, None).unwrap();
            pair.recorder_b
                .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));
            let single = pair
                .node_a
                .send_peer_with(&b_instance, &message, peer_send_options())
                .await
                .unwrap_err();
            assert!(matches!(single, SendError::Throttled { .. }), "{single:?}");
            pair.recorder_b
                .queue(Script::Reply(Reply::Code(RefusalCode::Throttled)));

            let outcome = pair
                .node_a
                .broadcast_with(&message, peer_send_options())
                .await
                .unwrap();

            assert_eq!(outcome.recipients.len(), 1, "{:?}", outcome.recipients);
            assert_eq!(
                outcome.recipients[0].outcome,
                RecipientOutcome::Throttled {
                    reason: single.to_string()
                }
            );
            let tally = outcome.tally();
            assert_eq!(
                (tally.throttled, tally.refused, tally.unreachable),
                (1, 0, 0)
            );
            pair.stop_node_a().await;
        }
    }

    /// An envoy that takes everything and counts what it was offered.
    #[derive(Default)]
    struct CountingEnvoy(AtomicUsize);

    impl EnvoySink for CountingEnvoy {
        fn accept(&self, _job: EnvoyJob) -> Result<(), PeerRefusal> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn answer(&self, _id: &str, _text: &str) -> bool {
            false
        }

        fn holds(&self, _id: &str) -> bool {
            false
        }

        fn interrupt(&self) {}
    }

    /// Node A's global share list allows `docs/**`, and its slot publishes a fresh
    /// workspace as the share root with `docs/` empty and `src/x.rs` outside every allow.
    pub(crate) fn share_docs_from_a(pair: &NodePair, slot: &MeshSlot, tag: &str) -> TempDir {
        let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
        fs::create_dir_all(shares.parent().unwrap()).unwrap();
        fs::write(shares, "version: 1\nallow:\n- pattern: 'docs/**'\n").unwrap();
        let workspace = TempDir::new(tag);
        fs::create_dir_all(workspace.path.join("docs")).unwrap();
        fs::create_dir_all(workspace.path.join("src")).unwrap();
        fs::write(workspace.path.join("src").join("x.rs"), b"fn main() {}\n").unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = workspace.path.clone();
        slot.publish(snapshot);
        workspace
    }

    pub(crate) fn fetch_body(path: &str, if_sha256: Option<[u8; 32]>) -> Value {
        map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("path", Value::from(path)),
            (
                "if_sha256",
                if_sha256.map_or(Value::Nil, |hash| Value::Binary(hash.to_vec())),
            ),
        ])
    }

    pub(crate) fn wire_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        value
            .as_map()
            .unwrap()
            .iter()
            .find(|(name, _)| name.as_str() == Some(key))
            .map(|(_, value)| value)
    }

    pub(crate) fn wire_status(value: &Value) -> &str {
        wire_field(value, "status").and_then(Value::as_str).unwrap()
    }

    /// Node B asks node A's `path` as itself.
    async fn b_asks_a(pair: &NodePair, path: &str, body: Value, options: RequestOptions) -> Value {
        pair.b_asks_a(path, body, options).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_list_and_fetch_cycle_over_a_live_pair_never_calls_the_envoy() {
        let pair = NodePair::start_with("request-fetch-cycle", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let envoy = Arc::new(CountingEnvoy::default());
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let sink = RecordingHookSink::attach(pair.node_a.hooks());
        let workspace = share_docs_from_a(&pair, &slot, "request-fetch-cycle-root");
        let bytes = b"# a\n".to_vec();
        fs::write(workspace.path.join("docs").join("a.md"), &bytes).unwrap();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();

        let listed = b_asks_a(
            &pair,
            LIST_PATH,
            map(vec![("v", Value::from(PEER_WIRE_VERSION))]),
            short_options(),
        )
        .await;
        let paths: Vec<&str> = wire_field(&listed, "entries")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|entry| wire_field(entry, "path").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(paths, ["docs/a.md"]);

        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/a.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok");
        assert_eq!(
            wire_field(&served, "sha256"),
            Some(&Value::Binary(digest.to_vec()))
        );
        assert_eq!(wire_field(&served, "bytes"), Some(&Value::Binary(bytes)));

        let unchanged = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/a.md", Some(digest)),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&unchanged), "not_modified");

        let missing = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/missing.md", None),
            short_options(),
        )
        .await;
        let unshared = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/x.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&missing), "not_shared");
        assert_eq!(missing, unshared);

        let traversal =
            b_asks_a(&pair, FETCH_PATH, fetch_body("../x", None), short_options()).await;
        assert_eq!(wire_status(&traversal), "invalid_path");

        assert_eq!(envoy.0.load(Ordering::SeqCst), 0);
        let fetch_fires = sink
            .drain()
            .into_iter()
            .filter(|(event, _)| *event == HookEvent::MeshFetchServed)
            .count();
        assert_eq!(fetch_fires, 1);
        pair.stop_node_a().await;
    }

    pub(crate) fn access_body(id: &str, paths: &[&str], reason: &str) -> Value {
        map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("id", Value::from(id)),
            (
                "paths",
                Value::Array(paths.iter().map(|path| Value::from(*path)).collect()),
            ),
            ("reason", Value::from(reason)),
        ])
    }

    /// The hook sink on both the node and its slot, since admission fires from the slot
    /// and a served fetch from the node.
    pub(crate) fn hook_sink_for(pair: &NodePair, slot: &MeshSlot) -> Arc<RecordingHookSink> {
        let sink = RecordingHookSink::attach(pair.node_a.hooks());
        slot.hooks().set(sink.clone() as Arc<dyn MeshHookSink>);
        sink
    }

    fn fires_of<'a>(
        fired: &'a [(HookEvent, Vec<(&'static str, String)>)],
        event: HookEvent,
    ) -> Vec<&'a Vec<(&'static str, String)>> {
        fired
            .iter()
            .filter(|(fired, _)| *fired == event)
            .map(|(_, envs)| envs)
            .collect()
    }

    /// Node B asks node A for a path A does not share: A's human sees one line and B
    /// hears `pending`; A's grant reaches B as the decision reply, with no path in it;
    /// B's next fetch of the path is served on the grant and the one after is not. The
    /// envoy is never consulted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_access_grant_and_fetch_cycle_over_a_live_pair_never_calls_the_envoy() {
        use crate::mesh::events::env_value;

        let pair = NodePair::start_with("request-access-cycle", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = Arc::new(CountingEnvoy::default());
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let sink = hook_sink_for(&pair, &slot);
        let workspace = share_docs_from_a(&pair, &slot, "request-access-cycle-root");
        let secret = b"struct Secret;\n".to_vec();
        fs::write(workspace.path.join("src").join("secret.rs"), &secret).unwrap();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-1", &["src/secret.rs"], "need the struct"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        assert_eq!(
            wire_field(&asked, "id").and_then(Value::as_str),
            Some("acc-1")
        );
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert_eq!(notes[0].source, Source::Access);
            assert!(
                notes[0]
                    .text
                    .plain()
                    .contains("asks for 1 path:\n  `src/secret.rs` (exists,"),
                "{}",
                notes[0].text
            );
            assert!(
                notes[0].text.plain().contains(".mesh files grant acc-1"),
                "{}",
                notes[0].text
            );
        }

        pair.recorder_b.queue(Script::Acknowledge);
        let report = slot
            .access()
            .grant("acc-1", GrantKind::OneOff { ttl: None })
            .await
            .unwrap();
        assert_eq!(report.via, PeerVia::Direct);
        assert_eq!(pair.recorder_b.seen_count(), 1);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
        let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
        assert_eq!(reply.kind, PeerKind::Reply);
        assert_eq!(reply.in_reply_to.as_deref(), Some("acc-1"));
        assert_eq!(reply.thread.as_deref(), Some("acc-1"));
        assert_eq!(reply.disposition, Some(Disposition::Answered));
        assert_eq!(reply.fields, None);
        assert_eq!(reply.parts.len(), 1, "{:?}", reply.parts);
        let RawPart::Data { data } = &reply.parts[0] else {
            panic!("not a data part: {:?}", reply.parts);
        };
        let expires = data["access"]["expires"]
            .as_f64()
            .unwrap_or_else(|| panic!("no expires in {data}"));
        assert_eq!(
            *data,
            serde_json::json!({ "access": { "status": "granted", "expires": expires } })
        );
        assert!(!reply.content.contains("secret"), "{}", reply.content);

        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/secret.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok");
        assert_eq!(wire_field(&served, "bytes"), Some(&Value::Binary(secret)));
        let spent = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/secret.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&spent), "not_shared");

        wait_until("the served fetch to fire mesh.fetch.served", || {
            sink.snapshot()
                .iter()
                .any(|(event, _)| *event == HookEvent::MeshFetchServed)
        })
        .await;
        let fired = sink.drain();
        let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
        assert_eq!(requested.len(), 1, "{fired:?}");
        assert_eq!(env_value(requested[0], "COYOTE_MESH_PATH_COUNT"), Some("1"));
        let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
        assert_eq!(decided.len(), 1, "{fired:?}");
        assert_eq!(
            env_value(decided[0], "COYOTE_MESH_DECISION"),
            Some("granted")
        );
        assert_eq!(fires_of(&fired, HookEvent::MeshFetchServed).len(), 1);
        assert_eq!(envoy.0.load(Ordering::SeqCst), 0);
        pair.stop_node_a().await;
    }

    /// A request for paths the share rules already serve to node B is granted on the
    /// wire at once: nothing is filed, nobody is asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_already_covered_by_the_share_rules_is_granted_on_the_wire_without_a_record()
     {
        let pair = NodePair::start_with("request-access-covered", |_| {}, trusting_b).await;
        let (slot, idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "request-access-covered-root");
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-1", &["docs/a.md"], ""),
            short_options(),
        )
        .await;

        assert_eq!(wire_status(&asked), "granted");
        let expires = wire_field(&asked, "expires")
            .and_then(Value::as_f64)
            .unwrap();
        assert!(
            expires >= before + 15.0 * 60.0 - 1.0 && expires < before + 15.0 * 60.0 + 60.0,
            "{expires}"
        );
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty()
        );
        assert!(idle.0.lock().is_empty());
        pair.stop_node_a().await;
    }

    /// A request naming a path that is not a wire path is refused as invalid data, as
    /// the fetch of such a path would be.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_request_with_a_bad_path_earns_invalid_data_on_the_wire() {
        let pair = NodePair::start_with("request-access-bad-path", |_| {}, trusting_b).await;
        let (slot, idle) = installed_slot(&pair);
        let _workspace = share_docs_from_a(&pair, &slot, "request-access-bad-path-root");

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            ACCESS_PATH,
            pair.responder
                .envelope(access_body("acc-1", &["../secret.rs"], "")),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::InvalidData));
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty()
        );
        assert!(idle.0.lock().is_empty());
        pair.stop_node_a().await;
    }

    /// `/access` is always registered, so an instance whose
    /// identity this node has no standing for meets the trust gate, not an unknown-path
    /// refusal: silence before a byte of the body is decoded, exactly as on `/status`,
    /// `/list` and `/fetch`; nothing filed, no human line, no access hook. A shared path
    /// and an unshared one are equally silent, so there is no oracle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_instances_access_request_is_silent_like_status_and_leaves_nothing_behind()
    {
        let pair = NodePair::start_with(
            "usage-probe-request-access-untrusted",
            |_| {},
            |_| TrustList::default(),
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let workspace =
            share_docs_from_a(&pair, &slot, "usage-probe-request-access-untrusted-root");
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();

        let shared = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            ACCESS_PATH,
            pair.responder
                .envelope(access_body("acc-1", &["docs/a.md"], "already shared")),
            short_options(),
        )
        .await
        .unwrap_err();
        let unshared = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            ACCESS_PATH,
            pair.responder
                .envelope(access_body("acc-2", &["src/x.rs"], "not shared")),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(shared, timed_out(ACCESS_PATH));
        assert_eq!(unshared, timed_out(ACCESS_PATH));
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty()
        );
        assert!(
            idle.0
                .lock()
                .iter()
                .all(|note| note.source != Source::Access),
            "{:?}",
            idle.0.lock()
        );
        let fired = sink.drain();
        assert!(
            fires_of(&fired, HookEvent::MeshAccessRequested).is_empty(),
            "{fired:?}"
        );
        assert!(
            fires_of(&fired, HookEvent::MeshAccessDecided).is_empty(),
            "{fired:?}"
        );
        pair.stop_node_a().await;
    }

    /// A known identity whose instance is not trusted (default closed) hears
    /// the one shared `NoAccess` on `/access`, as on every other path; the request is not
    /// filed as an access record, no human line is raised and no access hook fires.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_known_but_untrusted_instances_access_request_earns_no_access_and_is_never_filed() {
        let pair = NodePair::start_with(
            "usage-probe-request-access-default-closed",
            |_| {},
            |responder| {
                TrustList::default()
                    .identity(&responder.desc.identity.address_hash.to_hex_string(), false)
            },
        )
        .await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let workspace = share_docs_from_a(
            &pair,
            &slot,
            "usage-probe-request-access-default-closed-root",
        );
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();

        let err = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            ACCESS_PATH,
            pair.responder
                .envelope(access_body("acc-1", &["docs/a.md"], "let me in")),
            short_options(),
        )
        .await
        .unwrap_err();

        assert_eq!(err, RequestError::Refused(RefusalCode::NoAccess));
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty()
        );
        assert!(
            idle.0
                .lock()
                .iter()
                .all(|note| note.source != Source::Access),
            "{:?}",
            idle.0.lock()
        );
        let fired = sink.drain();
        assert!(
            fires_of(&fired, HookEvent::MeshAccessRequested).is_empty(),
            "{fired:?}"
        );
        pair.stop_node_a().await;
    }

    /// "Deny wins, always": a request for a built-in denied path is the human's to decide
    /// (no on-wire oracle, so it is `pending`), but even a grant cannot make the node
    /// serve it. The fetch after the grant is `not_shared`, byte-identical to the fetch
    /// of a path that does not exist.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_grant_on_a_built_in_denied_path_never_serves_it() {
        let pair =
            NodePair::start_with("usage-probe-request-access-deny-wins", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let envoy = Arc::new(CountingEnvoy::default());
        slot.set_envoy(envoy.clone() as Arc<dyn EnvoySink>);
        let workspace =
            share_docs_from_a(&pair, &slot, "usage-probe-request-access-deny-wins-root");
        fs::write(workspace.path.join(".env"), b"SECRET=hunter2\n").unwrap();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-env", &[".env"], "need the secrets"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        assert_eq!(idle.0.lock().len(), 1);

        pair.recorder_b.queue(Script::Acknowledge);
        let granted = slot
            .access()
            .grant("acc-env", GrantKind::OneOff { ttl: None })
            .await;
        assert!(granted.is_ok(), "{granted:?}");

        let fetched = b_asks_a(&pair, FETCH_PATH, fetch_body(".env", None), short_options()).await;
        let missing = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/nope.md", None),
            short_options(),
        )
        .await;

        assert_eq!(wire_status(&fetched), "not_shared");
        assert_eq!(fetched, missing);
        assert_eq!(envoy.0.load(Ordering::SeqCst), 0);
        pair.stop_node_a().await;
    }

    /// The requester has a path but never answers at decision time, so the decision
    /// reply takes the store-and-forward route: typed `scope.peer/1`,
    /// signed by A, decryptable by B alone, a `reply` in the access thread marked
    /// `answered` with the one `{access: {status, expires}}` data part and no `paths`.
    /// Read back on a requester whose pending store still holds the access id (what a
    /// restart reloads), it is collected under that id. Takes PEER_REQUEST_TIMEOUT.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_decision_for_an_unreachable_requester_is_stored_with_the_propagation_node_and_collects_under_the_access_id()
     {
        let (pair, mut node) = pair_with_propagation_node_trusting(
            "usage-probe-request-access-decision-fallback",
            trusting_b,
        )
        .await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let workspace = share_docs_from_a(
            &pair,
            &slot,
            "usage-probe-request-access-decision-fallback-root",
        );
        fs::write(
            workspace.path.join("src").join("secret.rs"),
            b"struct Secret;\n",
        )
        .unwrap();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-sf", &["src/secret.rs"], "need the struct"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        assert_eq!(idle.0.lock().len(), 1);
        let before = SystemTime::now();

        pair.recorder_b.queue(Script::Hang);
        let report = slot
            .access()
            .grant("acc-sf", GrantKind::OneOff { ttl: None })
            .await
            .unwrap();

        assert_eq!(report.via, PeerVia::StoreAndForward);
        let expires = report.expires.unwrap();
        assert!(expires > before, "{expires:?}");
        let received = node.next_received().await;
        let stored = stored_peer(
            received.bytes(),
            &pair.responder.identity,
            &pair.a_desc.identity,
        );
        let PeerLxmf::Peer(stored) = stored else {
            panic!("not a peer message: {stored:?}");
        };
        assert_eq!(stored.name_hash, OriginName::of(&pair.a_desc.name).0);
        assert_eq!(stored.kind, PeerKind::Reply);
        assert_eq!(stored.in_reply_to.as_deref(), Some("acc-sf"));
        assert_eq!(stored.thread.as_deref(), Some("acc-sf"));
        assert_eq!(stored.disposition, Some(Disposition::Answered));
        assert_eq!(stored.fields, None);
        assert_eq!(stored.dropped_parts, 0);
        let expires_secs = expires.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert_eq!(
            stored.parts,
            vec![RawPart::Data {
                data: serde_json::json!({ "access": { "status": "granted", "expires": expires_secs } })
            }]
        );
        assert!(!stored.content.contains("secret"), "{}", stored.content);
        node.nothing_else_received();
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty(),
            "the decided request is no longer pending on the responder"
        );
        assert_eq!(pair.node_a.serving().grants().list().unwrap().len(), 1);
        let fired = sink.drain();
        let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
        assert_eq!(decided.len(), 1, "{fired:?}");
        assert_eq!(
            crate::mesh::events::env_value(decided[0], "COYOTE_MESH_DECISION"),
            Some("granted")
        );

        // The requester, up again with the access id still in its pending store, hears
        // the stored reply as a fetched peer message and collects it under the id.
        let requester = MeshSlot::default();
        let now = SystemTime::now();
        requester
            .correlations()
            .open(PendingRecord {
                version: PENDING_RECORD_VERSION,
                id: "acc-sf".to_string(),
                peer_destination: pair.a_desc.address_hash.to_hex_string(),
                peer_identity: pair.a_desc.identity.address_hash.to_hex_string(),
                thread: "acc-sf".to_string(),
                question: "access: src/secret.rs".to_string(),
                sent_at: Rfc3339::at(now),
                timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
                state: PendingState::Open,
                reply: None,
                kind: CorrelationKind::Ask,
            })
            .unwrap();
        requester.deliver_peer(crate::mesh::message::PeerMessage::new(
            crate::mesh::message::RawPeerMessage {
                source_identity: pair.a_desc.identity.address_hash.to_hex_string(),
                source_destination: pair.a_desc.address_hash.to_hex_string(),
                destination: pair.responder.desc.address_hash.to_hex_string(),
                title: stored.title.clone(),
                content: stored.content.clone(),
                fields: stored.fields.clone(),
                timestamp: 1_700_000_000.0,
                message_id: stored.id.clone(),
                in_reply_to: stored.in_reply_to.clone(),
                kind: stored.kind,
                via: PeerVia::StoreAndForward,
                thread: stored.thread.clone(),
                disposition: stored.disposition,
                retry_after: stored.retry_after,
                parts: stored.parts.clone(),
                dropped_parts: stored.dropped_parts,
            },
        ));
        let answer = requester
            .correlations()
            .take_answer("acc-sf")
            .expect("the decision collects under the access id");
        assert_eq!(answer.kind, PeerKind::Reply);
        assert_eq!(answer.in_reply_to.as_deref(), Some("acc-sf"));
        assert_eq!(answer.disposition, Some(Disposition::Answered));
        assert_eq!(answer.via, PeerVia::StoreAndForward);
        assert_eq!(
            answer.parts,
            vec![Part::Data {
                data: serde_json::json!({ "access": { "status": "granted", "expires": expires_secs } })
            }]
        );
        assert!(requester.correlations().take_answer("acc-sf").is_none());

        pair.stop_node_a().await;
        node.stop().await;
    }

    /// A file of `MAX_EFFICIENT_SIZE` plus 512 KiB spans two Resource segments, and
    /// the transport carries every segment on the link's interface, so the requester gets
    /// the whole file back over a live link in one `ok` reply.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_response_above_one_segment_arrives_whole_over_a_live_link() {
        install_log_collector();
        let pair = NodePair::start_with("request-fetch-big", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "request-fetch-big-root");
        let mut bytes = vec![0u8; crate::mesh::test_support::MULTI_SEGMENT_BYTES];
        RngCore::fill_bytes(&mut OsRng, &mut bytes);
        fs::write(workspace.path.join("docs").join("big.bin"), &bytes).unwrap();

        let outcome = link::request(
            &pair.responder.transport,
            &pair.responder.identity,
            &pair.a_desc,
            FETCH_PATH,
            pair.responder.envelope(fetch_body("docs/big.bin", None)),
            RequestOptions {
                request_timeout: FILE_FETCH_REQUEST_TIMEOUT,
                link_timeout: PEER_LINK_TIMEOUT,
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(wire_status(&outcome), "ok");
        assert_eq!(wire_field(&outcome, "bytes"), Some(&Value::Binary(bytes)));
        pair.stop_node_a().await;
    }

    /// Under the default configuration `mesh.fetch.max_bytes` is the 4 MiB cap itself, and
    /// that number is now the one a requester can rely on: a file of exactly `max_bytes`
    /// comes back whole over a live link (four Resource segments, a frame the requester's
    /// `/fetch` response bound still admits), and one byte more is refused `too_large` with
    /// `limit` equal to the setting, not to any lower number.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetch_at_the_default_max_bytes_arrives_whole_and_one_past_it_is_too_large() {
        install_log_collector();
        let pair = NodePair::start_with("request-fetch-default-max", |_| {}, trusting_b).await;
        assert_eq!(
            pair.node_a.serving().serving_limit(),
            MAX_FETCH_FILE_BYTES,
            "the default serving limit is the setting's own cap"
        );
        let (slot, _idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "request-fetch-default-max-root");
        let limit = usize::try_from(MAX_FETCH_FILE_BYTES).unwrap();
        let mut at_limit = vec![0u8; limit];
        RngCore::fill_bytes(&mut OsRng, &mut at_limit);
        fs::write(workspace.path.join("docs").join("at.bin"), &at_limit).unwrap();
        fs::write(
            workspace.path.join("docs").join("over.bin"),
            vec![0x5au8; limit + 1],
        )
        .unwrap();
        let fetch = |path: &'static str| {
            link::request(
                &pair.responder.transport,
                &pair.responder.identity,
                &pair.a_desc,
                FETCH_PATH,
                pair.responder.envelope(fetch_body(path, None)),
                RequestOptions {
                    request_timeout: FILE_FETCH_REQUEST_TIMEOUT,
                    link_timeout: PEER_LINK_TIMEOUT,
                    path_requested: false,
                    foreground: false,
                    first_contact: false,
                },
            )
        };

        let outcome = fetch("docs/at.bin").await.unwrap();
        assert_eq!(wire_status(&outcome), "ok");
        assert_eq!(
            wire_field(&outcome, "size").and_then(Value::as_u64),
            Some(MAX_FETCH_FILE_BYTES)
        );
        assert_eq!(
            wire_field(&outcome, "sha256"),
            Some(&Value::Binary(Sha256::digest(&at_limit).to_vec()))
        );
        assert_eq!(
            wire_field(&outcome, "bytes"),
            Some(&Value::Binary(at_limit))
        );

        let outcome = fetch("docs/over.bin").await.unwrap();
        assert_eq!(wire_status(&outcome), "too_large");
        assert_eq!(
            wire_field(&outcome, "limit").and_then(Value::as_u64),
            Some(MAX_FETCH_FILE_BYTES),
            "the refusal reports the setting, not a lower limit"
        );
        assert!(
            wire_field(&outcome, "bytes").is_none(),
            "a refusal carries no file bytes"
        );
        pair.stop_node_a().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_file_stages_the_bytes_under_the_peer_inbox_and_surfaces_a_peer_without_fetch() {
        let pair = NodePair::start_with("request-fetch-file", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_desc = &pair.responder.desc;
        let b_hex = b_desc.address_hash.to_hex_string();
        let bytes = b"# a\n".to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let ok_body = |sha256: [u8; 32]| {
            map(vec![
                ("v", Value::from(PEER_WIRE_VERSION)),
                ("status", Value::from("ok")),
                ("size", Value::from(bytes.len() as u64)),
                ("sha256", Value::Binary(sha256.to_vec())),
                ("bytes", Value::Binary(bytes.clone())),
            ])
        };

        let b_identity = b_desc.identity.address_hash.to_hex_string();
        pair.node_a
            .memory()
            .remember_reference(&b_hex, &b_identity, "m-1", "docs/a.md");
        pair.node_a.memory().remember_grant(
            &b_hex,
            &b_identity,
            "docs/a.md",
            Some(SystemTime::now()),
        );
        pair.recorder_b
            .queue(Script::Reply(Reply::Value(ok_body(digest))));
        let fetched = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/a.md", None)
            .await
            .unwrap();
        let Fetched::Staged { path, size, sha256 } = fetched else {
            panic!("not staged: {fetched:?}");
        };
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(sha256, digest);
        let inbox_root = dunce::canonicalize(
            pair.node_a
                .cache_dir()
                .join("mesh")
                .join("inbox")
                .join(pair.node_a.current_instance_id()),
        )
        .unwrap();
        assert_eq!(
            path,
            inbox_root
                .join(b_hex.to_lowercase())
                .join("docs")
                .join("a.md")
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(FETCH_PATH));
        let claims = pair.node_a.memory().claims_for_tests(&b_hex).unwrap();
        assert_eq!(
            claims
                .references()
                .map(|claim| (claim.path.as_str(), claim.staged.clone()))
                .collect::<Vec<_>>(),
            [("docs/a.md", Some(path.clone()))],
            "the staged fetch marks the reference fetched where it landed"
        );
        assert_eq!(
            claims.grants().count(),
            0,
            "the staged fetch spends the one-off grant"
        );

        pair.recorder_b.queue(Script::Reply(Reply::Value(
            DispatchError::NoProvider {
                path: FETCH_PATH.to_string(),
            }
            .to_value(),
        )));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/a.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::NotServed), "{err:?}");
        assert_eq!(err.to_string(), "that session does not share files");

        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("status", Value::from("weird")),
        ]))));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/a.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::UnknownStatus), "{err:?}");
        assert_eq!(err.to_string(), "that session sent an unknown status");

        pair.recorder_b
            .queue(Script::Reply(Reply::Value(ok_body([0; 32]))));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/a.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::Corrupt), "{err:?}");

        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            (
                "entries",
                Value::Array(vec![map(vec![
                    ("path", Value::from("docs/a.md")),
                    ("size", Value::from(bytes.len() as u64)),
                    ("sha256", Value::Binary(digest.to_vec())),
                    ("mtime", Value::F64(1_700_000_000.0)),
                ])]),
            ),
            ("next", Value::Nil),
        ]))));
        let page = pair
            .node_a
            .list_shares(Route::unasked(*b_desc), None, None)
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].path, "docs/a.md");
        assert_eq!(page.next, None);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(LIST_PATH));
        assert_eq!(
            pair.node_a
                .last_listing(&b_hex)
                .map(|listing| listing.entries),
            Some(vec![ListedFile {
                path: "docs/a.md".to_string(),
                size: bytes.len() as u64,
            }])
        );

        let seen = pair.recorder_b.seen_count();
        let refused = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "../x", None)
            .await
            .unwrap();
        assert_eq!(
            refused,
            Fetched::InvalidPath {
                rule: "segment".into()
            }
        );
        assert_eq!(
            pair.recorder_b.seen_count(),
            seen,
            "a path this node's own grammar refuses never reaches the peer"
        );
        pair.stop_node_a().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_file_that_fails_to_stage_still_spends_the_grant_and_leaves_the_reference() {
        let pair = NodePair::start_with("request-fetch-stage-fails", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_desc = &pair.responder.desc;
        let b_hex = b_desc.address_hash.to_hex_string();
        let bytes = b"# a\n".to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let b_identity = b_desc.identity.address_hash.to_hex_string();
        pair.node_a
            .memory()
            .remember_reference(&b_hex, &b_identity, "m-1", "docs/a.md");
        pair.node_a.memory().remember_grant(
            &b_hex,
            &b_identity,
            "docs/a.md",
            Some(SystemTime::now()),
        );
        // A regular file where the peer's inbox directory would be created fails the
        // mkdir on every platform, after the wire has already answered.
        let inbox_root = pair
            .node_a
            .cache_dir()
            .join("mesh")
            .join("inbox")
            .join(pair.node_a.current_instance_id());
        fs::create_dir_all(&inbox_root).unwrap();
        fs::write(inbox_root.join(b_hex.to_lowercase()), b"not a directory").unwrap();

        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("status", Value::from("ok")),
            ("size", Value::from(bytes.len() as u64)),
            ("sha256", Value::Binary(digest.to_vec())),
            ("bytes", Value::Binary(bytes.clone())),
        ]))));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/a.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::Stage(_)), "{err:?}");

        let claims = pair.node_a.memory().claims_for_tests(&b_hex).unwrap();
        assert_eq!(
            claims.grants().count(),
            0,
            "the peer served the bytes, so the use is spent even though staging failed"
        );
        assert_eq!(
            claims
                .references()
                .map(|claim| (claim.path.as_str(), claim.staged.clone()))
                .collect::<Vec<_>>(),
            [("docs/a.md", None)],
            "nothing landed, so the reference is not fetched"
        );
        pair.stop_node_a().await;
    }

    /// Trust comes before the share set: a peer node A does not trust hears nothing on
    /// `/list` or `/fetch`, exactly as on `/status`, and a shared path is as silent as an
    /// unshared one, so the refusal cannot tell the two apart. Nothing is served, so the
    /// `mesh.fetch.served` hook never fires.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_and_fetch_from_an_untrusted_peer_are_silent_like_status_whatever_the_path() {
        let pair = NodePair::start_with(
            "request-probe-fetch-untrusted",
            |_| {},
            |_| TrustList::default(),
        )
        .await;
        let (slot, _idle) = installed_slot(&pair);
        let sink = RecordingHookSink::attach(pair.node_a.hooks());
        let workspace = share_docs_from_a(&pair, &slot, "request-probe-fetch-untrusted-root");
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();

        let asks = [
            (STATUS_PATH, Value::Nil),
            (LIST_PATH, map(vec![("v", Value::from(PEER_WIRE_VERSION))])),
            (FETCH_PATH, fetch_body("docs/a.md", None)),
            (FETCH_PATH, fetch_body("src/x.rs", None)),
            (FETCH_PATH, fetch_body("docs/missing.md", None)),
        ];
        for (path, body) in asks {
            let err = link::request(
                &pair.responder.transport,
                &pair.responder.identity,
                &pair.a_desc,
                path,
                pair.responder.envelope(body.clone()),
                short_options(),
            )
            .await
            .unwrap_err();
            assert_eq!(err, timed_out(path), "{path} {body:?}");
        }

        assert!(
            sink.drain()
                .into_iter()
                .all(|(event, _)| event != HookEvent::MeshFetchServed),
            "nothing was served to an untrusted peer"
        );
        pair.stop_node_a().await;
    }

    /// A trusted peer of a node with no share list at all gets the empty listing
    /// `{v, entries: [], next: nil}` and `not_shared` for a file that exists under the
    /// root, over the live wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_without_a_share_list_lists_nothing_and_shares_nothing() {
        let pair = NodePair::start_with("request-probe-fetch-noshares", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let workspace = TempDir::new("request-probe-fetch-noshares-root");
        fs::create_dir_all(workspace.path.join("docs")).unwrap();
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = workspace.path.clone();
        slot.publish(snapshot);

        let listed = b_asks_a(
            &pair,
            LIST_PATH,
            map(vec![("v", Value::from(PEER_WIRE_VERSION))]),
            short_options(),
        )
        .await;
        assert_eq!(
            wire_field(&listed, "v").and_then(Value::as_u64),
            Some(PEER_WIRE_VERSION)
        );
        assert_eq!(
            wire_field(&listed, "entries"),
            Some(&Value::Array(Vec::new()))
        );
        assert_eq!(wire_field(&listed, "next"), Some(&Value::Nil));

        let fetched = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/a.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&fetched), "not_shared");
        assert_eq!(wire_field(&fetched, "bytes"), None);
        pair.stop_node_a().await;
    }

    /// The requester maps every status of the worked examples to its typed `Fetched`,
    /// stages nothing for any of them or for bytes that fail their hash, reads an `ok`
    /// with an unknown key, and reports a peer answering `UnknownPath` (not only
    /// `NoProvider`) as one that does not share files, on `/fetch` and `/list` alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_file_maps_each_peer_status_and_stages_nothing_for_refusals() {
        let pair = NodePair::start_with("request-probe-fetch-statuses", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let b_desc = &pair.responder.desc;
        let b_hex = b_desc.address_hash.to_hex_string();
        let bytes = b"# c\n".to_vec();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let v = || ("v", Value::from(PEER_WIRE_VERSION));
        // The inbox does not exist before the first staging, so only the cache dir can be
        // canonicalised up front.
        let staged_at = dunce::canonicalize(pair.node_a.cache_dir())
            .unwrap()
            .join("mesh")
            .join("inbox")
            .join(pair.node_a.current_instance_id())
            .join(b_hex.to_lowercase())
            .join("docs")
            .join("c.md");
        let b_identity = b_desc.identity.address_hash.to_hex_string();
        let grant_paths = || -> Vec<(String, bool)> {
            pair.node_a
                .memory()
                .claims_for_tests(&b_hex)
                .map(|claims| {
                    claims
                        .grants()
                        .map(|claim| (claim.path.clone(), claim.expires.is_some()))
                        .collect()
                })
                .unwrap_or_default()
        };
        pair.node_a.memory().remember_grant(
            &b_hex,
            &b_identity,
            "docs/c.md",
            Some(SystemTime::now() + Duration::from_secs(60)),
        );
        pair.node_a
            .memory()
            .remember_grant(&b_hex, &b_identity, "docs/d.md", None);

        let answers: Vec<(Value, Fetched)> = vec![
            (
                map(vec![v(), ("status", Value::from("not_shared"))]),
                Fetched::NotShared,
            ),
            (
                map(vec![
                    v(),
                    ("status", Value::from("too_large")),
                    ("limit", Value::from(4_194_304u64)),
                ]),
                Fetched::TooLarge { limit: 4_194_304 },
            ),
            (
                map(vec![
                    v(),
                    ("status", Value::from("not_modified")),
                    ("sha256", Value::Binary(digest.to_vec())),
                ]),
                Fetched::NotModified { sha256: digest },
            ),
            (
                map(vec![
                    v(),
                    ("status", Value::from("invalid_path")),
                    ("rule", Value::from("segment")),
                ]),
                Fetched::InvalidPath {
                    rule: "segment".into(),
                },
            ),
        ];
        let mut spent = false;
        for (answer, expected) in answers {
            pair.recorder_b
                .queue(Script::Reply(Reply::Value(answer.clone())));
            let fetched = pair
                .node_a
                .fetch_file(Route::unasked(*b_desc), "docs/c.md", Some(digest))
                .await
                .unwrap();
            assert_eq!(fetched, expected, "{answer:?}");
            assert!(!staged_at.exists(), "{answer:?} staged a file");
            spent |= matches!(expected, Fetched::NotModified { .. });
            let mut held = vec![("docs/d.md".to_string(), false)];
            if !spent {
                held.insert(0, ("docs/c.md".to_string(), true));
            }
            assert_eq!(
                grant_paths(),
                held,
                "{answer:?}: only not_modified spends the one-off grant, as the peer counted it a fetch; the standing grant stays"
            );
        }

        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            v(),
            ("status", Value::from("ok")),
            ("size", Value::from(bytes.len() as u64)),
            ("sha256", Value::Binary([0x11; 32].to_vec())),
            ("bytes", Value::Binary(bytes.clone())),
        ]))));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/c.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::Corrupt), "{err:?}");
        assert!(
            !staged_at.exists(),
            "bytes that fail their hash were left in the inbox"
        );

        pair.recorder_b.queue(Script::Reply(Reply::Value(
            DispatchError::UnknownPath {
                path_hash: PathHash::of(FETCH_PATH).to_string(),
            }
            .to_value(),
        )));
        let err = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/c.md", None)
            .await
            .unwrap_err();
        assert!(matches!(err, FileShareError::NotServed), "{err:?}");
        assert_eq!(err.to_string(), "that session does not share files");

        for refusal in [
            DispatchError::UnknownPath {
                path_hash: PathHash::of(LIST_PATH).to_string(),
            },
            DispatchError::NoProvider {
                path: LIST_PATH.to_string(),
            },
        ] {
            pair.recorder_b
                .queue(Script::Reply(Reply::Value(refusal.to_value())));
            let err = pair
                .node_a
                .list_shares(Route::unasked(*b_desc), Some("docs/"), None)
                .await
                .unwrap_err();
            assert!(matches!(err, FileShareError::NotServed), "{err:?}");
            assert_eq!(err.to_string(), "that session does not share files");
        }
        assert_eq!(
            pair.node_a.last_listing(&b_hex),
            None,
            "a refused listing is not remembered"
        );

        pair.recorder_b.queue(Script::Reply(Reply::Value(map(vec![
            v(),
            ("status", Value::from("ok")),
            ("size", Value::from(bytes.len() as u64)),
            ("sha256", Value::Binary(digest.to_vec())),
            ("bytes", Value::Binary(bytes.clone())),
            ("colour", Value::from("blue")),
        ]))));
        let fetched = pair
            .node_a
            .fetch_file(Route::unasked(*b_desc), "docs/c.md", None)
            .await
            .unwrap();
        assert_eq!(
            fetched,
            Fetched::Staged {
                path: staged_at.clone(),
                size: bytes.len() as u64,
                sha256: digest,
            }
        );
        assert_eq!(fs::read(&staged_at).unwrap(), bytes);
        pair.stop_node_a().await;
    }

    /// `mesh.fetch.inbox_dir` pointed inside the shared workspace, end to end: the node's
    /// own staging helper files a peer's bytes there, and under `allow **` a second request
    /// over the wire neither lists nor fetches them. The refusal is the one `not_shared`
    /// a missing path gets, byte for byte, while the rest of the tree is served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_inbox_under_the_share_root_is_protected_over_a_live_pair() {
        use crate::mesh::wire_path::WirePath;

        let workspace = TempDir::new("request-probe-inbox-root");
        let inbox_dir = workspace.path.join("inbox");
        let pair = NodePair::start_with(
            "request-probe-inbox",
            |config| config.fetch.inbox_dir = Some(inbox_dir.clone()),
            trusting_b,
        )
        .await;
        let (slot, _idle) = installed_slot(&pair);
        let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
        fs::create_dir_all(shares.parent().unwrap()).unwrap();
        fs::write(shares, "version: 1\nallow:\n- pattern: '**'\n").unwrap();
        fs::write(workspace.path.join("README.md"), b"ours\n").unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = workspace.path.clone();
        slot.publish(snapshot);

        let theirs = b"theirs\n".to_vec();
        let digest: [u8; 32] = Sha256::digest(&theirs).into();
        let b_hex = pair.responder.desc.address_hash.to_hex_string();
        let staged = pair
            .node_a
            .inbox_staging()
            .stage(
                &b_hex,
                &WirePath::parse("docs/theirs.md").unwrap(),
                &digest,
                &theirs,
            )
            .unwrap();
        let staged_rel = staged
            .strip_prefix(dunce::canonicalize(&workspace.path).unwrap())
            .expect("the configured inbox lies under the share root")
            .to_str()
            .unwrap()
            .replace('\\', "/");
        assert!(staged_rel.starts_with("inbox/"), "{staged_rel}");

        let listed = b_asks_a(
            &pair,
            LIST_PATH,
            map(vec![("v", Value::from(PEER_WIRE_VERSION))]),
            short_options(),
        )
        .await;
        let paths: Vec<&str> = wire_field(&listed, "entries")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|entry| wire_field(entry, "path").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(paths, ["README.md"], "the staged file is not listed");

        let inbox_fetch = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body(&staged_rel, None),
            short_options(),
        )
        .await;
        let missing = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/missing.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&inbox_fetch), "not_shared");
        assert_eq!(
            inbox_fetch, missing,
            "a staged file and a missing one are refused with the same bytes"
        );

        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("README.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok");
        assert_eq!(
            wire_field(&served, "bytes"),
            Some(&Value::Binary(b"ours\n".to_vec()))
        );
        assert!(
            fs::read(&staged).unwrap() == theirs,
            "the staged file is untouched by the refusals"
        );
        pair.stop_node_a().await;
    }

    /// Over a real link, every served fetch fires
    /// `mesh.fetch.served` exactly once, and the env names the REAL requester (node B's
    /// identity hash and destination hash as A learned them from the link, not fixture
    /// stand-ins) plus the served size and the first eight hex of the sha256; nothing in
    /// the env carries the wire path or the file bytes, and `not_modified` / `not_shared`
    /// answers fire nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_fetch_served_over_a_live_pair_names_the_real_requester_once_per_served_fetch() {
        use crate::mesh::events::env_value;

        let pair = NodePair::start_with("request-probe-hook-env", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let sink = RecordingHookSink::attach(pair.node_a.hooks());
        let workspace = share_docs_from_a(&pair, &slot, "request-probe-hook-env-root");
        let first = b"first file body, deliberately distinctive\n".to_vec();
        let second = b"second body\n".to_vec();
        fs::write(workspace.path.join("docs").join("one.md"), &first).unwrap();
        fs::write(workspace.path.join("docs").join("two.md"), &second).unwrap();
        let first_digest: [u8; 32] = Sha256::digest(&first).into();
        let second_digest: [u8; 32] = Sha256::digest(&second).into();
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_destination = pair.responder.desc.address_hash.to_hex_string();

        for path in ["docs/one.md", "docs/two.md"] {
            let served = b_asks_a(&pair, FETCH_PATH, fetch_body(path, None), short_options()).await;
            assert_eq!(wire_status(&served), "ok", "{path}");
        }
        let unchanged = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/one.md", Some(first_digest)),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&unchanged), "not_modified");
        let unshared = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/x.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&unshared), "not_shared");

        // The hook is dispatched after the reply is on the wire; give it a moment to land.
        wait_until("both served fetches to fire mesh.fetch.served", || {
            sink.snapshot()
                .iter()
                .filter(|(event, _)| *event == HookEvent::MeshFetchServed)
                .count()
                >= 2
        })
        .await;
        let fires: Vec<Vec<(&'static str, String)>> = sink
            .drain()
            .into_iter()
            .filter(|(event, _)| *event == HookEvent::MeshFetchServed)
            .map(|(_, envs)| envs)
            .collect();
        assert_eq!(
            fires.len(),
            2,
            "one fire per served fetch, none for refusals: {fires:?}"
        );

        let expected = [
            (first.len(), &hex_lower(&first_digest)[..8]),
            (second.len(), &hex_lower(&second_digest)[..8]),
        ];
        for (envs, (size, prefix)) in fires.iter().zip(expected) {
            assert_eq!(
                env_value(envs, "COYOTE_MESH_PEER_IDENTITY"),
                Some(b_identity.as_str()),
                "{envs:?}"
            );
            assert_eq!(
                env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
                Some(b_destination.as_str()),
                "{envs:?}"
            );
            assert_eq!(
                env_value(envs, "COYOTE_MESH_SIZE"),
                Some(size.to_string().as_str())
            );
            assert_eq!(env_value(envs, "COYOTE_MESH_HASH_PREFIX"), Some(prefix));
            let keys: Vec<&str> = envs.iter().map(|(key, _)| *key).collect();
            assert_eq!(
                keys.len(),
                4,
                "the env is exactly the four spec'd keys: {keys:?}"
            );
            for (_, value) in envs {
                assert!(!value.contains("docs/"), "a path leaked: {value}");
                assert!(
                    !value.contains("one.md") && !value.contains("two.md"),
                    "{value}"
                );
                assert!(
                    !value.contains("distinctive") && !value.contains("second body"),
                    "file bytes leaked: {value}"
                );
            }
        }
        pair.stop_node_a().await;
    }

    /// The msgpack bytes `value` puts on the wire, for byte-for-byte refusal comparisons.
    fn wire_bytes(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    /// Grant and deny interplay over a real link. A
    /// one-off grant makes a path OUTSIDE the share set fetchable exactly once, but a path
    /// the share list denies is never served even when granted, and its refusal is the
    /// same `not_shared` bytes a missing file gets. Neither granted path shows up in
    /// `/list`, which is the effective share set only, and only the served fetch fires
    /// the hook.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_granted_path_is_served_once_and_a_denied_one_never_over_a_live_pair() {
        use crate::mesh::grants::GrantStore;

        let pair = NodePair::start_with("request-probe-grant-deny", |_| {}, trusting_b).await;
        let (slot, _idle) = installed_slot(&pair);
        let sink = RecordingHookSink::attach(pair.node_a.hooks());
        let workspace = share_docs_from_a(&pair, &slot, "request-probe-grant-deny-root");
        // Tighten the share list written by the helper: docs/** allowed, docs/secret/** denied.
        let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
        fs::write(
            &shares,
            "version: 1\nallow:\n- pattern: 'docs/**'\ndeny:\n- pattern: 'docs/secret/**'\n",
        )
        .unwrap();
        fs::create_dir_all(workspace.path.join("docs").join("secret")).unwrap();
        fs::write(workspace.path.join("docs").join("a.md"), b"# a\n").unwrap();
        fs::write(
            workspace.path.join("docs").join("secret").join("s.md"),
            b"top secret\n",
        )
        .unwrap();
        let b_destination = pair.responder.desc.address_hash.to_hex_string();
        GrantStore::new(pair.node_a.cache_dir(), &pair.node_a.current_instance_id())
            .grant(
                "0123456789abcdef",
                &b_destination,
                &["docs/secret/s.md".to_string(), "src/x.rs".to_string()],
                None,
                SystemTime::now(),
            )
            .unwrap();

        let listed = b_asks_a(
            &pair,
            LIST_PATH,
            map(vec![("v", Value::from(PEER_WIRE_VERSION))]),
            short_options(),
        )
        .await;
        let paths: Vec<&str> = wire_field(&listed, "entries")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|entry| wire_field(entry, "path").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(
            paths,
            ["docs/a.md"],
            "grants and denied files never appear in /list"
        );

        let missing = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/nowhere.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&missing), "not_shared");
        let denied_but_granted = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/secret/s.md", None),
            short_options(),
        )
        .await;
        assert_eq!(
            wire_bytes(&denied_but_granted),
            wire_bytes(&missing),
            "a denied-but-granted path is refused byte for byte like a missing one"
        );

        let granted = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/x.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&granted), "ok");
        assert_eq!(
            wire_field(&granted, "bytes"),
            Some(&Value::Binary(b"fn main() {}\n".to_vec()))
        );
        let spent = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/x.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(
            wire_bytes(&spent),
            wire_bytes(&missing),
            "the second fetch of a one-off grant is not_shared byte for byte"
        );
        // The denied path is still refused after the grant's other use was spent.
        let still_denied = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("docs/secret/s.md", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&still_denied), "not_shared");

        wait_until("the one served fetch to fire mesh.fetch.served", || {
            sink.snapshot()
                .iter()
                .any(|(event, _)| *event == HookEvent::MeshFetchServed)
        })
        .await;
        let fires = sink
            .drain()
            .into_iter()
            .filter(|(event, _)| *event == HookEvent::MeshFetchServed)
            .count();
        assert_eq!(fires, 1, "only the granted src/x.rs fetch was served");
        pair.stop_node_a().await;
    }

    // ---- /access over a live pair ----

    /// Re-sending a PENDING access id is `refused { duplicate }` on
    /// the wire (`reason` beside `status`), whatever path set the re-send
    /// carries, and the FIRST path set stands: the human saw one line, and a later
    /// grant covers only the original path; the smuggled second path is still
    /// `not_shared` and byte-identical to a missing file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_re_sent_access_id_is_refused_duplicate_and_a_grant_covers_only_the_first_paths() {
        let pair =
            NodePair::start_with("usage-probe-request-access-resend", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-resend-root");
        fs::write(
            workspace.path.join("src").join("secret.rs"),
            b"struct Secret;\n",
        )
        .unwrap();
        fs::write(
            workspace.path.join("src").join("other.rs"),
            b"struct Other;\n",
        )
        .unwrap();

        let first = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-1", &["src/secret.rs"], "need the struct"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&first), "pending");

        let again = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-1", &["src/secret.rs", "src/other.rs"], "and the other"),
            short_options(),
        )
        .await;

        assert_eq!(wire_status(&again), "refused");
        assert_eq!(
            wire_field(&again, "reason").and_then(Value::as_str),
            Some("duplicate")
        );
        assert_eq!(
            wire_field(&again, "id").and_then(Value::as_str),
            Some("acc-1")
        );
        assert_eq!(wire_field(&again, "expires"), None);
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert!(
                notes[0]
                    .text
                    .plain()
                    .contains("asks for 1 path:\n  `src/secret.rs`"),
                "{}",
                notes[0].text
            );
            assert!(
                !notes[0].text.plain().contains("other.rs"),
                "{}",
                notes[0].text
            );
        }
        let records = slot
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].paths, vec!["src/secret.rs".to_string()]);

        pair.recorder_b.queue(Script::Acknowledge);
        let report = slot
            .access()
            .grant("acc-1", GrantKind::OneOff { ttl: None })
            .await
            .unwrap();
        assert_eq!(report.path_count, 1);

        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/secret.rs", None),
            short_options(),
        )
        .await;
        let smuggled = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/other.rs", None),
            short_options(),
        )
        .await;
        let missing = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/nope.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok");
        assert_eq!(wire_status(&smuggled), "not_shared");
        assert_eq!(wire_bytes(&smuggled), wire_bytes(&missing));

        let fired = sink.drain();
        let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
        assert_eq!(
            requested.len(),
            1,
            "the duplicate fired no second hook: {fired:?}"
        );
        assert_eq!(
            crate::mesh::events::env_value(requested[0], "COYOTE_MESH_PATH_COUNT"),
            Some("1")
        );
        pair.stop_node_a().await;
    }

    /// A one-off grant is per PATH: one use each, spent independently. Fetching
    /// the first path twice spends only that path; the second path is still served
    /// once, then not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_one_off_grant_spends_each_path_independently_on_the_wire() {
        let pair =
            NodePair::start_with("usage-probe-request-access-per-path", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, _idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-per-path-root");
        fs::write(workspace.path.join("src").join("a.rs"), b"struct A;\n").unwrap();
        fs::write(workspace.path.join("src").join("b.rs"), b"struct B;\n").unwrap();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-2", &["src/a.rs", "src/b.rs"], ""),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        pair.recorder_b.queue(Script::Acknowledge);
        slot.access()
            .grant("acc-2", GrantKind::OneOff { ttl: None })
            .await
            .unwrap();

        let fetch = |path: &'static str| {
            b_asks_a(&pair, FETCH_PATH, fetch_body(path, None), short_options())
        };
        let a_first = fetch("src/a.rs").await;
        let a_second = fetch("src/a.rs").await;
        let b_first = fetch("src/b.rs").await;
        let b_second = fetch("src/b.rs").await;

        assert_eq!(wire_status(&a_first), "ok");
        assert_eq!(wire_status(&a_second), "not_shared");
        assert_eq!(
            wire_status(&b_first),
            "ok",
            "a.rs's spend did not touch b.rs"
        );
        assert_eq!(
            wire_field(&b_first, "bytes"),
            Some(&Value::Binary(b"struct B;\n".to_vec()))
        );
        assert_eq!(wire_status(&b_second), "not_shared");
        pair.stop_node_a().await;
    }

    /// A standing grant as a consumer sees it: it lands as an `allow` entry
    /// scoped to the requesting IDENTITY (never an `override`), the decision reply says
    /// `granted` with no `expires`, and the peer can then fetch the path again and
    /// again; nothing is spent, no one-off grant exists. Asking for the same path a
    /// second time is then `granted` on the wire at once with nobody asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standing_grant_serves_the_path_repeatedly_and_makes_the_next_ask_immediate() {
        let pair =
            NodePair::start_with("usage-probe-request-access-standing", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-standing-root");
        fs::write(
            workspace.path.join("src").join("secret.rs"),
            b"struct Secret;\n",
        )
        .unwrap();
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-3", &["src/secret.rs"], "for keeps"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        pair.recorder_b.queue(Script::Acknowledge);
        let report = slot
            .access()
            .grant(
                "acc-3",
                GrantKind::Standing {
                    scope: WriteScope::Auto,
                },
            )
            .await
            .unwrap();
        assert!(report.standing);
        assert_eq!(report.expires, None);

        let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
        assert_eq!(reply.in_reply_to.as_deref(), Some("acc-3"));
        assert_eq!(reply.disposition, Some(Disposition::Answered));
        assert_eq!(
            reply.parts,
            vec![RawPart::Data {
                data: serde_json::json!({ "access": { "status": "granted" } })
            }]
        );

        let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(shares).unwrap()).unwrap();
        let allow = yaml["allow"].as_sequence().unwrap();
        let scoped: Vec<(&str, Option<&str>)> = allow
            .iter()
            .map(|entry| (entry["pattern"].as_str().unwrap(), entry["peer"].as_str()))
            .collect();
        assert_eq!(
            scoped,
            vec![
                ("docs/**", None),
                ("src/secret.rs", Some(b_identity.as_str()))
            ],
            "{yaml:?}"
        );
        assert!(
            yaml["override"].as_sequence().is_none_or(Vec::is_empty),
            "{yaml:?}"
        );
        assert!(pair.node_a.serving().grants().list().unwrap().is_empty());

        for round in 0..3 {
            let served = b_asks_a(
                &pair,
                FETCH_PATH,
                fetch_body("src/secret.rs", None),
                short_options(),
            )
            .await;
            assert_eq!(wire_status(&served), "ok", "fetch {round}");
        }

        let again = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-4", &["src/secret.rs"], "again"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&again), "granted");
        assert!(
            wire_field(&again, "expires")
                .and_then(Value::as_f64)
                .is_some()
        );
        assert_eq!(idle.0.lock().len(), 1, "the second ask asked nobody");
        pair.stop_node_a().await;
    }

    /// On the wire, `too_many_pending` is the sixth DISTINCT path set from one
    /// identity while five are pending, carried as `status: refused` + sibling
    /// `reason`; the human saw exactly five lines and the sixth filed nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sixth_pending_ask_is_refused_too_many_pending_on_the_wire() {
        let pair = NodePair::start_with("usage-probe-request-access-cap", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let _workspace = share_docs_from_a(&pair, &slot, "usage-probe-request-access-cap-root");

        for n in 0..5 {
            let asked = b_asks_a(
                &pair,
                ACCESS_PATH,
                access_body(&format!("acc-{n}"), &[&format!("src/{n}.rs")], ""),
                short_options(),
            )
            .await;
            assert_eq!(wire_status(&asked), "pending", "ask {n}");
        }
        let sixth = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-5", &["src/5.rs"], ""),
            short_options(),
        )
        .await;

        assert_eq!(wire_status(&sixth), "refused");
        assert_eq!(
            wire_field(&sixth, "reason").and_then(Value::as_str),
            Some("too_many_pending")
        );
        assert_eq!(idle.0.lock().len(), 5);
        let records = slot
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap();
        assert_eq!(records.len(), 5, "{records:?}");
        assert!(records.iter().all(|record| record.id != "acc-5"));
        pair.stop_node_a().await;
    }

    /// The refusal half of the cycle over a live pair: B's reason carries ANSI, a carriage
    /// return, a line feed and the path's own name, and A's human line shows it stripped;
    /// both hooks name B's identity and destination, the id and the count and nothing
    /// else, never the path, never a word of the reason; A's refusal reaches B as a
    /// `/message` reply answered under the access id with exactly one data part
    /// `{access:{status:"denied"}}`, no `expires`, no `paths` anywhere in the body;
    /// nothing is granted, the share list is untouched, the fetch is `not_shared`, and the
    /// same set may be asked again at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_over_a_live_pair_is_denied_without_expires_and_no_hook_or_reply_carries_a_path_or_the_reason()
     {
        use crate::mesh::events::env_value;

        let pair = NodePair::start_with("usage-probe-access-refuse", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-refuse-root");
        fs::write(
            workspace.path.join("src").join("secret.rs"),
            b"struct Secret;\n",
        )
        .unwrap();
        let shares = mesh_config_dir(&pair.config_dir_a()).join("shares.yaml");
        let shares_before = fs::read_to_string(&shares).unwrap();
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_destination = pair.responder.desc.address_hash.to_hex_string();
        let reason = "\u{1b}[31mneed\r\n`src/secret.rs`\u{7} badly";

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-7", &["src/secret.rs"], reason),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        {
            let notes = idle.0.lock();
            assert_eq!(notes.len(), 1, "{notes:?}");
            // The reason clause: ANSI and the bell stripped, the carriage return and the
            // line feed made spaces, so the reason stays on the verbs' line and the verbs
            // are the last thing on it.
            let text = notes[0].text.plain();
            let (_, reason_clause) = text
                .rsplit_once("\nreason: \"")
                .unwrap_or_else(|| panic!("{text:?}"));
            assert!(reason_clause.starts_with("need  "), "{reason_clause:?}");
            assert!(
                reason_clause.contains(
                    " badly\"; grant: .mesh files grant acc-7 [--standing] | refuse: .mesh files refuse acc-7"
                ),
                "{reason_clause:?}"
            );
            assert!(!reason_clause.contains("[31m"), "{reason_clause:?}");
            assert!(!reason_clause.contains('\r'), "{reason_clause:?}");
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(!text.contains('\u{7}'), "{text:?}");
        }

        pair.recorder_b.queue(Script::Acknowledge);
        let report = slot.access().refuse("acc-7").await.unwrap();
        assert_eq!(report.decision, crate::mesh::events::AccessDecision::Denied);
        assert_eq!(report.expires, None);
        assert!(!report.standing);
        assert_eq!(report.path_count, 1);
        assert_eq!(report.peer_destination, b_destination);
        assert_eq!(report.via, PeerVia::Direct);

        assert_eq!(pair.recorder_b.seen_count(), 1);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(MESSAGE_PATH));
        let raw = pair.recorder_b.last_body();
        let has_key = |value: &Value, key: &str| -> bool {
            fn walk(value: &Value, key: &str) -> bool {
                match value {
                    Value::Map(entries) => entries
                        .iter()
                        .any(|(name, inner)| name.as_str() == Some(key) || walk(inner, key)),
                    Value::Array(items) => items.iter().any(|item| walk(item, key)),
                    _ => false,
                }
            }
            walk(value, key)
        };
        assert!(!has_key(&raw, "paths"), "{raw:?}");
        assert!(!has_key(&raw, "expires"), "{raw:?}");
        let reply = from_request_body(&raw).unwrap();
        assert_eq!(reply.kind, PeerKind::Reply);
        assert_eq!(reply.in_reply_to.as_deref(), Some("acc-7"));
        assert_eq!(reply.thread.as_deref(), Some("acc-7"));
        assert_eq!(reply.disposition, Some(Disposition::Answered));
        assert_eq!(reply.fields, None);
        assert_eq!(reply.dropped_parts, 0);
        assert_eq!(
            reply.parts,
            vec![RawPart::Data {
                data: serde_json::json!({ "access": { "status": "denied" } })
            }]
        );
        assert!(!reply.content.contains('\n'), "{:?}", reply.content);
        assert!(!reply.content.contains("secret"), "{:?}", reply.content);

        assert!(pair.node_a.serving().grants().list().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&shares).unwrap(), shares_before);
        assert!(
            slot.inbound_store()
                .unwrap()
                .list(SystemTime::now())
                .unwrap()
                .is_empty()
        );
        let fetched = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/secret.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&fetched), "not_shared");

        wait_until("the refusal to fire mesh.access.decided", || {
            sink.snapshot()
                .iter()
                .any(|(event, _)| *event == HookEvent::MeshAccessDecided)
        })
        .await;
        let fired = sink.drain();
        let requested = fires_of(&fired, HookEvent::MeshAccessRequested);
        assert_eq!(requested.len(), 1, "{fired:?}");
        let mut requested_keys: Vec<&str> = requested[0].iter().map(|(key, _)| *key).collect();
        requested_keys.sort_unstable();
        assert_eq!(
            requested_keys,
            vec![
                "COYOTE_MESH_ACCESS_ID",
                "COYOTE_MESH_PATH_COUNT",
                "COYOTE_MESH_PEER_DESTINATION",
                "COYOTE_MESH_PEER_IDENTITY",
            ]
        );
        assert_eq!(
            env_value(requested[0], "COYOTE_MESH_ACCESS_ID"),
            Some("acc-7")
        );
        assert_eq!(env_value(requested[0], "COYOTE_MESH_PATH_COUNT"), Some("1"));
        assert_eq!(
            env_value(requested[0], "COYOTE_MESH_PEER_IDENTITY"),
            Some(b_identity.as_str())
        );
        assert_eq!(
            env_value(requested[0], "COYOTE_MESH_PEER_DESTINATION"),
            Some(b_destination.as_str())
        );
        let decided = fires_of(&fired, HookEvent::MeshAccessDecided);
        assert_eq!(decided.len(), 1, "{fired:?}");
        assert_eq!(
            env_value(decided[0], "COYOTE_MESH_ACCESS_ID"),
            Some("acc-7")
        );
        assert_eq!(
            env_value(decided[0], "COYOTE_MESH_DECISION"),
            Some("denied")
        );
        assert_eq!(
            env_value(decided[0], "COYOTE_MESH_PEER_IDENTITY"),
            Some(b_identity.as_str())
        );
        for (event, envs) in &fired {
            for (key, value) in envs {
                assert!(!value.contains("secret"), "{event:?} {key}={value}");
                assert!(!value.contains("badly"), "{event:?} {key}={value}");
                assert!(!value.contains("need"), "{event:?} {key}={value}");
            }
        }

        let again = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-8", &["src/secret.rs"], "second try"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&again), "pending");
        assert_eq!(idle.0.lock().len(), 2);
        pair.stop_node_a().await;
    }

    /// A one-off grant for a caller-chosen TTL reaches the peer over the live link with
    /// `expires` about now + that TTL, the same instant the report and the grant record
    /// carry, and the path is then served once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_custom_ttl_reaches_the_peer_as_the_decisions_expires_over_a_live_pair() {
        let pair = NodePair::start_with("usage-probe-access-ttl", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, _idle) = installed_slot(&pair);
        let workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-ttl-root");
        fs::write(workspace.path.join("src").join("ttl.rs"), b"struct Ttl;\n").unwrap();

        let asked = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-9", &["src/ttl.rs"], "briefly"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&asked), "pending");
        let before = SystemTime::now();
        pair.recorder_b.queue(Script::Acknowledge);
        let report = slot
            .access()
            .grant(
                "acc-9",
                GrantKind::OneOff {
                    ttl: Some(Duration::from_secs(90)),
                },
            )
            .await
            .unwrap();

        let expires = report.expires.unwrap();
        let floor = (before + Duration::from_secs(90) - Duration::from_secs(1))
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let wire_expires = expires.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert!(
            wire_expires >= floor && wire_expires < floor + 61.0,
            "{wire_expires} is not about 90 s after {before:?}"
        );
        let reply = from_request_body(&pair.recorder_b.last_body()).unwrap();
        assert_eq!(reply.in_reply_to.as_deref(), Some("acc-9"));
        assert_eq!(
            reply.parts,
            vec![RawPart::Data {
                data: serde_json::json!({ "access": { "status": "granted", "expires": wire_expires } })
            }]
        );
        let grants = pair.node_a.serving().grants().list().unwrap();
        assert_eq!(grants.len(), 1, "{grants:?}");
        assert_eq!(grants[0].expires, crate::mesh::rfc3339_utc(expires));

        let served = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/ttl.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&served), "ok");
        let spent = b_asks_a(
            &pair,
            FETCH_PATH,
            fetch_body("src/ttl.rs", None),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&spent), "not_shared");
        pair.stop_node_a().await;
    }

    /// A peer that answers `/access` with `no_access` (the requester is known to it but not
    /// trusted) has refused, not vanished: the requester gets the typed refusal and never
    /// posts the request to the propagation node it knows; only Timeout/LinkFailed/LinkClosed
    /// do. The refusal names the peer and the command its owner runs, not the wire code.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_no_access_refusal_of_an_access_request_never_falls_back_to_the_propagation_node() {
        let (pair, mut node) = pair_with_propagation_node("usage-probe-access-no-access").await;
        pair.introduce_b_to_a().await;
        pair.recorder_b
            .queue(Script::Reply(Reply::Code(RefusalCode::NoAccess)));
        let request = access_request("acc-1", &["src/x.rs"], "please");

        let err = pair
            .node_a
            .request_access_wire(&pair.responder.desc, &request, fallback_access_options())
            .await
            .unwrap_err();

        let b_instance = pair.responder.desc.address_hash.to_hex_string();
        let a_instance = pair.node_a.destination_hash().await;
        // Pins the decline's kind; keep it an exact comparison, not a matches!.
        assert_eq!(
            err,
            AccessError::Declined(PeerDecline::refused(
                &b_instance,
                Some(&unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )),
                a_instance.clone(),
            ))
        );
        let text = err.to_string();
        assert!(
            text.starts_with(&format!(
                "\"{}\" refused the request: it has not trusted this session ({a_instance}).",
                unnamed_who(
                    &pair.responder.desc.identity.address_hash.to_hex_string(),
                    &b_instance
                )
            )),
            "{text}"
        );
        assert!(!text.contains("0xf1"), "{text}");
        assert_eq!(pair.recorder_b.seen_count(), 1);
        assert_eq!(pair.recorder_b.last().path_hash, PathHash::of(ACCESS_PATH));
        sleep(Duration::from_millis(500)).await;
        node.nothing_else_received();
        pair.stop_node_a().await;
        node.stop().await;
    }

    /// An access id that collides with any open record, the same peer's pending question
    /// or another identity's pending access request, is `refused { duplicate }` on the
    /// wire (the specification's only word for a re-used id),
    /// never `too_many_pending` (the peer has nothing pending). Nothing is filed over
    /// the colliding record, no human line, no hook, no warn-level log line is earned
    /// by the peer, and a fresh id from the same peer is still `pending` afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_access_id_colliding_with_any_open_record_is_duplicate_on_the_wire_without_a_warn() {
        use crate::mesh::pending::{INBOUND_RECORD_VERSION, InboundKind, InboundRecord};

        install_log_collector();
        let pair = NodePair::start_with("usage-probe-access-collide", |_| {}, trusting_b).await;
        pair.introduce_b_to_a().await;
        let (slot, idle) = installed_slot(&pair);
        let sink = hook_sink_for(&pair, &slot);
        let _workspace = share_docs_from_a(&pair, &slot, "usage-probe-access-collide-root");
        let b_identity = pair.responder.desc.identity.address_hash.to_hex_string();
        let b_destination = pair.responder.desc.address_hash.to_hex_string();
        let b_id8 = super::super::short(&b_identity).to_string();
        let other_identity = hex_lower(&[0x5c; 16]);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(
                InboundRecord {
                    version: INBOUND_RECORD_VERSION,
                    id: "q-same".to_string(),
                    peer_destination: b_destination.clone(),
                    peer_identity: b_identity.clone(),
                    thread: "q-same".to_string(),
                    question: "may I?".to_string(),
                    envoy_question: String::new(),
                    received_at: Rfc3339::at(now),
                    kind: InboundKind::Question,
                    paths: Vec::new(),
                    reason: String::new(),
                    session_thread: String::new(),
                },
                now,
            )
            .unwrap();
        store
            .upsert(
                InboundRecord {
                    version: INBOUND_RECORD_VERSION,
                    id: "acc-other".to_string(),
                    peer_destination: hex_lower(&[0x5d; 16]),
                    peer_identity: other_identity.clone(),
                    thread: "acc-other".to_string(),
                    question: String::new(),
                    envoy_question: String::new(),
                    received_at: Rfc3339::at(now),
                    kind: InboundKind::Access,
                    paths: vec!["docs/theirs.md".to_string()],
                    reason: "theirs".to_string(),
                    session_thread: String::new(),
                },
                now,
            )
            .unwrap();
        let warns_before = warn_snapshot()
            .iter()
            .filter(|line| line.contains(&b_id8))
            .count();

        for colliding in ["q-same", "acc-other"] {
            let reply = b_asks_a(
                &pair,
                ACCESS_PATH,
                access_body(colliding, &["src/secret.rs"], "probe-leak-reason"),
                short_options(),
            )
            .await;
            assert_eq!(wire_status(&reply), "refused", "{colliding}");
            assert_eq!(
                wire_field(&reply, "reason").and_then(Value::as_str),
                Some("duplicate"),
                "{colliding}: a re-used id is a duplicate, whatever it collides with"
            );
            assert_eq!(
                wire_field(&reply, "id").and_then(Value::as_str),
                Some(colliding)
            );
            assert_eq!(wire_field(&reply, "expires"), None);
        }

        // The colliding records stand exactly as filed.
        let mut records = store.list(SystemTime::now()).unwrap();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].id, "acc-other");
        assert_eq!(records[0].kind, InboundKind::Access);
        assert_eq!(records[0].peer_identity, other_identity);
        assert_eq!(records[0].paths, vec!["docs/theirs.md".to_string()]);
        assert_eq!(records[1].id, "q-same");
        assert_eq!(records[1].kind, InboundKind::Question);
        assert!(records[1].paths.is_empty());
        assert!(idle.0.lock().is_empty(), "no human line for a refusal");
        assert!(
            fires_of(&sink.drain(), HookEvent::MeshAccessRequested).is_empty(),
            "a refusal fires no hook"
        );
        let warns: Vec<String> = warn_snapshot()
            .into_iter()
            .filter(|line| line.contains(&b_id8))
            .skip(warns_before)
            .collect();
        assert!(
            warns.is_empty(),
            "a peer must not be able to earn a warn-level line with a re-used id: {warns:?}"
        );
        assert!(
            !warn_snapshot().iter().any(|line| line.contains(&b_id8)
                && line.contains("/access")
                && line.contains("was not filed")),
            "{:?}",
            warn_snapshot()
        );

        let fresh = b_asks_a(
            &pair,
            ACCESS_PATH,
            access_body("acc-fresh", &["src/secret.rs"], "probe-leak-reason"),
            short_options(),
        )
        .await;
        assert_eq!(wire_status(&fresh), "pending");
        assert_eq!(store.list(SystemTime::now()).unwrap().len(), 3);
        assert_eq!(idle.0.lock().len(), 1);
        pair.stop_node_a().await;
    }
}
