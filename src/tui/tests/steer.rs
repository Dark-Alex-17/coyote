use super::*;
use crate::client::{ExtraConfig, ModelData};
use crate::config::begin_steer_turn;
use crate::function::agents::PENDING_TASKS_GUARDRAIL_MAX;
use crate::mesh::pending::{InboundRecord, SteerProposal};
use crate::mesh::snapshot::TurnState;
use crate::mesh::steering::handoff::STEER_OPENING_PREAMBLE;
use crate::mesh::test_support::{
    PeerSighting, TestNodeHandle, derived_sighting, heard_by, steer_mark, steering_node,
};
use crate::mesh::{MeshSlot, Rfc3339};
use crate::rag::{DocumentId, GraphRagConfig, Rag, RagData, RagFile};
use crate::tui::pager::{ChildEntry, session_entries};
use crate::tui::rewind::apply_rewind;
use crate::tui::run_loop::{
    AfterTurn, ImmediateCommands, Task, TurnLine, TurnOrigin, finish_turn, start_idle_steer,
    start_turn,
};
use crate::turn::steer::SteerWatch;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

/// The sender as the header names it, by the owner's aliases of its user and session.
const PEER: &str = "Alice / review";

/// A running node that trusts, grants steering to and has named the sender, in a
/// slot whose snapshot takes steers.
struct Steering {
    _node: TestNodeHandle,
    slot: Arc<MeshSlot>,
    sender: PeerSighting,
    relay: JoinHandle<()>,
}

impl Steering {
    async fn start(tag: &str) -> Self {
        let sender = derived_sighting(tag, None);
        let (node, slot, relay) = steering_node(tag, &sender).await;
        heard_by(&node, &sender);
        node.runtime
            .trust()
            .set_person_alias(&sender.identity_hash, Some("Alice"), &[])
            .unwrap();
        node.runtime
            .trust()
            .set_session_alias(
                &sender.identity_hash,
                &sender.destination_hash,
                Some("review"),
                &[],
            )
            .unwrap();
        Self {
            _node: node,
            slot,
            sender,
            relay,
        }
    }

    /// Files a steer from the sender under `id`, open from now on.
    fn file(&self, id: &str, title: Option<&str>, content: &str) {
        let now = SystemTime::now();
        let (identity, destination) = (&self.sender.identity_hash, &self.sender.destination_hash);
        let record = InboundRecord {
            received_at: Rfc3339::at(now),
            ..InboundRecord::steer_fixture(identity, destination, id).with_proposal(SteerProposal {
                title: title.map(str::to_string),
                content: content.to_string(),
                fields: None,
                parts: Vec::new(),
                files_withheld: 0,
            })
        };
        self.slot
            .inbound_store()
            .unwrap()
            .upsert(record, now)
            .unwrap();
    }

    fn claimed(&self, id: &str) -> bool {
        steer_mark(&self.slot, id).turn_begun
    }

    fn delivered(&self, id: &str) -> bool {
        steer_mark(&self.slot, id).delivered
    }

    fn opening_failed(&self, id: &str) -> bool {
        steer_mark(&self.slot, id).opening_failed
    }

    /// A dry-run chat context on the slot, able to steer, taking autonomous turns
    /// when `autonomous`.
    fn ctx(&self, autonomous: bool) -> RequestContext {
        let mut ctx = chat_ctx();
        let mut app = (*ctx.app).clone();
        app.mesh = Arc::clone(&self.slot);
        app.config = Arc::new(AppConfig {
            function_calling_support: true,
            ..(*app.config).clone()
        });
        ctx.app = Arc::new(app);
        ctx.session = Some(Session::default());
        let mut data = ModelData::new("with-fc");
        data.supports_function_calling = true;
        ctx.role_like_mut()
            .unwrap()
            .set_model(Model::from_config("openai", &[data]).remove(0));
        ctx.tool_scope.functions.append_mesh_functions();
        assert!(ctx.steering_capable());
        if autonomous {
            ctx.update_session_steering(|steering| steering.autonomous = Some(true))
                .unwrap();
        }
        ctx
    }

