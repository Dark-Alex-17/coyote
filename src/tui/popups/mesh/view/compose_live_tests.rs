#![cfg(unix)]

use super::super::dialogs::compose::{broadcast, send, trust_session, trust_user};
use super::super::tabs::contacts::block_user;
use crate::config::AppState;
use crate::mesh::message::PeerKind;
use crate::mesh::short;
use crate::mesh::test_support::{
    PeerStub, StartedRuntime, derived_sighting, fake_hash, started_runtime, started_runtime_on,
};
use crate::mesh::trust::{IdentityStanding, Tier, TrustOptions, TrustRecord};
use crate::prompt::{PromptAnswer, ScriptedPrompter};
use crate::repl::mesh::{CoreCx, CoreOutcome};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::CoreJob;
use crate::utils::create_abort_signal;
use anyhow::Result;
use rns_transport::iface::tcp_server::TcpServer;
use serial_test::serial;
use std::sync::Arc;
use std::time::SystemTime;

/// A running node installed in an app, which is all a compose job reads.
struct Node {
    started: StartedRuntime,
    app: Arc<AppState>,
}

impl Node {
    /// A node joined to a relay no peer uses.
    async fn start(tag: &str) -> Self {
        Self::install(started_runtime(tag).await)
    }

    fn install(started: StartedRuntime) -> Self {
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        Self { started, app }
    }

