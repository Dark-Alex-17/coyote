#![cfg(unix)]

use super::super::actions::Target;
use super::super::tabs::files::downloaded_actions;
use super::*;
use crate::mesh::PEER_STALE_AFTER;
use crate::mesh::Rfc3339;
use crate::mesh::knocks::KNOCK_RECORD_VERSION;
use crate::mesh::pending::{INBOUND_RECORD_VERSION, PENDING_RECORD_VERSION, PendingRecord};
use crate::mesh::test_support::{
    FarewellTime, LeftMark, PeerSighting, TestNode, TestNodeHandle, TrustList, fake_hash,
    loopback_relay,
};
use crate::prompt::{PromptAnswer, ScriptedPrompter};
use crate::repl::mesh::{CoreCx, CoreOutcome};
use crate::utils::create_abort_signal;
use tokio::task::JoinHandle;

const TRUSTED: u8 = 0xa1;
const UNTRUSTED: u8 = 0xb1;
const LEFT: u8 = 0xc1;
const QUIET: u8 = 0xd1;
const KNOCKER: u8 = 0xe1;

/// The identity behind the session at `destination`.
fn identity(destination: u8) -> String {
    fake_hash(destination + 1)
}

fn session(destination: u8) -> SessionId {
    SessionId::new(&fake_hash(destination))
}

/// A running node installed in an app's slot: `TRUSTED` and `UNTRUSTED` online, `LEFT`
/// (a known identity) said goodbye, `QUIET` not heard for a while, and `KNOCKER` heard
/// only through its knock. The inbox holds a message from `LEFT`, a bulletin from
/// `UNTRUSTED` and a question from `TRUSTED` that waits in the inbound store; a question
/// to `UNTRUSTED` is open.
struct LiveSlot {
    app: AppState,
    node: TestNodeHandle,
    relay: JoinHandle<()>,
}

impl LiveSlot {
    async fn start(tag: &str) -> Self {
        let (addr, relay, _) = loopback_relay().await;
        let trust = TrustList::default()
            .destination(&fake_hash(TRUSTED), &identity(TRUSTED))
            .identity(&identity(LEFT), false);
        let node = TestNode::new(tag)
            .rnsd_port(addr.port())
            .prepare(move |paths| trust.write(&paths.config_dir))
            .start()
            .await;
        let app = AppState::test_default();
        app.mesh.install(node.runtime.clone()).unwrap();

        let now = SystemTime::now();
        let minute = Duration::from_secs(60);
        let peers = node.runtime.peers();
        let heard = [
            (TRUSTED, now),
            (UNTRUSTED, now),
            (LEFT, now - minute),
            (QUIET, now - PEER_STALE_AFTER - minute),
        ];
        for (destination, at) in heard {
            let sighting = PeerSighting {
                destination_hash: fake_hash(destination),
                identity_hash: identity(destination),
                name_hash: String::new(),
                public_key: None,
                display_name: None,
                protocol_version: 1,
            };
            peers.observe(sighting, at);
        }
        let farewell = FarewellTime::Arrived(now);
        let left = peers.mark_left(&fake_hash(LEFT), farewell);
        assert_eq!(left, LeftMark::Marked);

        let delivered = [
            ("m-left", PeerKind::Message, LEFT),
            ("b-untrusted", PeerKind::Bulletin, UNTRUSTED),
            ("q-trusted", PeerKind::Ask, TRUSTED),
        ];
        for (id, kind, from) in delivered {
            app.mesh.peer_inbox().deliver(message(id, kind, from));
        }
        let question = InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: "q-trusted".to_string(),
            peer_destination: fake_hash(TRUSTED),
            peer_identity: identity(TRUSTED),
            thread: "q-trusted".to_string(),
            question: "rebase first?".to_string(),
            envoy_question: "let them rebase?".to_string(),
            received_at: Rfc3339::at(now - 2 * minute),
            kind: InboundKind::Question,
            paths: Vec::new(),
            reason: String::new(),
            session_thread: String::new(),
            class: crate::mesh::pending::EscalationClass::Unclassified,
            steer: None,
        };
        let inbound = app.mesh.inbound_store().unwrap();
        inbound.upsert(question, now).unwrap();
        let knock = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(now - minute),
            identity_hash: identity(KNOCKER),
            destination_hash: fake_hash(KNOCKER),
            name_hash: String::new(),
            display_name: None,
            intro: Some("hello".to_string()),
            hops: 0,
        };
        let gate = node.runtime.knock_gate();
        gate.cache().append(knock, now).unwrap();
        let asked = PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: "s-untrusted".to_string(),
            peer_destination: fake_hash(UNTRUSTED),
            peer_identity: identity(UNTRUSTED),
            thread: "s-untrusted".to_string(),
            question: "are you on main?".to_string(),
            sent_at: Rfc3339::at(now),
            timeout_at: Rfc3339::at(now + 60 * minute),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            sent_by: SentBy::Human,
            profile: None,
        };
        app.mesh.correlations().open(asked).unwrap();
        Self { app, node, relay }
    }

    fn own_session(&self) -> SessionId {
        SessionId::new(&self.node.runtime.current_destination_hash())
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.relay.abort();
    }
}

