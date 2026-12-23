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

#[cfg(unix)]
mod live {
    use super::*;
    use crate::mesh::test_support::{
        PeerStub, StartedRuntime, started_runtime, started_runtime_on,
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
        preview_token_of(purge_inbox_files_confirm(root, &staged))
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
        };

        let (printed, outcome) =
            capture_core(pending_core(&cx, PendingList::Escalated, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(outcome.unwrap().text.plain().contains("q1"));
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
        };

        let (printed, outcome) = capture_core(broadcast_core(&cx, "hello", Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(!outcome.unwrap().text.plain().is_empty());
        stop(&app, started).await;
    }

    /// A token given for another list is refused and nothing is dismissed. With the
    /// listed token the core takes exactly what was listed: a question filed since stays
    /// open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn dismiss_all_core_takes_exactly_the_listed_questions_and_refuses_another_token() {
        let _guard = TestConfigDirGuard::new("messaging-core-dismiss-all");
        let (app, started) = app_with_node("messaging-core-dismiss-all").await;
        let (destination, identity) = ("12".repeat(16), "ef".repeat(16));
        file_question(&app, "q1", &destination, &identity);
        let (only_q1, q1_token) = listed_questions(&app);
        file_question(&app, "q2", &destination, &identity);
        let (listed, listed_token) = listed_questions(&app);
        file_question(&app, "q3", &destination, &identity);
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
        };

        for (questions, consent) in [
            (listed.clone(), Consent::Token(q1_token)),
            (only_q1, Consent::Token(listed_token.clone())),
            (listed.clone(), token()),
        ] {
            let (printed, refused) =
                capture_core(dismiss_all_core(&cx, questions, true, consent)).await;
            assert_eq!(printed, "");
            assert!(refused.is_err());
        }
        assert_eq!(open_ids(&app), ["q1", "q2", "q3"]);

        let (printed, outcome) = capture_core(dismiss_all_core(
            &cx,
            listed,
            true,
            Consent::Token(listed_token),
        ))
        .await;

        assert_eq!(printed, "");
        assert!(!outcome.unwrap().text.plain().is_empty());
        assert_eq!(open_ids(&app), ["q3"]);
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
        };

        let (printed, outcome) = capture_core(message_core(&cx, message, Consent::Yes)).await;

        assert_eq!(printed, "");
        assert!(!outcome.unwrap().text.plain().is_empty());
        assert_eq!(fx.stub.seen().len(), 1);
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
}
