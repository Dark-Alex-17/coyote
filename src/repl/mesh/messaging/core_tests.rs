use super::*;
use crate::repl::mesh::tests::inbound;
use std::pin::Pin;

fn inbox_message(id: &str) -> PeerMessage {
    PeerMessage::fixture()
        .with_content(format!("content of {id}"))
        .with_timestamp(0.0)
        .with_message_id(id.repeat(16))
}

fn token() -> Consent {
    Consent::Token("yes".to_string())
}

#[cfg(unix)]
fn preview_token_of(confirm: Confirm) -> String {
    match confirm {
        Confirm::Preview { token, .. } => token,
        _ => panic!("not a preview"),
    }
}

/// Runs `core` and checks it refused its consent with `refusal`, printing nothing.
async fn assert_refused(core: impl Future<Output = Result<CoreOutcome>>, refusal: &str) {
    let (printed, outcome) = capture_core(core).await;
    assert_eq!(printed, "");
    match outcome {
        Ok(outcome) => panic!("the consent was taken: {}", outcome.text),
        Err(err) => assert_eq!(err.to_string(), refusal),
    }
}

#[tokio::test]
async fn yes_or_no_cores_refuse_a_token_and_previewed_cores_a_plain_yes() {
    let app = AppState::test_with(|_| {});
    app.mesh.peer_inbox().deliver(inbox_message("m1"));
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let to = "12".repeat(16);
    let identity = "ef".repeat(16);
    let message = MessageToSend {
        target: &to,
        destination: &to,
        identity: &identity,
        first_contact: false,
        text: "hello",
        attachment: None,
    };
    let view = app.mesh.peer_inbox().human_view();

    for core in [
        Box::pin(show_inbox_core(&cx, token()))
            as Pin<Box<dyn Future<Output = Result<CoreOutcome>>>>,
        Box::pin(mark_inbox_read_core(&cx, token())),
        Box::pin(clear_inbox_core(&cx, view, token())),
        Box::pin(pending_core(&cx, PendingList::Asked, token())),
        Box::pin(sync_core(&cx, token())),
        Box::pin(broadcast_core(&cx, "hello", token())),
        Box::pin(message_core(&cx, message, token())),
        Box::pin(answer_core(
            &cx,
            "q1",
            Answering::Peer(to.clone()),
            "Ann",
            "yes",
            None,
            token(),
        )),
        Box::pin(dismiss_one_core(&cx, inbound("q1", ""), false, token())),
    ] {
        assert_refused(core, TOKEN_NOT_ASKED).await;
    }
    assert_refused(purge_inbox_files_core(&cx, Consent::Yes), TOKEN_NEEDED).await;
    assert_refused(
        dismiss_all_core(&cx, vec![inbound("q1", "")], false, Consent::Yes),
        TOKEN_NEEDED,
    )
    .await;

    assert_eq!(
        app.mesh.peer_inbox().human_view().shown,
        1,
        "the refused clear left the inbox as it was"
    );
}

#[tokio::test]
async fn show_inbox_core_returns_the_listing_instead_of_printing_it() {
    let app = AppState::test_with(|_| {});
    app.mesh.peer_inbox().deliver(inbox_message("m1"));
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let (printed, outcome) = capture_core(show_inbox_core(&cx, Consent::Yes)).await;

    assert_eq!(printed, "");
    let outcome = outcome.unwrap();
    assert!(
        outcome.text.plain().contains("content of m1"),
        "{}",
        outcome.text
    );
    assert!(outcome.warnings.is_empty());
}

#[tokio::test]
async fn mark_inbox_read_core_moves_the_users_mark_and_says_nothing() {
    let app = AppState::test_with(|_| {});
    let inbox = app.mesh.peer_inbox();
    inbox.deliver(inbox_message("m1"));
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let before = inbox.human_view();
    assert_eq!(before.unseen, 1);

    let (printed, outcome) = capture_core(mark_inbox_read_core(&cx, Consent::Yes)).await;

    assert_eq!(printed, "");
    let outcome = outcome.unwrap();
    assert!(outcome.text.plain().is_empty(), "{}", outcome.text);
    assert!(outcome.warnings.is_empty());
    let after = inbox.human_view();
    assert_eq!(after.unseen, 0);
    assert_eq!(after.unread_by_model, before.unread_by_model);
}

