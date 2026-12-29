#![cfg(unix)]

use super::super::dialogs::answer::{dismiss, send_answer};
use super::super::test_support::{CX, loaded};
use super::super::tree::RowKey;
use super::super::{Data, State, fixtures};
use super::{MessageId, RequestKey};
use crate::config::AppState;
use crate::mesh::Rfc3339;
use crate::mesh::message::PeerKind;
use crate::mesh::pending::{INBOUND_RECORD_VERSION, InboundKind, InboundRecord, PENDING_TTL};
use crate::mesh::test_support::{
    PeerStub, StartedRuntime, TempDir, fake_hash, snapshot_fixture, started_runtime,
    started_runtime_on,
};
use crate::mesh::trust::TrustOptions;
use crate::prompt::ScriptedPrompter;
use crate::repl::mesh::{CoreCx, CoreOutcome, answer_attachment, no_open_question};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::{CoreJob, PopupJob};
use crate::tui::popups::{PopupFocus, PopupKey, PopupOutcome, RunResult};
use crate::utils::create_abort_signal;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rns_transport::iface::tcp_server::TcpServer;
use serial_test::serial;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const QUESTION: &str = "q-live";
const NOTES: &[u8] = b"# notes\n";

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
            class: crate::mesh::pending::EscalationClass::Unclassified,
            steer: None,
        };
        let store = self.app.mesh.inbound_store().unwrap();
        store.upsert(record, SystemTime::now()).unwrap();
    }

    fn still_open(&self) -> bool {
        let store = self.app.mesh.inbound_store().unwrap();
        store.get(QUESTION).unwrap().is_some()
    }

    /// Publishes a share root holding `docs/notes.md`, as a running session
    /// would.
    fn share_root(&self, tag: &str) -> TempDir {
        let root = TempDir::new(&format!("{tag}-root"));
        let docs = root.path.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("notes.md"), NOTES).unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = root.path.clone();
        self.app.mesh.publish(snapshot);
        root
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

fn q3() -> RequestKey {
    RequestKey::Inbound(MessageId::new("q3"))
}

/// The area over the fixtures with the write box open on q3 and an answer
/// typed in it.
fn write_box_on_q3() -> State {
    let mut state = loaded(fixtures::view());
    state.focus(PopupFocus("q3".to_string()));
    state.on_key(PopupKey::Enter, &CX);
    for c in "soon".chars() {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        state.on_key(PopupKey::Text(key), &CX);
    }
    state
}

fn sent(state: &mut State) -> CoreJob {
    let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    match state.on_key(PopupKey::Text(ctrl_s), &CX) {
        PopupOutcome::Run(PopupJob::Core(job)) => job,
        _ => panic!("Ctrl+S sent nothing"),
    }
}

fn typed(state: &mut State, text: &str) {
    for c in text.chars() {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        state.on_key(PopupKey::Text(key), &CX);
    }
}

/// The attach box open on `QUESTION`, `text` written and `path` given as
/// its file.
fn attach_box_with(text: &str, path: &str) -> State {
    let mut state = loaded(fixtures::view_with(|view| {
        for request in &mut view.requests {
            if request.key == q3() {
                request.key = RequestKey::Inbound(MessageId::new(QUESTION));
            }
        }
    }));
    state.focus(PopupFocus(QUESTION.to_string()));
    state.on_key(PopupKey::Act('2'), &CX);
    typed(&mut state, text);
    state.on_key(PopupKey::Tab, &CX);
    typed(&mut state, path);
    state
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_attach_box_sends_its_file_with_the_answer() {
    let _guard = TestConfigDirGuard::new("answer-live-attach");
    let (node, stub) = Node::with_stub("answer-live-attach").await;
    let _root = node.share_root("answer-live-attach");
    node.escalate(
        &stub.destination_hex(),
        &stub.identity_hex(),
        a_minute_ago(),
    );
    let part = answer_attachment(&node.app, "docs/notes.md").unwrap().part;

    let job = sent(&mut attach_box_with("here", "docs/notes.md"));
    node.run(job).await.unwrap();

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
        (PeerKind::Reply, "here", Some(QUESTION))
    );
    assert_eq!(body.parts, [part]);
    assert!(!node.still_open());
    node.stop().await;
}

/// A file the share root does not hold fails the job with the attachment's
/// own refusal, and nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_attach_box_with_a_bad_path_fails_with_the_attachments_refusal() {
    let _guard = TestConfigDirGuard::new("answer-live-attach-bad");
    let (node, stub) = Node::with_stub("answer-live-attach-bad").await;
    let _root = node.share_root("answer-live-attach-bad");
    node.escalate(
        &stub.destination_hex(),
        &stub.identity_hex(),
        a_minute_ago(),
    );
    let refusal = answer_attachment(&node.app, "docs/missing.md")
        .err()
        .expect("the share root holds no docs/missing.md")
        .to_string();

    let job = sent(&mut attach_box_with("here", "docs/missing.md"));
    let error = node.run(job).await.err().expect("the file is missing");

    assert_eq!(error.to_string(), refusal);
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert!(node.still_open());
    node.stop().await;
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

/// The write box answers the question it opened on, with the highlight
/// moved to another row or the question gone from a reload; the core
/// refuses q3 as no open question here, and the area shows the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_write_box_sends_to_the_question_it_opened_on() {
    let _guard = TestConfigDirGuard::new("answer-live-captured");
    let node = Node::start("answer-live-captured").await;
    let refusal = no_open_question("q3").to_string();

    let mut moved = write_box_on_q3();
    let files = RowKey::Request(RequestKey::Inbound(MessageId::new("fr")));
    moved.hub.get_mut().select(&files);
    assert_eq!(moved.selected_key(), Some(files));
    let mut reloaded = write_box_on_q3();
    reloaded.set_data(Data {
        view: Box::new(fixtures::view_with(|view| {
            view.requests.retain(|request| request.key != q3());
        })),
        read_at: fixtures::now(),
        app: None,
    });

    for mut state in [moved, reloaded] {
        let error = node
            .run(sent(&mut state))
            .await
            .err()
            .expect("q3 was never filed");
        assert_eq!(error.to_string(), refusal);
        state.on_result(RunResult {
            output: String::new(),
            error: Some(error.to_string()),
            cancelled: false,
        });
        let banner = state.banner.as_ref().expect("the refusal is shown");
        assert_eq!(banner.paragraphs, vec![refusal.clone()]);
    }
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