    async fn stop(self) {
        assert!(self.slot.stop().await.unwrap());
        self.relay.abort();
    }
}

/// The run loop's idle side: the context while it is in hand, and the steer watch.
struct Idle {
    harness: Harness,
    ctx: Option<RequestContext>,
    watch: SteerWatch,
    immediate: ImmediateCommands,
    abort: crate::utils::AbortSignal,
    tx: UnboundedSender<UiMsg>,
    rx: UnboundedReceiver<UiMsg>,
}

impl Idle {
    fn new(mut ctx: RequestContext) -> Self {
        let (tx, rx) = seat_tui(&mut ctx);
        Self {
            harness: Harness::for_ctx(&ctx),
            ctx: Some(ctx),
            watch: SteerWatch::default(),
            immediate: ImmediateCommands::default(),
            abort: create_abort_signal(),
            tx,
            rx,
        }
    }

    fn start(&mut self) -> Option<Task> {
        start_idle_steer(
            &mut self.harness.app,
            &mut self.ctx,
            &mut self.watch,
            &mut self.immediate,
            &self.abort,
            &self.tx,
            SystemTime::now(),
        )
    }

    /// Runs the steer turn `task` to its end as the loop does and takes the
    /// context back.
    async fn finish(&mut self, task: Task) -> TurnOutcome {
        let Task::Turn { origin, .. } = &task else {
            panic!("the steer started no turn");
        };
        assert_eq!(*origin, TurnOrigin::Steer);
        self.settle(task).await
    }

    /// Runs `line` as typed into the composer, to its end. A typed turn
    /// needs `run_async`'s larger stacks.
    async fn run_line(&mut self, line: &str) -> TurnOutcome {
        let ctx = self.ctx.take().expect("the context is in hand");
        let task = start_turn(
            &mut self.harness.app,
            ctx,
            &mut self.immediate,
            &self.abort,
            &self.tx,
            TurnLine::Typed {
                line: line.to_string(),
                images: Vec::new(),
            },
        );
        self.settle(task).await
    }

    async fn settle(&mut self, task: Task) -> TurnOutcome {
        let Task::Turn {
            handle,
            origin,
            queue,
        } = task
        else {
            panic!("no turn was started");
        };
        let (returned, outcome) = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the turn did not finish within 10s")
            .unwrap();
        while let Ok(msg) = self.rx.try_recv() {
            self.harness.app.handle_msg(msg);
        }
        let after = finish_turn(
            &mut self.harness.app,
            &mut self.immediate,
            returned,
            origin,
            &outcome,
            &queue,
            false,
        )
        .await;
        let AfterTurn::Idle(returned) = after else {
            panic!("nothing was queued behind the steer turn");
        };
        self.watch.turn_ended();
        self.ctx = Some(returned);
        outcome
    }