/// A message that lands after the question counted the view is neither cleared nor
/// hidden: the core takes the snapshot it was given, not the inbox as it is by then.
#[tokio::test]
async fn clear_inbox_core_takes_exactly_the_view_the_question_counted() {
    let app = AppState::test_with(|_| {});
    let inbox = app.mesh.peer_inbox();
    inbox.deliver(inbox_message("m1"));
    inbox.deliver(inbox_message("m2"));
    let view = inbox.human_view();
    assert!(matches!(clear_inbox_confirm(&view), Confirm::YesNo(_)));
    inbox.deliver(inbox_message("m3"));
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let (printed, outcome) = capture_core(clear_inbox_core(&cx, view, Consent::Yes)).await;

    assert_eq!(printed, "");
    assert!(!outcome.unwrap().text.plain().is_empty());
    let after = inbox.human_view();
    assert_eq!(
        (after.shown, after.unseen),
        (1, 1),
        "m3 stays shown and new"
    );
}

/// The purge walks the staging tree itself, so a peer directory no known session maps
/// to is still listed and counted even though the Downloaded view leaves it out.
#[test]
fn purge_question_counts_a_file_under_a_peer_dir_no_session_maps_to() {
    let tmp = crate::mesh::test_support::TempDir::new("purge-unknown-peer");
    let instance_id = "instance-a";
    let root = tmp.path.join(instance_id);
    let peer_dir = "ab".repeat(16);
    fs::create_dir_all(root.join(&peer_dir)).unwrap();
    fs::write(root.join(&peer_dir).join("notes.txt"), "notes").unwrap();
    let staged = staged_for_purge(&root, instance_id).unwrap().unwrap();

    let Confirm::Preview { text: dry_run, .. } = purge_inbox_files_confirm(&root, &staged, true)
    else {
        panic!("the dry run is a preview");
    };
    let Confirm::Preview { text: question, .. } = purge_inbox_files_confirm(&root, &staged, false)
    else {
        panic!("the purge question is a preview");
    };

    let listed = format!("{peer_dir}/notes.txt");
    assert!(dry_run.plain().contains(&listed), "{dry_run}");
    assert!(question.plain().contains("1 file"), "{question}");
}

/// The Downloaded view and the purge walk the staging tree separately, so on a tree of
/// plain files under peer directories both must find the same set. The fixture holds no
/// link, no `.tmp-` file and no file directly under the root: the purge lists those, as
/// it removes them, and the Downloaded view leaves them out.
#[test]
fn the_downloaded_view_and_the_purge_find_the_same_staged_files() {
    let tmp = crate::mesh::test_support::TempDir::new("purge-same-files");
    let root = tmp.path.join("instance-a");
    let (first, second) = ("ab".repeat(16), "cd".repeat(16));
    for (peer, rel) in [
        (&first, "a.txt"),
        (&first, "docs/sub/b.md"),
        (&second, "c.md"),
        (&second, "deep/er/still/d.bin"),
    ] {
        let path = root.join(peer).join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, rel).unwrap();
    }

    let walked = walk_staged(&root, DEFAULT_LIST_WALK_BOUND).unwrap();
    let listed = crate::mesh::inbox::InboxStaging::new(root.clone())
        .staged_files()
        .unwrap();

    let listed_paths: Vec<String> = listed
        .files
        .iter()
        .map(|file| format!("{}/{}", file.peer_dir, file.path))
        .collect();
    assert_eq!(walked.paths.len(), 4, "{:?}", walked.paths);
    assert_eq!(listed_paths, walked.paths);
    assert!(!walked.truncated && !listed.truncated);
}

