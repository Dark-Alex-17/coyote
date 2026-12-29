#![cfg(unix)]

use super::super::test_support::{CX, loaded, select};
use super::super::{Data, RowKey, State};
use super::*;
use crate::mesh::message::PeerKind;
use crate::mesh::pending::INBOUND_RECORD_VERSION;
use crate::mesh::test_support::{
    PeerStub, StartedRuntime, TempDir, snapshot_fixture, started_runtime_on,
};
use crate::mesh::trust::TrustOptions;
use crate::mesh::{Rfc3339, parse_rfc3339};
use crate::prompt::ScriptedPrompter;
use crate::repl::mesh::{CoreCx, CoreOutcome};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::PopupJob;
use crate::tui::popups::{PopupKey, PopupOutcome};
use crate::utils::create_abort_signal;
use rns_transport::iface::tcp_server::TcpServer;
use serial_test::serial;

const REQUEST: &str = "a-1";

/// A node and a stub peer each trusting the other, the node's published
/// snapshot naming an empty workspace as the share root, and a request for
/// files from the stub waiting in the inbound store.
struct Asked {
    stub: PeerStub,
    started: StartedRuntime,
    app: AppState,
    _root: TempDir,
}

impl Asked {
    async fn start(tag: &str) -> Self {
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let started = started_runtime_on(tag, stub.port()).await;
        let runtime = started.runtime.clone();
        let app = AppState::test_default();
        app.mesh.install(runtime.clone()).unwrap();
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
        let root = TempDir::new(&format!("{tag}-root"));
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = root.path.clone();
        app.mesh.publish(snapshot);
        let now = SystemTime::now();
        let request = InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: REQUEST.to_string(),
            peer_destination: to,
            peer_identity: stub.identity_hex(),
            thread: REQUEST.to_string(),
            question: String::new(),
            envoy_question: String::new(),
            received_at: Rfc3339::at(now),
            kind: InboundKind::Access,
            paths: vec!["docs/plan.md".to_string()],
            reason: "for the review".to_string(),
            session_thread: String::new(),
            class: crate::mesh::pending::EscalationClass::Unclassified,
            steer: None,
        };
        app.mesh
            .inbound_store()
            .unwrap()
            .upsert(request, now)
            .unwrap();
        Self {
            stub,
            started,
            app,
            _root: root,
        }
    }

    /// The grant dialog open over the request, on the view the area loads.
    async fn granting(&self) -> State {
        let view = load(&self.app).await.unwrap();
        let row = RowKey::Request(RequestKey::Inbound(MessageId::new(REQUEST)));
        assert!(
            matches!(
                view.request(&RequestKey::Inbound(MessageId::new(REQUEST))),
                Some(Request {
                    kind: RequestKind::Files { .. },
                    ..
                })
            ),
            "{:?}",
            view.requests
        );
        let mut state = loaded(view);
        state.on_key(PopupKey::Tab, &CX);
        select(&mut state, &row);
        state.on_key(PopupKey::Enter, &CX);
        state
    }

    /// The job the grant dialog's option at `digit` runs, chosen through
    /// the keys on the view the area loads.
    async fn chosen(&self, digit: char) -> PopupJob {
        let mut state = self.granting().await;
        chosen_in(&mut state, digit)
    }

    async fn run(&self, job: PopupJob) -> anyhow::Result<CoreOutcome> {
        let PopupJob::Core(job) = job else {
            panic!("not a core job");
        };
        let abort = create_abort_signal();
        let prompter = ScriptedPrompter::refusing();
        job(CoreCx {
            app: &self.app,
            abort: &abort,
            prompter: &prompter,
        })
        .await
    }

    fn still_asked(&self) -> bool {
        self.app
            .mesh
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .iter()
            .any(|record| record.id == REQUEST)
    }

    /// The one reply the stub heard.
    fn heard(&self) -> String {
        let seen = self.stub.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].kind, PeerKind::Reply);
        seen[0].content.clone()
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
        self.stub.stop().await;
    }
}