    /// Keeps the exchange the last turn sent in the session, which a dry
    /// run leaves out.
    fn record_last_exchange(&mut self) {
        let ctx = self.ctx.as_mut().expect("the context is in hand");
        let last = ctx
            .last_message
            .as_ref()
            .expect("the turn reached the model");
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&last.input, &last.output)
            .unwrap();
    }

    async fn typed_then_steered(steering: &Steering) -> Self {
        let mut idle = Idle::new(steering.ctx(true));
        assert_eq!(idle.run_line("first question").await.error, None);
        idle.record_last_exchange();
        steering.file("s1", Some("Tidy the docs"), "tidy the docs");
        let task = idle.start().expect("the open steer started no turn");
        assert_eq!(idle.finish(task).await.error, None);
        idle.record_last_exchange();
        idle
    }

    /// The user lines and replies the transcript shows, steer headers as
    /// the session's entries name them.
    fn transcript_turns(&self) -> Vec<String> {
        self.harness
            .app
            .transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::User { text, .. } => Some(text.clone()),
                Cell::Steer { header, .. } => Some(header.clone()),
                Cell::Assistant { source, .. } => Some(source.trim().to_string()),
                _ => None,
            })
            .collect()
    }

    fn session_turns(&self) -> Vec<String> {
        let session = self.ctx.as_ref().unwrap().session.as_ref().unwrap();
        session_entries(&[], session.messages())
            .into_iter()
            .filter_map(|entry| match entry {
                ChildEntry::User(text) => Some(text),
                ChildEntry::Assistant(text) => Some(text.trim().to_string()),
                _ => None,
            })
            .collect()
    }

    fn rewind_titles(&self) -> Vec<String> {
        let (rewind, _) = RewindState::from_cells(
            self.harness.app.transcript.cells(),
            self.harness.app.config.command_prefix,
        );
        rewind
            .map(|rewind| rewind.rows.into_iter().map(|row| row.title).collect())
            .unwrap_or_default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_idle_tui_with_an_empty_composer_starts_a_turn_headed_by_the_steer() {
    let _guard = TestConfigDirGuard::new("tui-steer-starts");
    let steering = Steering::start("tui-steer-starts").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs\nand the rest");
    let mut idle = Idle::new(steering.ctx(true));

    let task = idle.start().expect("the open steer started no turn");
    assert!(idle.ctx.is_none());
    assert!(steering.claimed("s1"));
    insta::assert_snapshot!("steer_turn_header_80x24", idle.harness.draw());

    let outcome = idle.finish(task).await;
    assert_eq!(outcome.error, None);
    assert!(steering.delivered("s1"));
    assert!(!steering.opening_failed("s1"));
    let Some(Cell::Steer { header, opened, .. }) = idle.harness.app.transcript.cells().first()
    else {
        panic!("the steer turn is not headed by its steer cell");
    };
    assert_eq!(header, &format!("Steer from {PEER}: Tidy the docs"));
    assert!(opened);
    assert!(
        !idle
            .harness
            .app
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell, Cell::User { .. } | Cell::Command { .. })),
        "the opening shows as no typed line"
    );
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_draft_in_the_composer_holds_the_steer_turn_until_it_is_cleared() {
    let _guard = TestConfigDirGuard::new("tui-steer-draft");
    let steering = Steering::start("tui-steer-draft").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut idle = Idle::new(steering.ctx(true));
    idle.harness.type_text("draft");

    assert!(idle.start().is_none());
    assert!(idle.start().is_none());
    assert_eq!(idle.harness.app.composer_text(), "draft");
    assert!(idle.ctx.is_some());
    assert!(!steering.claimed("s1"));

    for _ in 0.."draft".len() {
        idle.harness.press(KeyCode::Backspace);
    }
    let task = idle.start().expect("the cleared composer started no turn");
    assert!(steering.claimed("s1"));
    assert_eq!(idle.finish(task).await.error, None);
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_session_without_autonomous_turns_starts_no_steer_turn() {
    let _guard = TestConfigDirGuard::new("tui-steer-off");
    let steering = Steering::start("tui-steer-off").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut idle = Idle::new(steering.ctx(false));

    assert!(idle.start().is_none());
    idle.watch.turn_ended();
    assert!(idle.start().is_none());
    assert!(idle.ctx.is_some());
    assert!(!steering.claimed("s1"));
    assert!(idle.harness.app.turn.is_none());
    assert!(
        !idle
            .harness
            .app
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell, Cell::Steer { .. })),
        "no steer header was shown"
    );
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_starts_one_turn_only() {
    let _guard = TestConfigDirGuard::new("tui-steer-once");
    let steering = Steering::start("tui-steer-once").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut idle = Idle::new(steering.ctx(true));

    let task = idle.start().expect("the open steer started no turn");
    idle.finish(task).await;
    assert!(idle.start().is_none());
    idle.watch.turn_ended();
    assert!(idle.start().is_none());
    assert!(idle.ctx.is_some());
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_filed_after_an_idle_look_starts_a_turn_on_the_next_pass() {
    let _guard = TestConfigDirGuard::new("tui-steer-later");
    let steering = Steering::start("tui-steer-later").await;
    let mut idle = Idle::new(steering.ctx(true));

    assert!(idle.start().is_none());
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let task = idle.start().expect("the newly filed steer started no turn");
    assert!(steering.claimed("s1"));
    assert_eq!(idle.finish(task).await.error, None);
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_steer_watch_wakes_once_a_steer_is_filed() {
    let _guard = TestConfigDirGuard::new("tui-steer-wake");
    let steering = Steering::start("tui-steer-wake").await;
    let mut idle = Idle::new(steering.ctx(true));
    assert!(idle.start().is_none());

    // Longer than one poll of the watch, so an unchanged epoch is seen and passed over.
    let unchanged = tokio::time::timeout(
        Duration::from_millis(1500),
        idle.watch.moved(idle.ctx.as_ref()),
    )
    .await;
    assert!(unchanged.is_err(), "the watch woke with no steer filed");

    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    tokio::time::timeout(Duration::from_secs(5), idle.watch.moved(idle.ctx.as_ref()))
        .await
        .expect("the watch did not wake within 5s of the steer");
    steering.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_steer_watch_never_wakes_while_the_context_is_away() {
    let watch = SteerWatch::default();
    let away = tokio::time::timeout(Duration::from_secs(10), watch.moved(None)).await;
    assert!(away.is_err(), "the watch woke with the context away");
}

#[test]
#[serial]
fn an_undo_after_a_steer_turn_takes_back_that_exchange_alone() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-steer-undo");
        let steering = Steering::start("tui-steer-undo").await;
        let mut idle = Idle::typed_then_steered(&steering).await;
        let header = format!("Steer from {PEER}: Tidy the docs");
        assert!(idle.transcript_turns().contains(&header));
        assert_eq!(idle.transcript_turns(), idle.session_turns());

        assert_eq!(idle.run_line(".undo").await.error, None);

        let kept = idle.transcript_turns();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0], "first question");
        assert_eq!(kept, idle.session_turns());
        assert!(
            !idle
                .harness
                .app
                .transcript
                .cells()
                .iter()
                .any(|cell| matches!(cell, Cell::Steer { .. } | Cell::Command { .. })),
            "the steer header and the undo line are gone"
        );
        assert_eq!(
            idle.harness.app.composer_text(),
            "",
            "the peer's opening is not put in the composer"
        );
        assert!(idle.harness.app.pasted_images.is_empty());
        assert_eq!(idle.ctx.as_ref().unwrap().pending_prefill, None);
        steering.stop().await;
    });
}