#[cfg(unix)]
mod live {
    use super::*;
    use crate::mesh::envoy::EnvoySink;
    use crate::mesh::pending::{DEFAULT_COLLECT_TIMEOUT, PENDING_RECORD_VERSION};
    use crate::mesh::test_support::{
        PeerStub, RecordingEnvoy, StartedRuntime, started_runtime, started_runtime_on,
    };
    use crate::testing::TestConfigDirGuard;
    use rns_transport::iface::tcp_server::TcpServer;
    use serial_test::serial;

    /// An app with a running node installed; the node is joined to a relay no peer uses.
    async fn app_with_node(tag: &str) -> (Arc<AppState>, StartedRuntime) {
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        (app, started)
    }

    async fn stop(app: &AppState, started: StartedRuntime) {
        assert!(app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    fn file_question(app: &AppState, id: &str, destination: &str, identity: &str) {
        let now = SystemTime::now();
        app.mesh
            .inbound_store()
            .unwrap()
            .upsert(
                InboundRecord {
                    peer_destination: destination.to_string(),
                    peer_identity: identity.to_string(),
                    received_at: Rfc3339::at(now),
                    ..inbound(id, "")
                },
                now,
            )
            .unwrap();
    }

    fn open_ids(app: &AppState) -> Vec<String> {
        let mut ids: Vec<String> = app
            .mesh
            .inbound_store()
            .unwrap()
            .list(SystemTime::now())
            .unwrap()
            .into_iter()
            .map(|record| record.id)
            .collect();
        ids.sort();
        ids
    }

    fn listed_questions(app: &AppState) -> (Vec<InboundRecord>, String) {
        let now = SystemTime::now();
        let questions = escalated_questions(app, now).unwrap();
        let token = preview_token_of(dismiss_all_confirm(app, &questions, now));
        (questions, token)
    }

    fn purge_token(root: &Path, instance_id: &str) -> String {
        let staged = staged_for_purge(root, instance_id).unwrap().unwrap();
        preview_token_of(purge_inbox_files_confirm(root, &staged, true))
    }

    /// Opens a question this session asked `destination`, as `messaging sent` lists it.
    fn ask(app: &AppState, id: &str, destination: &str, identity: &str) -> Correlation {
        let now = SystemTime::now();
        app.mesh
            .correlations()
            .open(PendingRecord {
                version: PENDING_RECORD_VERSION,
                id: id.to_string(),
                peer_destination: destination.to_string(),
                peer_identity: identity.to_string(),
                thread: id.to_string(),
                question: "what now".to_string(),
                sent_at: Rfc3339::at(now),
                timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
                state: PendingState::Open,
                reply: None,
                kind: CorrelationKind::Ask,
                sent_by: SentBy::Human,
                profile: None,
            })
            .unwrap();
        app.mesh.correlations().get(id).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn pending_core_returns_the_listing_instead_of_printing_it() {
        let _guard = TestConfigDirGuard::new("messaging-core-pending");
        let (app, started) = app_with_node("messaging-core-pending").await;
        file_question(&app, "q1", &"12".repeat(16), &"ef".repeat(16));
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) =
            capture_core(pending_core(&cx, PendingList::Escalated, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(outcome.unwrap().text.plain().contains("q1"));
        stop(&app, started).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn pending_core_lists_the_asked_questions_instead_of_printing_them() {
        let _guard = TestConfigDirGuard::new("messaging-core-pending-asked");
        let (app, started) = app_with_node("messaging-core-pending-asked").await;
        ask(&app, "asked-1", &"12".repeat(16), &"ef".repeat(16));
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) =
            capture_core(pending_core(&cx, PendingList::Asked, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(outcome.unwrap().text.plain().contains("asked-1"));
        stop(&app, started).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn broadcast_core_returns_its_report_instead_of_printing_it() {
        let _guard = TestConfigDirGuard::new("messaging-core-broadcast");
        let (app, started) = app_with_node("messaging-core-broadcast").await;
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) = capture_core(broadcast_core(&cx, "hello", Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(!outcome.unwrap().text.plain().is_empty());
        stop(&app, started).await;
    }

    /// A token given for another list is refused, and so is the listed token once a
    /// question was filed since the list was shown; nothing is dismissed. A listed
    /// question closed since does not stop the others going.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn dismiss_all_core_refuses_once_a_question_was_filed_since_the_list() {
        let _guard = TestConfigDirGuard::new("messaging-core-dismiss-all");
        let (app, started) = app_with_node("messaging-core-dismiss-all").await;
        let (destination, identity) = ("12".repeat(16), "ef".repeat(16));
        file_question(&app, "q1", &destination, &identity);
        file_question(&app, "q2", &destination, &identity);
        let (before_filed, before_filed_token) = listed_questions(&app);
        file_question(&app, "q3", &destination, &identity);
        let (all, all_token) = listed_questions(&app);
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        for (questions, consent) in [
            (before_filed.clone(), Consent::Token(before_filed_token)),
            (before_filed, Consent::Token(all_token.clone())),
            (all.clone(), token()),
        ] {
            let (printed, refused) =
                capture_core(dismiss_all_core(&cx, questions, true, consent)).await;
            assert_eq!(printed, "");
            assert!(refused.is_err());
        }
        assert_eq!(open_ids(&app), ["q1", "q2", "q3"]);

        app.mesh.dismiss_inbound("q3", true).await.unwrap();
        let (_, outcome) =
            capture_core(dismiss_all_core(&cx, all, true, Consent::Token(all_token))).await;

        assert!(!outcome.unwrap().text.plain().is_empty());
        assert!(open_ids(&app).is_empty());
        stop(&app, started).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn dismiss_one_core_returns_its_line_instead_of_printing_it() {
        let _guard = TestConfigDirGuard::new("messaging-core-dismiss-one");
        let (app, started) = app_with_node("messaging-core-dismiss-one").await;
        file_question(&app, "q1", &"12".repeat(16), &"ef".repeat(16));
        let record = app
            .mesh
            .inbound_store()
            .unwrap()
            .get("q1")
            .unwrap()
            .unwrap();
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) =
            capture_core(dismiss_one_core(&cx, record, true, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(outcome.unwrap().text.plain().contains("q1"));
        assert!(open_ids(&app).is_empty());
        stop(&app, started).await;
    }

    /// The removal is refused while the tree holds more than the preview counted, or
    /// under a wrong token, and goes ahead with the token of the tree as it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn purge_core_refuses_a_token_of_files_no_longer_staged() {
        let _guard = TestConfigDirGuard::new("messaging-core-purge");
        let (app, started) = app_with_node("messaging-core-purge").await;
        let runtime = app.mesh.get().unwrap();
        let root = runtime.inbox_staging().root().to_path_buf();
        let instance_id = runtime.current_instance_id();
        fs::create_dir_all(root.join("peer")).unwrap();
        fs::write(root.join("peer").join("a.txt"), "a").unwrap();
        let counted = purge_token(&root, &instance_id);
        fs::write(root.join("peer").join("b.txt"), "b").unwrap();
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, stale) =
            capture_core(purge_inbox_files_core(&cx, Consent::Token(counted))).await;
        assert_eq!(printed, "");
        assert!(stale.is_err());
        let (printed, wrong) = capture_core(purge_inbox_files_core(&cx, token())).await;
        assert_eq!(printed, "");
        assert!(wrong.is_err());
        assert!(root.join("peer").join("a.txt").exists());
        assert!(root.join("peer").join("b.txt").exists());

        let counted = purge_token(&root, &instance_id);
        let (printed, fresh) =
            capture_core(purge_inbox_files_core(&cx, Consent::Token(counted))).await;

        assert_eq!(printed, "");
        assert!(!fresh.unwrap().text.plain().is_empty());
        assert!(!root.exists());
        stop(&app, started).await;
    }

    /// No question while nothing is staged; once files are, the question counts each
    /// of them, the one under a folder no known session is named for among them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn purge_question_is_none_until_something_is_staged_then_counts_it_all() {
        let _guard = TestConfigDirGuard::new("messaging-core-purge-question");
        let (app, started) = app_with_node("messaging-core-purge-question").await;
        let runtime = app.mesh.get().unwrap();
        let root = runtime.inbox_staging().root().to_path_buf();
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        assert!(purge_inbox_files_question(&cx).unwrap().is_none());
        fs::create_dir_all(&root).unwrap();
        assert!(purge_inbox_files_question(&cx).unwrap().is_none());

        let known = runtime.current_destination_hash();
        let unknown = "ab".repeat(16);
        assert!(runtime.peers().get(&unknown).is_none());
        fs::create_dir_all(root.join(&known).join("docs")).unwrap();
        fs::write(root.join(&known).join("docs").join("a.txt"), "a").unwrap();
        fs::create_dir_all(root.join(&unknown)).unwrap();
        fs::write(root.join(&unknown).join("b.txt"), "b").unwrap();

        let Some(Confirm::Preview { text, token }) = purge_inbox_files_question(&cx).unwrap()
        else {
            panic!("staged files are asked about with a preview");
        };
        assert!(text.plain().contains("2 files"), "{text}");
        assert_eq!(token, purge_token(&root, &runtime.current_instance_id()));
        stop(&app, started).await;
    }

    /// A node joined to a trusted stub that announced itself as `Stub`, as a send to a
    /// reachable session needs.
    struct Stubbed {
        stub: PeerStub,
        started: StartedRuntime,
        app: Arc<AppState>,
    }

    impl Stubbed {
        async fn new(tag: &str) -> Self {
            let stub =
                PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
            let started = started_runtime_on(tag, stub.port()).await;
            let runtime = started.runtime.clone();
            let app = AppState::test_with(|_| {});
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
            Self { stub, started, app }
        }

        async fn stop(self) {
            assert!(self.app.mesh.stop().await.unwrap());
            self.started.relay_handle.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn message_core_returns_the_sent_line_instead_of_printing_it() {
        let _guard = TestConfigDirGuard::new("messaging-core-send");
        let fx = Stubbed::new("messaging-core-send").await;
        let to = fx.stub.destination_hex();
        let identity = fx.stub.identity_hex();
        let message = MessageToSend {
            target: &to,
            destination: &to,
            identity: &identity,
            first_contact: false,
            text: "hello",
            attachment: None,
        };
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) = capture_core(message_core(&cx, message, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(!outcome.unwrap().text.plain().is_empty());
        assert_eq!(fx.stub.seen().len(), 1);
        fx.stop().await;
    }

    /// Files the row that says the session at `destination` still holds this one's reply
    /// code.
    fn file_reply_code(runtime: &MeshRuntime, destination: &str, identity: &str) {
        use crate::mesh::connects::{CONNECT_RECORD_VERSION, ConnectRecord, ConnectStore};
        use crate::mesh::invites::InviteScope;

        ConnectStore::new(runtime.cache_dir())
            .record(ConnectRecord {
                version: CONNECT_RECORD_VERSION,
                destination: destination.to_string(),
                identity: Some(identity.to_string()),
                scope: InviteScope::Session,
                created: Rfc3339::at(SystemTime::now()),
            })
            .unwrap();
    }

    /// A message delivered over a link is the session answering, so it ends the wait on
    /// the reply code and carries no warning about it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn message_core_delivered_directly_clears_the_reply_code_without_a_warning() {
        let _guard = TestConfigDirGuard::new("messaging-core-send-pending");
        let fx = Stubbed::new("messaging-core-send-pending").await;
        let to = fx.stub.destination_hex();
        let identity = fx.stub.identity_hex();
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        let message = MessageToSend {
            target: &to,
            destination: &to,
            identity: &identity,
            first_contact: false,
            text: "hello",
            attachment: None,
        };
        file_reply_code(&fx.started.runtime, &to, &identity);

        let (printed, outcome) = capture_core(message_core(&cx, message, Consent::Yes)).await;

        assert_eq!(printed, "");
        let warnings: Vec<String> = outcome
            .unwrap()
            .warnings
            .iter()
            .map(NoticeText::plain)
            .collect();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(fx.started.runtime.pending_connect(&to).is_none());
        assert_eq!(fx.stub.seen().len(), 1);
        fx.stop().await;
    }

    /// A session still holding this one's reply code turns the message down, so the error
    /// ends on a line saying why and how to send the code again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn message_core_refused_while_the_reply_code_waits_trails_the_refusal_note() {
        let _guard = TestConfigDirGuard::new("messaging-core-send-refused-pending");
        let fx = Stubbed::new("messaging-core-send-refused-pending").await;
        let runtime = fx.started.runtime.clone();
        fx.stub.know_identity(runtime.fingerprint());
        let to = fx.stub.destination_hex();
        let identity = fx.stub.identity_hex();
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        let message = MessageToSend {
            target: &to,
            destination: &to,
            identity: &identity,
            first_contact: false,
            text: "hello",
            attachment: None,
        };
        file_reply_code(&runtime, &to, &identity);

        let (printed, outcome) = capture_core(message_core(&cx, message, Consent::Yes)).await;

        assert_eq!(printed, "");
        let text = outcome
            .err()
            .expect("the session turned it down")
            .to_string();
        let who = crate::mesh::people::with_hash(&runtime.who_at(&to).to_string(), &to);
        assert!(
            text.ends_with(&format!(
                "\n{who} has not accepted your reply code yet, so they turn down what you send. Send them the reply code again: `.mesh connect <code>` with their invite code shows it again."
            )),
            "{text}"
        );
        assert!(runtime.pending_connect(&to).is_some());
        fx.stop().await;
    }

    /// A send that fails for any other reason while the reply code waits ends on the
    /// waiting note instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn message_core_failing_while_the_reply_code_waits_trails_the_waiting_note() {
        let _guard = TestConfigDirGuard::new("messaging-core-send-failed-pending");
        let fx = Stubbed::new("messaging-core-send-failed-pending").await;
        let runtime = fx.started.runtime.clone();
        let to = "ab".repeat(16);
        let identity = "cd".repeat(16);
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        let message = MessageToSend {
            target: &to,
            destination: &to,
            identity: &identity,
            first_contact: false,
            text: "hello",
            attachment: None,
        };
        file_reply_code(&runtime, &to, &identity);

        let (printed, outcome) = capture_core(message_core(&cx, message, Consent::Yes)).await;

        assert_eq!(printed, "");
        let text = outcome.err().expect("the send fails").to_string();
        let who = crate::mesh::people::with_hash(&fx.started.runtime.who_at(&to).to_string(), &to);
        assert!(
            text.ends_with(&format!(
                "\n{who} has not accepted your reply code yet, so they cannot hear you and this will not reach them. Send them the reply code again: `.mesh connect <code>` with their invite code shows it again."
            )),
            "{text}"
        );
        fx.stop().await;
    }

    /// The notice that says where the answer goes is printed while the core runs, before
    /// the send; the line it ends with comes back as its text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn answer_core_prints_its_progress_and_returns_the_answered_line() {
        let _guard = TestConfigDirGuard::new("messaging-core-answer");
        let fx = Stubbed::new("messaging-core-answer").await;
        let to = fx.stub.destination_hex();
        file_question(&fx.app, "q1", &to, &fx.stub.identity_hex());
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) = capture_core(answer_core(
            &cx,
            "q1",
            Answering::Peer(to.clone()),
            "Stub",
            "yes",
            None,
            Consent::Yes,
        ))
        .await;

        let text = outcome.unwrap().text.plain();
        assert!(text.contains("q1"), "{text}");
        assert!(!printed.is_empty());
        assert!(!printed.contains(&text), "{printed}");
        assert!(open_ids(&fx.app).is_empty());
        fx.stop().await;
    }

    /// A follow-up to a question this session asked goes as a reply to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn answer_core_sends_a_follow_up_to_an_own_question_as_its_reply() {
        let _guard = TestConfigDirGuard::new("messaging-core-follow-up-own");
        let fx = Stubbed::new("messaging-core-follow-up-own").await;
        let to = fx.stub.destination_hex();
        let correlation = ask(&fx.app, "asked-1", &to, &fx.stub.identity_hex());
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) = capture_core(answer_core(
            &cx,
            "asked-1",
            Answering::OwnQuestion(Box::new(correlation)),
            "Stub",
            "more",
            None,
            Consent::Yes,
        ))
        .await;

        let text = outcome.unwrap().text.plain();
        assert!(!printed.is_empty());
        assert!(!printed.contains(&text), "{printed}");
        let seen = fx.stub.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].kind, PeerKind::Reply);
        assert_eq!(seen[0].in_reply_to.as_deref(), Some("asked-1"));
        assert_eq!(seen[0].content, "more");
        fx.stop().await;
    }