fn chosen_in(state: &mut State, digit: char) -> PopupJob {
    match state.on_key(PopupKey::Act(digit), &CX) {
        PopupOutcome::Run(job @ PopupJob::Core(_)) => job,
        _ => panic!("option {digit} runs no core"),
    }
}

/// The view files the request under the id the store holds, which the
/// refusal the dialog runs finds and answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn refuse_in_the_grant_dialog_answers_the_request_the_view_lists() {
    let _guard = TestConfigDirGuard::new("requests-live-refuse");
    let asked = Asked::start("requests-live-refuse").await;

    let job = asked.chosen('7').await;
    asked.run(job).await.unwrap();

    assert!(!asked.heard().is_empty());
    assert!(!asked.still_asked());
    assert!(
        asked
            .started
            .runtime
            .serving()
            .grants()
            .list()
            .unwrap()
            .is_empty()
    );
    asked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_two_hour_grant_in_the_dialog_writes_a_grant_ending_then() {
    let _guard = TestConfigDirGuard::new("requests-live-grant");
    let asked = Asked::start("requests-live-grant").await;
    let before = SystemTime::now();

    let job = asked.chosen('2').await;
    asked.run(job).await.unwrap();

    let grants = asked.started.runtime.serving().grants().list().unwrap();
    let [grant] = grants.as_slice() else {
        panic!("one grant was written: {grants:?}");
    };
    assert_eq!(grant.id, REQUEST);
    let expires = parse_rfc3339(&grant.expires).unwrap();
    let two_hours = Duration::from_secs(2 * 3_600);
    let slack = Duration::from_secs(5);
    assert!(
        expires >= before + two_hours - slack && expires <= before + two_hours + slack,
        "{expires:?} is not about 2h after {before:?}"
    );
    assert!(!asked.heard().is_empty());
    assert!(!asked.still_asked());
    asked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_grant_dialog_grants_the_request_it_opened_on_once_the_highlight_moves() {
    let _guard = TestConfigDirGuard::new("requests-live-moved");
    let asked = Asked::start("requests-live-moved").await;
    let mut state = asked.granting().await;
    let opened_on = state.hub.get_mut().selected().cloned();
    let other = state
        .tree
        .visible(&state.folds)
        .map(|row| row.key.clone())
        .find(|key| Some(key) != opened_on.as_ref())
        .expect("a row besides the request");
    state.hub.get_mut().select(&other);
    assert_eq!(state.hub.get_mut().selected(), Some(&other));

    let job = chosen_in(&mut state, '2');
    asked.run(job).await.unwrap();

    let grants = asked.started.runtime.serving().grants().list().unwrap();
    let [grant] = grants.as_slice() else {
        panic!("one grant was written: {grants:?}");
    };
    assert_eq!(grant.id, REQUEST);
    asked.stop().await;
}

/// The dialog still grants the request it opened on after a reload drops
/// it, and the core's own refusal names that request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_grant_on_a_request_gone_since_the_dialog_opened_is_refused_by_the_core() {
    let _guard = TestConfigDirGuard::new("requests-live-gone");
    let asked = Asked::start("requests-live-gone").await;
    let mut state = asked.granting().await;
    assert!(
        asked
            .app
            .mesh
            .inbound_store()
            .unwrap()
            .remove(REQUEST)
            .unwrap()
    );
    let view = load(&asked.app).await.unwrap();
    assert!(view.requests.is_empty(), "{:?}", view.requests);
    state.set_data(Data {
        view: Box::new(view),
        read_at: SystemTime::now(),
        app: None,
    });

    let job = chosen_in(&mut state, '2');
    let Err(error) = asked.run(job).await else {
        panic!("the core granted a request that is gone");
    };
    let error = error.to_string();

    assert!(
        error.starts_with("No open access request has id "),
        "{error}"
    );
    assert!(error.contains(REQUEST), "{error}");
    asked.stop().await;
}
