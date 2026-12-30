#![cfg(unix)]

//! The area against a second session on a live mesh: what it sends lands as
//! the Inbox shows it, and what the area answers is what the verb answers.

use super::super::glyphs;
use super::super::test_support::{CX, loaded, select};
use super::super::tree::{RowKey, Tone};
use super::super::{Data, State, fixtures};
use super::{MessageId, load};
use crate::config::{AppState, CommandPrefix};
use crate::mesh::Rfc3339;
use crate::mesh::message::{PeerKind, PeerMessage};
use crate::mesh::pending::{INBOUND_RECORD_VERSION, InboundKind, InboundRecord};
use crate::mesh::test_support::{PeerStub, StartedRuntime, started_runtime_on};
use crate::mesh::trust::TrustOptions;
use crate::prompt::ScriptedPrompter;
use crate::repl::mesh::{Answering, Consent, CoreCx, answer_core, capture_core};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::{CoreJob, PopupJob};
use crate::tui::popups::{PopupFocus, PopupKey, PopupOutcome};
use crate::utils::create_abort_signal;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rns_transport::iface::tcp_server::TcpServer;
use serial_test::serial;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const MESSAGE: &str = "m-two";
const QUESTION: &str = "q-two";
const ANSWER: &str = "Yes, ship it.";

/// This session's node, joined to a stub standing in for the other session,
/// each trusting the other and the stub reachable.
struct Node {
    started: StartedRuntime,
    app: Arc<AppState>,
    stub: PeerStub,
}

impl Node {
    async fn start(tag: &str) -> Self {
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let started = started_runtime_on(tag, stub.port()).await;
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        let runtime = started.runtime.clone();
        stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
        stub.announce(Some("Stub")).await;
        let to = stub.destination_hex();
        stub.wait_to_be_filed(&runtime.peers(), &to).await;
        runtime
            .trust()
            .trust_destination(
                app.mesh.as_ref(),
                &to,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        stub.wait_until_reachable(&runtime).await;
        Self { started, app, stub }
    }

    /// A message from the other session reaching this one's inbox.
    fn deliver(&self) {
        let message = PeerMessage::fixture()
            .with_message_id(MESSAGE)
            .with_kind(PeerKind::Message)
            .with_source_destination(self.stub.destination_hex())
            .with_source_identity(self.stub.identity_hex());
        self.app.mesh.peer_inbox().deliver(message);
    }

    /// The other session's question `QUESTION`, passed on by the envoy.
    fn escalate(&self) {
        let record = InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: QUESTION.to_string(),
            peer_destination: self.stub.destination_hex(),
            peer_identity: self.stub.identity_hex(),
            thread: QUESTION.to_string(),
            question: "ship the release?".to_string(),
            envoy_question: "may they ship?".to_string(),
            received_at: Rfc3339::at(SystemTime::now() - Duration::from_secs(60)),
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

    /// The area loaded on what the node holds now.
    async fn area(&self) -> State {
        loaded(load(&self.app).await.unwrap())
    }

    /// What `job` shows as a pop-up's result: what it printed, then its text.
    async fn printed(&self, job: CoreJob) -> String {
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &self.app,
            abort: &abort,
            prompter: &ScriptedPrompter::refusing(),
        };
        let (mut printed, outcome) = capture_core(job(cx)).await;
        printed.push_str(&outcome.unwrap().text.render(CommandPrefix::Dot));
        printed
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn job_of(outcome: PopupOutcome) -> CoreJob {
    match outcome {
        PopupOutcome::Run(PopupJob::Core(job)) => job,
        _ => panic!("no core job was started"),
    }
}

/// Whether the Inbox row `key` carries the user's new mark and the
/// assistant's unread mark.
fn marks(state: &State, key: &RowKey) -> (bool, bool) {
    let row = state
        .tree
        .visible(&state.folds)
        .find(|row| row.key == *key)
        .unwrap_or_else(|| panic!("the Inbox lists no {key:?}"));
    let new = (glyphs::NEW.to_string(), Tone::New);
    (
        row.segments(false).contains(&new),
        row.tag.iter().any(|(text, _)| text == glyphs::MODEL_UNREAD),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn opening_a_message_from_another_session_clears_only_the_users_mark() {
    let _guard = TestConfigDirGuard::new("two-session-marks");
    let node = Node::start("two-session-marks").await;
    node.deliver();
    let key = RowKey::Received(MessageId::new(MESSAGE));

    let mut state = node.area().await;
    assert_eq!(marks(&state, &key), (true, true));
    select(&mut state, &key);
    let read = job_of(state.on_key(PopupKey::Enter, &CX));
    node.printed(read).await;

    state.set_data(Data {
        view: Box::new(load(&node.app).await.unwrap()),
        read_at: fixtures::now(),
        app: None,
    });
    assert_eq!(marks(&state, &key), (false, true));
    let flags: Vec<(bool, bool)> = (node.app.mesh.peer_inbox().peek().iter())
        .map(|entry| (entry.new, entry.unread_by_model))
        .collect();
    assert_eq!(flags, [(false, true)]);
    node.stop().await;
}

/// The same question asked twice, answered once through the area's write
/// box and once by the verb's core: both print the same and send the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_answer_through_the_answer_dialog_prints_what_envoy_answer_prints() {
    let _guard = TestConfigDirGuard::new("two-session-answer");
    let node = Node::start("two-session-answer").await;

    node.escalate();
    let mut state = node.area().await;
    state.focus(PopupFocus(QUESTION.to_string()));
    state.on_key(PopupKey::Enter, &CX);
    for c in ANSWER.chars() {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        state.on_key(PopupKey::Text(key), &CX);
    }
    let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    let on_screen = node
        .printed(job_of(state.on_key(PopupKey::Text(ctrl_s), &CX)))
        .await;
    assert!(!node.still_open());

    node.escalate();
    let destination = node.stub.destination_hex();
    let who = node.app.mesh.who(&node.stub.identity_hex(), &destination);
    let by_verb = node
        .printed(Box::new(move |cx| {
            Box::pin(async move {
                let answering = Answering::Peer(destination);
                answer_core(&cx, QUESTION, answering, &who, ANSWER, None, Consent::Yes).await
            })
        }))
        .await;
    assert!(!node.still_open());

    assert_eq!(on_screen, by_verb);
    let seen: Vec<_> = (node.stub.seen().iter())
        .map(|body| (body.kind, body.content.clone(), body.in_reply_to.clone()))
        .collect();
    let reply = (
        PeerKind::Reply,
        ANSWER.to_string(),
        Some(QUESTION.to_string()),
    );
    assert_eq!(seen, [reply.clone(), reply]);
    node.stop().await;
}
