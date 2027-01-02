#![cfg(unix)]

use super::*;
use crate::config::{RequestContext, WorkingMode};
use crate::mesh::Rfc3339;
use crate::mesh::connects::{CONNECT_RECORD_VERSION, ConnectRecord, ConnectStore};
use crate::mesh::invites::InviteScope;
use crate::mesh::test_support::{MeshOn, fake_hash};
use crate::mesh::trust::TrustOptions;
use crate::testing::TestConfigDirGuard;
use serial_test::serial;

/// A session heard two hops away, and a user you trusted through their invite whose
/// session has not been seen while your reply code waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unseen_session_awaiting_your_reply_code_is_filed_under_its_user() {
    let started = started_runtime("view-awaiting-unseen").await;
    let runtime = &started.runtime;
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    app.mesh.install(runtime.clone()).unwrap();
    let (heard_identity, heard) = (fake_hash(0x41), fake_hash(0x42));
    let peer = PeerSighting {
        destination_hash: heard.clone(),
        identity_hash: heard_identity,
        name_hash: String::new(),
        public_key: None,
        display_name: None,
        protocol_version: 1,
    };
    runtime.peers().observe(peer, SystemTime::now());
    let (identity, unseen) = (fake_hash(0x51), fake_hash(0x52));
    runtime
        .trust()
        .trust_identity(
            &MeshOn(runtime.peers(), Default::default()),
            &identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let sent_at = SystemTime::now() - Duration::from_secs(180);
    ConnectStore::new(runtime.cache_dir())
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: unseen.clone(),
            identity: Some(identity.clone()),
            scope: InviteScope::User,
            created: Rfc3339::at(sent_at),
        })
        .unwrap();

    let peers = runtime.listed_peers();
    let routed: HashMap<_, _> = peers
        .iter()
        .filter(|peer| peer.destination_hash == heard)
        .filter_map(listed_destination)
        .map(|hash| (hash, 2))
        .collect();
    let rows = listing(runtime, peers, &routed);
    let view = on_view(&app.mesh, runtime, &app.config, rows, SystemTime::now()).unwrap();

    let (person, session) = view.session(&SessionId::new(&unseen)).unwrap();
    assert_eq!(person.id, UserId::new(&identity));
    let want = (Standing::Trusted, Presence::Unheard);
    assert_eq!((session.standing, session.presence), want);
    let waited = view.awaiting.get(&SessionId::new(&unseen)).unwrap();
    let off_by = sent_at
        .duration_since(*waited)
        .or_else(|_| waited.duration_since(sent_at))
        .unwrap();
    assert!(off_by < Duration::from_secs(1), "{waited:?} {sent_at:?}");
    assert_eq!(view.awaiting.len(), 1);
    assert_eq!(
        view.session(&SessionId::new(&heard)).unwrap().1.hops,
        Some(2)
    );
    assert!(view.enabled_in_config);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_awaiting_session_with_no_identity_is_neither_filed_nor_awaited() {
    let started = started_runtime("view-awaiting-anonymous").await;
    let runtime = &started.runtime;
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    app.mesh.install(runtime.clone()).unwrap();
    let unseen = fake_hash(0x61);
    ConnectStore::new(runtime.cache_dir())
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: unseen.clone(),
            identity: None,
            scope: InviteScope::Session,
            created: Rfc3339::at(SystemTime::now()),
        })
        .unwrap();

    let rows = listing(runtime, runtime.listed_peers(), &HashMap::new());
    assert!(
        rows.iter()
            .any(|row| matches!(&row.row, PeerRow::AwaitingOnly { identity: None, .. }))
    );
    let view = on_view(&app.mesh, runtime, &app.config, rows, SystemTime::now()).unwrap();

    assert!(view.session(&SessionId::new(&unseen)).is_none());
    assert!(view.awaiting.is_empty(), "{:?}", view.awaiting);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heard_session_awaiting_your_reply_code_is_awaited_and_filed_once() {
    let started = started_runtime("view-awaiting-heard").await;
    let runtime = &started.runtime;
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    app.mesh.install(runtime.clone()).unwrap();
    let (identity, heard) = (fake_hash(0x71), fake_hash(0x72));
    let peer = PeerSighting {
        destination_hash: heard.clone(),
        identity_hash: identity.clone(),
        name_hash: String::new(),
        public_key: None,
        display_name: None,
        protocol_version: 1,
    };
    runtime.peers().observe(peer, SystemTime::now());
    let sent_at = SystemTime::now() - Duration::from_secs(180);
    ConnectStore::new(runtime.cache_dir())
        .record(ConnectRecord {
            version: CONNECT_RECORD_VERSION,
            destination: heard.clone(),
            identity: Some(identity),
            scope: InviteScope::Session,
            created: Rfc3339::at(sent_at),
        })
        .unwrap();

    let rows = listing(runtime, runtime.listed_peers(), &HashMap::new());
    let view = on_view(&app.mesh, runtime, &app.config, rows, SystemTime::now()).unwrap();

    let id = SessionId::new(&heard);
    let waited = view.awaiting.get(&id).unwrap();
    let off_by = sent_at
        .duration_since(*waited)
        .or_else(|_| waited.duration_since(sent_at))
        .unwrap();
    assert!(off_by < Duration::from_secs(1), "{waited:?} {sent_at:?}");
    let filed = view.sessions().filter(|(_, session)| session.id == id);
    assert_eq!(filed.count(), 1);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_mesh_on_and_no_open_invites_a_load_gives_none_and_no_refusal() {
    let started = started_runtime("view-load-no-invites").await;
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    app.mesh.install(started.runtime.clone()).unwrap();

    let view = load(&app).await.unwrap();

    assert!(view.on);
    assert!(view.invites.is_empty(), "{:?}", view.invites);
    assert_eq!(view.invites_refusal, None);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

/// With the mesh on, the area asks for the public entries; a test names no mesh
/// service config, so the read is refused and the entries stay empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn with_the_mesh_on_the_area_reads_the_network_and_the_contexts_config_flag() {
    let _guard = TestConfigDirGuard::new("view-load-mesh-on");
    let started = started_runtime("view-load-mesh-on").await;
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    app.mesh.install(started.runtime.clone()).unwrap();
    let mut ctx = RequestContext::new(Arc::clone(&app), WorkingMode::Repl);
    ctx.mesh_enabled_in_config = false;

    let data = super::super::load(&ctx).await.unwrap();

    assert!(data.view.on);
    assert!(!data.view.enabled_in_config);
    assert!(data.view.network_refusal.is_some());
    assert_eq!(data.view.network, Network::default());
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}