    /// A node joined to a stub that announced itself as `Stub`, each trusting the
    /// other and the stub reachable, as a send to it needs.
    async fn with_stub(tag: &str) -> (Self, PeerStub) {
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let node = Self::install(started_runtime_on(tag, stub.port()).await);
        let runtime = node.started.runtime.clone();
        stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
        stub.announce(Some("Stub")).await;
        let to = stub.destination_hex();
        stub.wait_to_be_filed(&runtime.peers(), &to).await;
        runtime
            .trust()
            .trust_destination(
                node.app.mesh.as_ref(),
                &to,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        stub.wait_until_reachable(&runtime).await;
        (node, stub)
    }

    async fn run(&self, job: CoreJob, prompter: &ScriptedPrompter) -> Result<CoreOutcome> {
        let abort = create_abort_signal();
        job(CoreCx {
            app: &self.app,
            abort: &abort,
            prompter,
        })
        .await
    }

    fn records(&self) -> Vec<TrustRecord> {
        self.started.runtime.trust().records()
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn no_then_yes() -> ScriptedPrompter {
    ScriptedPrompter::new(vec![
        PromptAnswer::Confirmed(false),
        PromptAnswer::Confirmed(true),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_send_job_sends_only_once_agreed_and_names_the_message_sent() {
    let _guard = TestConfigDirGuard::new("compose-live-send");
    let (node, stub) = Node::with_stub("compose-live-send").await;
    let to = stub.destination_hex();
    let prompter = no_then_yes();

    let declined = node.run(send(to.clone(), "hello".into()), &prompter).await;
    assert_eq!(prompter.requests().len(), 1);
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(!declined.unwrap().text.plain().is_empty());

    let agreed = node.run(send(to, "hello".into()), &prompter).await;
    assert_eq!(prompter.requests().len(), 2);
    let seen = stub.seen();
    let [body] = seen.as_slice() else {
        panic!("one message reached the stub: {seen:?}");
    };
    assert_eq!(
        (body.kind, body.content.as_str()),
        (PeerKind::Message, "hello")
    );
    let text = agreed.unwrap().text.plain();
    assert!(text.contains(short(&body.id)), "{text}");
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_broadcast_job_sends_only_once_agreed() {
    let _guard = TestConfigDirGuard::new("compose-live-broadcast");
    let (node, stub) = Node::with_stub("compose-live-broadcast").await;
    let prompter = no_then_yes();

    let declined = node.run(broadcast("to everyone".into()), &prompter).await;
    assert_eq!(prompter.requests().len(), 1);
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());

    let agreed = node.run(broadcast("to everyone".into()), &prompter).await;
    assert_eq!(prompter.requests().len(), 2);
    let seen = stub.seen();
    let [body] = seen.as_slice() else {
        panic!("one bulletin reached the stub: {seen:?}");
    };
    assert_eq!(
        (body.kind, body.content.as_str()),
        (PeerKind::Bulletin, "to everyone")
    );
    assert_ne!(agreed.unwrap().text.plain(), declined.unwrap().text.plain());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_trust_session_job_trusts_the_session_only_once_agreed() {
    let _guard = TestConfigDirGuard::new("compose-live-trust-session");
    let node = Node::start("compose-live-trust-session").await;
    let sighting = derived_sighting("compose-live-trust-session", None);
    let destination = sighting.destination_hash.clone();
    node.started
        .runtime
        .peers()
        .observe(sighting, SystemTime::now());
    let before = node.records();
    let prompter = no_then_yes();

    node.run(trust_session(destination.clone()), &prompter)
        .await
        .unwrap();
    assert_eq!(prompter.requests().len(), 1);
    assert_eq!(node.records(), before);

    node.run(trust_session(destination.clone()), &prompter)
        .await
        .unwrap();
    assert_eq!(prompter.requests().len(), 2);
    let records = node.records();
    assert!(
        records.iter().any(|record| record.tier == Tier::Destination
            && record.hash == destination
            && !record.denied),
        "{records:?}"
    );
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_trust_user_job_trusts_the_user_only_once_agreed() {
    let _guard = TestConfigDirGuard::new("compose-live-trust-user");
    let node = Node::start("compose-live-trust-user").await;
    let sighting = derived_sighting("compose-live-trust-user", None);
    let identity = sighting.identity_hash.clone();
    node.started
        .runtime
        .peers()
        .observe(sighting, SystemTime::now());
    let standing = || node.started.runtime.trust().identity_standing(&identity);
    assert_eq!(standing(), IdentityStanding::Unknown);
    let prompter = no_then_yes();

    node.run(trust_user(identity.clone()), &prompter)
        .await
        .unwrap();
    assert_eq!(prompter.requests().len(), 1);
    assert_eq!(standing(), IdentityStanding::Unknown);

    node.run(trust_user(identity.clone()), &prompter)
        .await
        .unwrap();
    assert_eq!(prompter.requests().len(), 2);
    assert_eq!(
        standing(),
        IdentityStanding::Trusted {
            all_destinations: true
        }
    );
    node.stop().await;
}

/// The send asks the mesh for a recipient the node no longer knows and, with no
/// answer, refuses without asking the user anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_send_to_a_session_the_node_no_longer_knows_is_refused() {
    let _guard = TestConfigDirGuard::new("compose-live-stale");
    let node = Node::start("compose-live-stale").await;
    let destination = fake_hash(0x5e);
    let prompter = ScriptedPrompter::refusing();

    let refused = node
        .run(send(destination.clone(), "hello".into()), &prompter)
        .await;

    let error = refused.err().expect("nobody answers for the destination");
    assert!(error.to_string().contains(short(&destination)), "{error}");
    assert!(prompter.requests().is_empty());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_block_user_job_settles_for_a_user_blocked_already_asking_nothing() {
    let _guard = TestConfigDirGuard::new("contacts-live-block-again");
    let node = Node::start("contacts-live-block-again").await;
    let sighting = derived_sighting("contacts-live-block-again", None);
    let identity = sighting.identity_hash.clone();
    let runtime = node.started.runtime.clone();
    runtime.peers().observe(sighting, SystemTime::now());
    runtime
        .trust()
        .block_identity(node.app.mesh.as_ref(), &identity, None, SystemTime::now())
        .unwrap();
    let before = node.records();
    let prompter = ScriptedPrompter::refusing();

    let settled = node.run(block_user(identity), &prompter).await.unwrap();

    assert!(!settled.text.plain().is_empty());
    assert!(prompter.requests().is_empty());
    assert_eq!(node.records(), before);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_block_user_job_blocks_nothing_when_the_user_says_no() {
    let _guard = TestConfigDirGuard::new("contacts-live-block-declined");
    let node = Node::start("contacts-live-block-declined").await;
    let sighting = derived_sighting("contacts-live-block-declined", None);
    let identity = sighting.identity_hash.clone();
    let runtime = node.started.runtime.clone();
    runtime.peers().observe(sighting, SystemTime::now());
    runtime
        .trust()
        .trust_identity(
            node.app.mesh.as_ref(),
            &identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let trusted = IdentityStanding::Trusted {
        all_destinations: true,
    };
    assert_eq!(runtime.trust().identity_standing(&identity), trusted);
    let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);

    node.run(block_user(identity.clone()), &prompter)
        .await
        .unwrap();

    assert_eq!(prompter.requests().len(), 1);
    assert_eq!(runtime.trust().identity_standing(&identity), trusted);
    node.stop().await;
}
