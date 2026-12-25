#![cfg(unix)]

use super::super::dialogs::answer::{dismiss, send_answer};
use crate::config::AppState;
use crate::mesh::Rfc3339;
use crate::mesh::message::PeerKind;
use crate::mesh::pending::{INBOUND_RECORD_VERSION, InboundKind, InboundRecord, PENDING_TTL};
use crate::mesh::test_support::{
    PeerStub, StartedRuntime, fake_hash, started_runtime, started_runtime_on,
};
use crate::mesh::trust::TrustOptions;
use crate::prompt::ScriptedPrompter;
use crate::repl::mesh::{CoreCx, CoreOutcome, no_open_question};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::CoreJob;
use crate::utils::create_abort_signal;
use anyhow::Result;
use rns_transport::iface::tcp_server::TcpServer;
use serial_test::serial;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const QUESTION: &str = "q-live";

/// A running node installed in an app, which is all an answer job reads.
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

    /// A node joined to a stub that announced itself, each trusting the other
    /// and the stub reachable, as a reply to it needs.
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

    /// Files the question `QUESTION` from the session at `destination`,
    /// received at `at`.
    fn escalate(&self, destination: &str, identity: &str, at: SystemTime) {
        let record = InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: QUESTION.to_string(),
            peer_destination: destination.to_string(),
            peer_identity: identity.to_string(),
            thread: QUESTION.to_string(),
            question: "rebase first?".to_string(),
            envoy_question: "let them rebase?".to_string(),
            received_at: Rfc3339::at(at),
            kind: InboundKind::Question,
            paths: Vec::new(),
            reason: String::new(),
            session_thread: String::new(),
        };
        let store = self.app.mesh.inbound_store().unwrap();
        store.upsert(record, SystemTime::now()).unwrap();
    }

    fn still_open(&self) -> bool {
        let store = self.app.mesh.inbound_store().unwrap();
        store.get(QUESTION).unwrap().is_some()
    }

    async fn run(&self, job: CoreJob) -> Result<CoreOutcome> {
        let abort = create_abort_signal();
        job(CoreCx {
            app: &self.app,
            abort: &abort,
            prompter: &ScriptedPrompter::refusing(),
        })
        .await
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn a_minute_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(60)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_answer_job_sends_the_text_as_the_reply_to_the_question() {
    let _guard = TestConfigDirGuard::new("answer-live-send");
    let (node, stub) = Node::with_stub("answer-live-send").await;
    node.escalate(
        &stub.destination_hex(),
        &stub.identity_hex(),
        a_minute_ago(),
    );

    let sent = node
        .run(send_answer(
            QUESTION.to_string(),
            "wait for my merge".into(),
        ))
        .await;

    assert!(!sent.unwrap().text.plain().is_empty());
    let seen = stub.seen();
    let [body] = seen.as_slice() else {
        panic!("one reply reached the stub: {seen:?}");
    };
    assert_eq!(
        (
            body.kind,
            body.content.as_str(),
            body.in_reply_to.as_deref()
        ),
        (PeerKind::Reply, "wait for my merge", Some(QUESTION))
    );
    assert!(!node.still_open());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_dismiss_job_tells_the_asker_and_closes_the_question() {
    let _guard = TestConfigDirGuard::new("answer-live-dismiss");
    let (node, stub) = Node::with_stub("answer-live-dismiss").await;
    node.escalate(
        &stub.destination_hex(),
        &stub.identity_hex(),
        a_minute_ago(),
    );

    node.run(dismiss(QUESTION.to_string(), false))
        .await
        .unwrap();

    let seen = stub.seen();
    let [body] = seen.as_slice() else {
        panic!("one reply reached the stub: {seen:?}");
    };
    assert_eq!(
        (body.kind, body.in_reply_to.as_deref()),
        (PeerKind::Reply, Some(QUESTION))
    );
    assert!(!node.still_open());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_silent_dismiss_job_closes_the_question_and_sends_nothing() {
    let _guard = TestConfigDirGuard::new("answer-live-silent");
    let (node, stub) = Node::with_stub("answer-live-silent").await;
    node.escalate(
        &stub.destination_hex(),
        &stub.identity_hex(),
        a_minute_ago(),
    );

    node.run(dismiss(QUESTION.to_string(), true)).await.unwrap();

    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(!node.still_open());
    node.stop().await;
}

/// A question past its expiry, or one never filed, is no open question to
/// either job, as the verbs refuse it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_expired_or_missing_question_is_refused_by_both_jobs() {
    let _guard = TestConfigDirGuard::new("answer-live-refused");
    let node = Node::start("answer-live-refused").await;
    let refusal = no_open_question(QUESTION).to_string();
    let jobs = || {
        [
            send_answer(QUESTION.to_string(), "too late".into()),
            dismiss(QUESTION.to_string(), false),
            dismiss(QUESTION.to_string(), true),
        ]
    };

    for job in jobs() {
        let error = node.run(job).await.err().expect("nothing was filed");
        assert_eq!(error.to_string(), refusal);
    }

    let long_ago = SystemTime::now() - PENDING_TTL - Duration::from_secs(60);
    node.escalate(&fake_hash(0x5e), &fake_hash(0x5f), long_ago);
    for job in jobs() {
        let error = node.run(job).await.err().expect("the question expired");
        assert_eq!(error.to_string(), refusal);
    }
    node.stop().await;
}
