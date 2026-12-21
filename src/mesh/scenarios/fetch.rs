use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
use crate::hooks::HookEvent;
use crate::mesh::envoy::EnvoySink;
use crate::mesh::events::RecordingHookSink;
use crate::mesh::file_share::{FILE_FETCH_REQUEST_TIMEOUT, Fetched, FileShareError, ListedFile};
use crate::mesh::message::{PEER_LINK_TIMEOUT, PEER_WIRE_VERSION, Route};
use crate::mesh::request as link;
use crate::mesh::request::PathHash;
use crate::mesh::request::Reply;
use crate::mesh::request::RequestOptions;
use crate::mesh::request::{DispatchError, FETCH_PATH, LIST_PATH, STATUS_PATH};
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{TempDir, TrustList, map, snapshot_fixture, wait_until};
use crate::mesh::{hex_lower, mesh_config_dir};
use crate::testing::install_log_collector;

use rmpv::Value;
use rns_transport::rand_core::{OsRng, RngCore};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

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

    let traversal = b_asks_a(&pair, FETCH_PATH, fetch_body("../x", None), short_options()).await;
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
    pair.node_a
        .memory()
        .remember_grant(&b_hex, &b_identity, "docs/a.md", Some(SystemTime::now()));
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
    pair.node_a
        .memory()
        .remember_grant(&b_hex, &b_identity, "docs/a.md", Some(SystemTime::now()));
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