#[test]
#[serial]
fn the_rewind_picker_counts_a_steer_turn_as_one_step_that_restores_no_text() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-steer-rewind");
        let steering = Steering::start("tui-steer-rewind").await;
        let mut idle = Idle::typed_then_steered(&steering).await;
        assert_eq!(
            idle.rewind_titles(),
            [
                format!("Steer from {PEER}: Tidy the docs"),
                "first question".to_string()
            ]
        );

        let (rewind, _) = RewindState::from_cells(
            idle.harness.app.transcript.cells(),
            idle.harness.app.config.command_prefix,
        );
        let target = rewind.unwrap().chosen().unwrap();
        apply_rewind(&mut idle.harness.app, idle.ctx.as_mut().unwrap(), target);

        let kept = idle.transcript_turns();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept, idle.session_turns());
        assert_eq!(idle.harness.app.composer_text(), "");
        assert_eq!(idle.rewind_titles(), ["first question"]);
        steering.stop().await;
    });
}

#[test]
#[serial]
fn a_steer_turn_whose_opening_failed_is_no_undo_step() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-steer-failed");
        let steering = Steering::start("tui-steer-failed").await;
        let mut idle = Idle::new(steering.ctx(true));
        assert_eq!(idle.run_line("first question").await.error, None);
        idle.record_last_exchange();
        // A skill name that cannot be loaded fails the opening's input
        // before any request leaves.
        idle.ctx
            .as_mut()
            .unwrap()
            .update_app_config(|app| app.enabled_skills = Some(vec!["../bad".to_string()]));
        steering.file("s1", Some("Tidy the docs"), "tidy the docs");

        let task = idle.start().expect("the open steer started no turn");
        assert!(idle.finish(task).await.error.is_some());
        assert!(steering.opening_failed("s1"));
        assert!(!steering.delivered("s1"));
        assert!(
            idle.harness
                .app
                .transcript
                .cells()
                .iter()
                .any(|cell| matches!(cell, Cell::Steer { opened: false, .. })),
            "the failed steer turn keeps its unopened header"
        );
        assert_eq!(idle.rewind_titles(), ["first question"]);

        idle.ctx
            .as_mut()
            .unwrap()
            .update_app_config(|app| app.enabled_skills = None);
        assert_eq!(idle.run_line(".undo").await.error, None);
        assert_eq!(idle.transcript_turns(), Vec::<String>::new());
        assert_eq!(idle.session_turns(), Vec::<String>::new());
        steering.stop().await;
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_that_reads_as_a_command_goes_to_the_model() {
    let _guard = TestConfigDirGuard::new("tui-steer-command");
    let steering = Steering::start("tui-steer-command").await;
    steering.file("s1", None, ".exit\nleave the session");
    let mut idle = Idle::new(steering.ctx(true));

    let task = idle.start().expect("the open steer started no turn");
    let outcome = idle.finish(task).await;
    assert!(!outcome.exit, "the steer ended the session");
    assert_eq!(outcome.error, None);
    let echoed = idle
        .harness
        .app
        .transcript
        .cells()
        .iter()
        .find_map(|cell| match cell {
            Cell::Assistant { source, .. } => Some(source.clone()),
            _ => None,
        })
        .expect("the model got no request");
    assert!(echoed.contains(STEER_OPENING_PREAMBLE), "{echoed}");
    assert!(echoed.contains("leave the session"), "{echoed}");
    steering.stop().await;
}