    /// A follow-up to a thread whose reply already closed it goes as a new message into
    /// that thread.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn answer_core_sends_a_follow_up_to_a_closed_thread_into_that_thread() {
        let _guard = TestConfigDirGuard::new("messaging-core-follow-up-closed");
        let fx = Stubbed::new("messaging-core-follow-up-closed").await;
        let sent = SentThread {
            thread: "thread-1".to_string(),
            destination: fx.stub.destination_hex(),
            identity: fx.stub.identity_hex(),
            inferred: false,
        };
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &fx.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, outcome) = capture_core(answer_core(
            &cx,
            "thread-1",
            Answering::ClosedThread(sent),
            "Stub",
            "more",
            None,
            Consent::Yes,
        ))
        .await;

        let text = outcome.unwrap().text.plain();
        assert!(!printed.is_empty());
        assert!(!printed.contains(&text), "{printed}");
        let seen = fx.stub.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].kind, PeerKind::Message);
        assert_eq!(seen[0].thread.as_deref(), Some("thread-1"));
        assert_eq!(seen[0].content, "more");
        fx.stop().await;
    }

    /// An attached answer to a question the envoy holds is refused before any notice is
    /// printed, and the question stays open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn answer_core_refuses_an_attached_answer_the_envoy_holds_before_printing() {
        let _guard = TestConfigDirGuard::new("messaging-core-answer-held");
        let (app, started) = app_with_node("messaging-core-answer-held").await;
        let to = "12".repeat(16);
        file_question(&app, "q1", &to, &"ef".repeat(16));
        let envoy = RecordingEnvoy::new(true, true);
        *envoy.held.lock() = Some("q1".to_string());
        app.mesh.set_envoy(Arc::clone(&envoy) as Arc<dyn EnvoySink>);
        let bytes = b"notes".to_vec();
        let attachment = Attachment {
            part: RawPart::File {
                name: "notes.txt".to_string(),
                size: bytes.len() as u64,
                sha256: Sha256::digest(&bytes).into(),
                bytes: Some(bytes),
                reference: None,
            },
            name: "notes.txt".to_string(),
            size: 5,
            form: AttachForm::Inline,
        };
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let (printed, refused) = capture_core(answer_core(
            &cx,
            "q1",
            Answering::Peer(to),
            "Ann",
            "yes",
            Some(attachment),
            Consent::Yes,
        ))
        .await;

        assert_eq!(printed, "");
        assert!(refused.is_err());
        assert_eq!(open_ids(&app), ["q1"]);
        assert!(envoy.answers.lock().is_empty());
        stop(&app, started).await;
    }
}
