use super::*;
use crate::client::ModelData;
use crate::config::begin_steer_turn;
use crate::mesh::pending::{EscalationClass, InboundRecord, SteerMark, SteerProposal};
use crate::mesh::steering::SteerHandle;
use crate::mesh::steering::handoff::STEER_OPENING_PREAMBLE;
use crate::mesh::test_support::{
    PeerSighting, TestNode, TestNodeHandle, TrustList, derived_sighting, loopback_relay,
    snapshot_fixture,
};
use crate::mesh::{MeshSlot, Rfc3339};
use crate::tui::pager::{ChildEntry, session_entries};
use crate::tui::rewind::apply_rewind;
use crate::tui::run_loop::{
    AfterTurn, ImmediateCommands, SteerWatch, Task, TurnLine, TurnOrigin, finish_turn,
    start_idle_steer, start_turn,
};
use std::time::SystemTime;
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
        let (addr, relay, _) = loopback_relay().await;
        let sender = derived_sighting(tag, None);
        let trusted =
            TrustList::default().destination(&sender.destination_hash, &sender.identity_hash);
        let node = TestNode::new(tag)
            .rnsd_port(addr.port())
            .adjust(|config| config.steering.enabled = true)
            .prepare(move |paths| trusted.write(&paths.config_dir))
            .start()
            .await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(node.runtime.clone()).unwrap();
        node.runtime
            .trust()
            .grant_steering(&sender.identity_hash, None, SystemTime::now())
            .unwrap();
        node.runtime.peers().observe(
            PeerSighting {
                destination_hash: sender.destination_hash.clone(),
                identity_hash: sender.identity_hash.clone(),
                name_hash: sender.name_hash.clone(),
                public_key: None,
                display_name: None,
                protocol_version: 1,
            },
            SystemTime::now(),
        );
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
        let mut snapshot = snapshot_fixture();
        snapshot.steering.switch_on = true;
        snapshot.steering.capable = true;
        slot.publish(snapshot);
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
            id: id.to_string(),
            peer_identity: identity.clone(),
            peer_destination: destination.clone(),
            received_at: Rfc3339::at(now),
            class: EscalationClass::Proposal,
            steer: Some(SteerMark {
                handle: SteerHandle::mint(identity, destination, id).unwrap(),
                proposal: SteerProposal {
                    title: title.map(str::to_string),
                    content: content.to_string(),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
                turn_begun: false,
                delivered: false,
                opening_failed: false,
            }),
            ..InboundRecord::fixture()
        };
        self.slot
            .inbound_store()
            .unwrap()
            .upsert(record, now)
            .unwrap();
    }

    fn claimed(&self, id: &str) -> bool {
        self.mark(id).turn_begun
    }

    fn delivered(&self, id: &str) -> bool {
        self.mark(id).delivered
    }

    fn opening_failed(&self, id: &str) -> bool {
        self.mark(id).opening_failed
    }

    fn mark(&self, id: &str) -> SteerMark {
        let record = self.slot.inbound_store().unwrap().get(id).unwrap().unwrap();
        record.steer.unwrap()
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

    /// A typed exchange and then a steer turn, both kept in the session.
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

    /// The user lines and replies the session holds.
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