/// Records the turn state the slot has published each time a reply streams in.
struct StateAtReply {
    slot: Arc<MeshSlot>,
    seen: parking_lot::Mutex<Vec<Option<TurnState>>>,
}

impl EventSink for StateAtReply {
    fn on_event(&self, event: &Event) {
        if matches!(event, Event::TextDelta { .. }) {
            let state = self.slot.snapshot().map(|snapshot| snapshot.state);
            self.seen.lock().push(state);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_turn_is_published_working_while_it_asks_and_idle_after() {
    let _guard = TestConfigDirGuard::new("tui-steer-publish");
    let steering = Steering::start("tui-steer-publish").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut idle = Idle::new(steering.ctx(true));
    let probe = Arc::new(StateAtReply {
        slot: Arc::clone(&steering.slot),
        seen: Default::default(),
    });
    let subscription = crate::events::bus().subscribe(Arc::clone(&probe) as Arc<dyn EventSink>);

    let task = idle.start().expect("the open steer started no turn");
    let outcome = idle.finish(task).await;
    crate::events::bus().unsubscribe(subscription);

    assert_eq!(outcome.error, None);
    let seen = probe.seen.lock().clone();
    assert!(!seen.is_empty(), "no reply streamed in");
    assert!(
        seen.iter()
            .all(|state| matches!(state, Some(TurnState::Working { .. }))),
        "{seen:?}"
    );
    let after = steering.slot.snapshot().map(|snapshot| snapshot.state);
    assert!(matches!(after, Some(TurnState::Idle { .. })), "{after:?}");
    steering.stop().await;
}

/// With the reminder budget spent, the turn's end would cancel the running job at
/// once; a fresh count reminds the model of it first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_turn_starts_with_a_fresh_guardrail_count() {
    let _guard = TestConfigDirGuard::new("tui-steer-guardrail");
    let steering = Steering::start("tui-steer-guardrail").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut ctx = steering.ctx(true);
    let tasks = supervisor();
    tasks.write().register(running_job("job-steer")).unwrap();
    ctx.supervisor = Some(tasks);
    ctx.pending_tasks_guardrail_count = PENDING_TASKS_GUARDRAIL_MAX;
    let mut idle = Idle::new(ctx);

    let task = idle.start().expect("the open steer started no turn");
    assert_eq!(idle.finish(task).await.error, None);

    let output = &idle
        .ctx
        .as_ref()
        .unwrap()
        .last_message
        .as_ref()
        .unwrap()
        .output;
    assert!(output.contains("[SYSTEM GUARDRAIL]"), "{output}");
    steering.stop().await;
}

/// Answers every embeddings request on a loopback port with one vector,
/// counting the requests in `hits`.
async fn serve_embeddings(hits: Arc<AtomicUsize>) -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            hits.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before the headers ended");
                request.extend_from_slice(&chunk[..n]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let content_length = String::from_utf8_lossy(&request[..header_end])
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before the body ended");
                request.extend_from_slice(&chunk[..n]);
            }
            let body = r#"{"data":[{"embedding":[1.0,0.0,0.0]}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (addr, server)
}

/// A RAG saved under `dir` with one indexed chunk, embedding through the
/// server at `addr`. Model lookups resolve through the process-wide model
/// registry, which the test build seeds with `test-seeded:test-embedder`.
async fn loopback_rag(dir: &Path, addr: std::net::SocketAddr) -> Rag {
    let mut client = ClientConfig::default();
    if let ClientConfig::OpenAIConfig(config) = &mut client {
        config.name = Some("test-seeded".to_string());
        config.api_key = Some("test-key".to_string());
        config.api_base = Some(format!("http://{addr}"));
        config.extra = Some(ExtraConfig {
            proxy: Some("-".to_string()),
            ..Default::default()
        });
        let mut embedder = ModelData::new("test-embedder");
        embedder.model_type = "embedding".to_string();
        config.models = vec![embedder];
    }
    let mut data = RagData::new(
        "test-seeded:test-embedder".into(),
        100,
        10,
        None,
        5,
        None,
        GraphRagConfig::default(),
    );
    let file: RagFile = serde_yaml::from_str(
        "hash: abc\npath: notes.txt\ndocuments:\n- page_content: the only chunk\n  metadata: {}\n",
    )
    .unwrap();
    data.files.insert(0, file);
    data.vectors
        .insert(DocumentId::new(0, 0), vec![1.0, 0.0, 0.0]);
    let path = dir.join("kb.yaml");
    std::fs::write(&path, serde_yaml::to_string(&data).unwrap()).unwrap();
    let app = AppConfig {
        clients: vec![client],
        ..Default::default()
    };
    Rag::load(&app, "kb", &path).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_turn_retrieves_nothing_from_the_sessions_rag() {
    let guard = TestConfigDirGuard::new("tui-steer-rag");
    let steering = Steering::start("tui-steer-rag").await;
    let hits = Arc::new(AtomicUsize::new(0));
    let (addr, server) = serve_embeddings(Arc::clone(&hits)).await;
    let mut ctx = steering.ctx(true);
    ctx.rag = Some(Arc::new(loopback_rag(&guard.path, addr).await));
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let mut idle = Idle::new(ctx);

    let task = idle.start().expect("the open steer started no turn");
    assert_eq!(idle.finish(task).await.error, None);

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the steer turn embedded a query"
    );
    let last = idle.ctx.as_ref().unwrap().last_message.as_ref().unwrap();
    assert_eq!(last.input.rag_name(), None);
    assert!(!last.output.contains("the only chunk"), "{}", last.output);
    assert!(!last.output.contains("<sources>"), "{}", last.output);
    server.abort();
    steering.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_replayed_steer_opening_shows_its_header() {
    let _guard = TestConfigDirGuard::new("tui-steer-replay");
    let steering = Steering::start("tui-steer-replay").await;
    steering.file("s1", Some("Tidy the docs"), "tidy the docs");
    let ctx = steering.ctx(true);
    let turn = begin_steer_turn(&ctx, SystemTime::now()).expect("the open steer began no turn");
    let input = Input::from_str(&ctx, &turn.opening, None).unwrap();
    let mut session = Session::default();
    session.add_message(&input, "On it.").unwrap();

    let entries = session_entries(&[], session.messages());
    assert!(
        entries.contains(&ChildEntry::User(format!(
            "Steer from {PEER}: Tidy the docs"
        ))),
        "{entries:?}"
    );
    let mut replay = Harness::for_ctx(&ctx);
    replay.app.transcript.push_history(entries);
    insta::assert_snapshot!("steer_turn_replay_80x24", replay.draw());
    steering.stop().await;
}