fn message(id: &str, kind: PeerKind, from: u8) -> PeerMessage {
    PeerMessage::fixture()
        .with_message_id(id)
        .with_kind(kind)
        .with_source_destination(fake_hash(from))
        .with_source_identity(identity(from))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_people_received_requests_and_sent() {
    let mesh = LiveSlot::start("view-live-load").await;

    let view = load(&mesh.app).await.unwrap();

    assert!(view.on);
    let own = mesh.own_session();
    assert_eq!(view.me.this.as_ref().map(|this| &this.id), Some(&own));
    let sessions = [
        (own, Standing::Me, Presence::ThisSession),
        (session(TRUSTED), Standing::Trusted, Presence::Online),
        (session(UNTRUSTED), Standing::Untrusted, Presence::Online),
        (session(LEFT), Standing::Known, Presence::Left),
        (session(QUIET), Standing::Untrusted, Presence::Quiet),
        (session(KNOCKER), Standing::Untrusted, Presence::Unheard),
    ];
    for (id, standing, presence) in &sessions {
        let (_, row) = view
            .session(id)
            .unwrap_or_else(|| panic!("{id:?} is not in people"));
        assert_eq!(
            (row.standing, row.presence),
            (*standing, *presence),
            "{id:?}"
        );
    }
    let listed: usize = view.people.iter().map(|person| person.sessions.len()).sum();
    assert_eq!(
        (view.people.len(), listed),
        (sessions.len(), sessions.len())
    );

    let received: Vec<_> = view
        .received
        .iter()
        .map(|row| (row.id.clone(), row.from.clone(), row.kind))
        .collect();
    assert_eq!(
        received,
        [
            (
                MessageId::new("m-left"),
                session(LEFT),
                MessageKind::Message
            ),
            (
                MessageId::new("b-untrusted"),
                session(UNTRUSTED),
                MessageKind::Bulletin
            ),
        ]
    );
    assert!(view.received.iter().all(|row| row.new && row.model_unread));

    let requests: Vec<_> = view
        .requests
        .iter()
        .map(|request| (request.key.clone(), request.from.clone()))
        .collect();
    assert_eq!(
        requests,
        [
            (RequestKey::Knock(session(KNOCKER)), session(KNOCKER)),
            (
                RequestKey::Inbound(MessageId::new("q-trusted")),
                session(TRUSTED)
            ),
        ]
    );
    let contact = &view.requests[0].kind;
    assert!(matches!(contact, RequestKind::Contact { intro: Some(_) }));
    assert!(matches!(
        &view.requests[1].kind,
        RequestKind::Question { .. }
    ));

    let sent: Vec<_> = view
        .sent
        .iter()
        .map(|row| (row.id.clone(), row.to.clone(), row.kind, row.state))
        .collect();
    assert_eq!(
        sent,
        [(
            MessageId::new("s-untrusted"),
            session(UNTRUSTED),
            SentKind::Question,
            SentState::Open
        )]
    );
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_agrees_with_online_count_on_a_live_mesh() {
    let mesh = LiveSlot::start("view-live-online").await;

    let view = load(&mesh.app).await.unwrap();

    assert_eq!(view.online(), online_count(&mesh.app.mesh));
    assert_eq!(view.online(), 2);
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_lists_what_the_node_downloaded() {
    let mesh = LiveSlot::start("view-live-downloaded").await;
    let root = mesh.node.runtime.inbox_staging().root().to_path_buf();
    let folder = root.join(fake_hash(TRUSTED)).join("docs");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("notes.md"), "notes").unwrap();

    let view = load(&mesh.app).await.unwrap();

    assert_eq!(view.downloads, DownloadsRead::Whole);
    let downloaded: Vec<_> = view
        .downloaded
        .iter()
        .map(|file| (file.from.clone(), file.path.as_str(), file.size))
        .collect();
    assert_eq!(downloaded, [(session(TRUSTED), "docs/notes.md", 5)]);
    mesh.stop().await;
}

/// Runs the job the Downloaded view's `P` starts, on a fresh load of `app`'s view.
async fn run_purge(app: &AppState, prompter: &ScriptedPrompter) -> CoreOutcome {
    let view = load(app).await.unwrap();
    let target = Target {
        key: None,
        view: &view,
        now: SystemTime::now(),
    };
    let [purge] = downloaded_actions() else {
        panic!("the Downloaded view offers the purge alone");
    };
    let job = (purge.job)(&target).expect("the purge has a job");
    let abort = create_abort_signal();
    job(CoreCx {
        app,
        abort: &abort,
        prompter,
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_purge_job_with_nothing_downloaded_asks_nothing_and_removes_nothing() {
    let mesh = LiveSlot::start("view-live-purge-nothing").await;
    let root = mesh.node.runtime.inbox_staging().root().to_path_buf();
    std::fs::create_dir_all(&root).unwrap();
    let prompter = ScriptedPrompter::refusing();

    let outcome = run_purge(&mesh.app, &prompter).await;

    assert!(!outcome.text.plain().is_empty());
    assert!(outcome.warnings.is_empty());
    assert!(prompter.requests().is_empty());
    assert!(root.is_dir(), "the empty folder is left in place");
    mesh.stop().await;
}

/// Declining leaves every file where it was; agreeing empties the folder, and the
/// outcome names the folder it emptied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_purge_job_removes_the_downloads_only_once_agreed() {
    let mesh = LiveSlot::start("view-live-purge-staged").await;
    let root = mesh.node.runtime.inbox_staging().root().to_path_buf();
    let files = [
        root.join(fake_hash(TRUSTED)).join("docs").join("a.txt"),
        root.join("ab".repeat(16)).join("b.txt"),
    ];
    for file in &files {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "staged").unwrap();
    }
    let prompter = ScriptedPrompter::new(vec![
        PromptAnswer::Confirmed(false),
        PromptAnswer::Confirmed(true),
    ]);

    let declined = run_purge(&mesh.app, &prompter).await;
    assert_eq!(prompter.requests().len(), 1);
    assert!(files.iter().all(|file| file.is_file()), "{files:?}");

    let agreed = run_purge(&mesh.app, &prompter).await;
    assert_eq!(prompter.requests().len(), 2);
    assert!(!root.exists(), "the download folder is gone");
    let shown = root.display().to_string();
    assert!(agreed.text.plain().contains(&shown), "{}", agreed.text);
    assert!(!declined.text.plain().contains(&shown), "{}", declined.text);
    mesh.stop().await;
}

type Marks = (usize, usize, usize, Vec<(bool, bool)>);

fn marks(slot: &MeshSlot) -> Marks {
    let inbox = slot.peer_inbox();
    let view = inbox.human_view();
    let flags = (inbox.peek().iter())
        .map(|entry| (entry.new, entry.unread_by_model))
        .collect();
    (view.shown, view.unseen, view.unread_by_model, flags)
}

type Stored = (Vec<InboundRecord>, Vec<KnockRecord>, Vec<PendingRecord>);

fn stored(mesh: &LiveSlot) -> Stored {
    let now = SystemTime::now();
    let slot = &mesh.app.mesh;
    let correlations = slot.correlations().list();
    (
        slot.inbound_store().unwrap().list(now).unwrap(),
        mesh.node.runtime.pending_knocks(now).unwrap(),
        correlations.into_iter().map(|entry| entry.record).collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_moves_no_read_mark_and_prunes_nothing() {
    let mesh = LiveSlot::start("view-live-marks").await;
    let slot = &mesh.app.mesh;
    slot.peer_inbox().read_for_human();
    let late = message("m-late", PeerKind::Message, LEFT);
    slot.peer_inbox().deliver(late);
    let (marks_before, stored_before) = (marks(slot), stored(&mesh));
    let counts = (marks_before.0, marks_before.1, marks_before.2);
    assert_eq!(counts, (4, 1, 4));
    let lists = (&stored_before.0, &stored_before.1, &stored_before.2);
    assert_eq!((lists.0.len(), lists.1.len(), lists.2.len()), (1, 1, 1));

    load(&mesh.app).await.unwrap();

    assert_eq!(marks(slot), marks_before);
    assert_eq!(stored(&mesh), stored_before);
    let (unread, dropped) = slot.peer_inbox().read_for_model();
    assert_eq!((unread.len(), dropped), (4, 0));
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_inbound_store_fails_the_load() {
    let mesh = LiveSlot::start("view-live-bad-inbound").await;
    let path = mesh.app.mesh.inbound_store().unwrap().path().to_path_buf();
    std::fs::write(&path, "{this is not an inbound record\n").unwrap();

    assert!(load(&mesh.app).await.is_err());
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_knock_cache_fails_the_load() {
    let mesh = LiveSlot::start("view-live-bad-knocks").await;
    let path = mesh.node.runtime.knock_gate().cache().path().to_path_buf();
    std::fs::write(&path, "{this is not a knock record\n").unwrap();

    assert!(load(&mesh.app).await.is_err());
    mesh.stop().await;
}
