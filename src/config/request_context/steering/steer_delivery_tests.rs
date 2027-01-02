use super::*;
use crate::config::AppState;
use crate::config::Input;
use crate::config::RoleLike;
use crate::config::Wake;
use crate::config::WorkingMode;
use crate::config::mesh_snapshot::publish_mesh_snapshot;
use crate::config::request_context::AttachedSteers;
use crate::function::jobs::RingBuf;
use crate::function::user_interaction::USER_FUNCTION_PREFIX;
use crate::function::{ToolCall, eval_tool_calls};
use crate::graph::llm::CompletionRunner;
use crate::graph::llm::test_support::{boxed_completion, completion_runner};
use crate::mesh::MeshSlot;
use crate::mesh::Rfc3339;
use crate::mesh::idle::IdleSink;
use crate::mesh::pending::{InboundRecord, InboundStore, PENDING_TTL, SteerProposal};
use crate::mesh::snapshot::TurnState;
use crate::mesh::steering::answer;
use crate::mesh::steering::handoff::{STEER_HANDOFF_PREAMBLE, STEER_OPENING_PREAMBLE};
use crate::mesh::test_support::envoy_model::function_calling_model;
use crate::mesh::test_support::{
    PeerSighting, RecordingIdleSink, TestNode, TestNodeHandle, TrustList, derived_sighting,
    loopback_relay, steer_mark,
};
use crate::supervisor::Supervisor;
use crate::supervisor::mailbox::Inbox;
use crate::supervisor::notification::MID_TURN_REPLY_RULE;
use crate::supervisor::notification::{STEER_INSTRUCTION, SystemNotification};
use crate::supervisor::{
    AgentExitStatus, AgentHandle, AgentResult, JobHandle, JobResult, JobState, JobStatus,
};
use crate::turn::driver::TurnOutcome;
use crate::turn::{TurnDriver, TurnMode};
use crate::utils::create_abort_signal;
use anyhow::{Result, anyhow};
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::slice;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use std::time::SystemTime;
use tokio::task::JoinHandle;

/// The hashes a steer's sender announces under.
#[derive(Clone)]
struct Sender {
    identity: String,
    destination: String,
    name_hash: String,
}

impl Sender {
    fn derived(aspect: &str) -> Self {
        let sighting = derived_sighting(aspect, None);
        Self {
            identity: sighting.identity_hash,
            destination: sighting.destination_hash,
            name_hash: sighting.name_hash,
        }
    }

    /// Files this sender in the node's peer table, as its announce would.
    fn heard_by(&self, node: &TestNodeHandle) {
        crate::mesh::test_support::steering::heard_by(
            node,
            &PeerSighting {
                destination_hash: self.destination.clone(),
                identity_hash: self.identity.clone(),
                name_hash: self.name_hash.clone(),
                public_key: None,
                display_name: None,
                protocol_version: 1,
            },
        );
    }
}

struct SteeringSession {
    ctx: RequestContext,
    sender: Sender,
    node: TestNodeHandle,
    relay: JoinHandle<()>,
}

fn answer_tool() -> String {
    answer::declaration().name
}

/// Files a steer from `sender` under `id`, open from now on.
fn file_steer(mesh: &MeshSlot, sender: &Sender, id: &str, content: &str) -> SteerHandle {
    let now = SystemTime::now();
    let handle = SteerHandle::mint(&sender.identity, &sender.destination, id).unwrap();
    let record = InboundRecord {
        received_at: Rfc3339::at(now),
        ..InboundRecord::steer_fixture(&sender.identity, &sender.destination, id).with_proposal(
            SteerProposal {
                title: Some(format!("Title of {id}")),
                content: content.to_string(),
                fields: None,
                parts: Vec::new(),
                files_withheld: 0,
            },
        )
    };
    mesh.inbound_store().unwrap().upsert(record, now).unwrap();
    handle
}

impl SteeringSession {
    /// A sender heard by the node, trusted for its destination and granted steering.
    async fn start(tag: &str) -> Self {
        let sender = Sender::derived(tag);
        let trust = TrustList::default().destination(&sender.destination, &sender.identity);
        let session = Self::start_with(tag, sender, trust).await;
        session.sender.heard_by(&session.node);
        session
    }

    /// `sender` granted steering on a node that starts with `trust`, and heard only
    /// if the caller files it.
    async fn start_with(tag: &str, sender: Sender, trust: TrustList) -> Self {
        let (addr, relay, _) = loopback_relay().await;
        let node = TestNode::new(tag)
            .rnsd_port(addr.port())
            .adjust(|config| config.steering.enabled = true)
            .prepare(move |paths| trust.write(&paths.config_dir))
            .start()
            .await;
        node.runtime
            .trust()
            .grant_steering(&sender.identity, None, SystemTime::now())
            .unwrap();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        ctx.ui = Arc::new(crate::turn::SilentSink);
        ctx.model = function_calling_model();
        ctx.tool_scope.functions.append_mesh_functions();
        ctx.app.mesh.install(node.runtime.clone()).unwrap();
        publish_mesh_snapshot(&ctx, TurnState::idle_now());
        Self {
            ctx,
            sender,
            node,
            relay,
        }
    }

    fn file_steer(&self, id: &str, content: &str) -> SteerHandle {
        file_steer(&self.ctx.app.mesh, &self.sender, id, content)
    }

    fn close_steer(&self, id: &str) {
        assert!(
            self.ctx
                .app
                .mesh
                .inbound_store()
                .unwrap()
                .remove(id)
                .unwrap()
        );
    }

    fn unhanded(&self) -> Vec<SteerHandle> {
        self.ctx
            .unhanded_steers(SystemTime::now())
            .into_iter()
            .map(|steer| steer.handle)
            .collect()
    }

    fn publish_switch(&self, on: bool) {
        let mut snapshot = self.ctx.mesh_snapshot(TurnState::idle_now());
        snapshot.steering.switch_on = on;
        self.ctx.app.mesh.publish(snapshot);
    }

    async fn stop(self) {
        assert!(self.ctx.app.mesh.stop().await.unwrap());
        self.relay.abort();
    }
}

/// The text a request built from `input` sends as the user's message.
fn sent(input: &Input) -> String {
    input.message_content().to_text()
}

/// Commits what the last tool round attached, as the driver does once the request
/// carrying that round's results is accepted.
fn commit_tool_round(ctx: &RequestContext) {
    let mut input = Input::from_str(ctx, "next", None).unwrap();
    ctx.carry_steer_handoffs(&mut input);
    ctx.commit_steer_handoffs(&input);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_steer_is_handed_to_the_model_once() {
    let session = SteeringSession::start("rc-steer-once").await;
    let handle = session.file_steer("s1", "tidy-the-docs-probe");

    assert_eq!(session.unhanded(), slice::from_ref(&handle));
    let handed = session.ctx.hand_over_steers(SystemTime::now());

    assert_eq!(handed.len(), 1);
    assert!(
        handed[0].as_notification().contains("tidy-the-docs-probe"),
        "{}",
        handed[0].as_notification()
    );
    assert!(session.unhanded().is_empty());
    assert!(session.ctx.hand_over_steers(SystemTime::now()).is_empty());
    assert!(
        !session.ctx.steers_handed.lock().contains(&handle),
        "attached is not handed"
    );

    commit_tool_round(&session.ctx);
    assert!(session.ctx.steers_handed.lock().contains(&handle));
    session.ctx.release_steer_handoffs();
    assert!(session.unhanded().is_empty());
    assert!(session.ctx.hand_over_steers(SystemTime::now()).is_empty());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handed_steer_is_not_handed_again_after_leaving_an_agent() {
    let mut session = SteeringSession::start("rc-steer-exit").await;
    session.file_steer("s1", "exit-probe");
    assert_eq!(session.ctx.hand_over_steers(SystemTime::now()).len(), 1);

    let app = Arc::clone(&session.ctx.app.config);
    session.ctx.exit_agent(&app).unwrap();

    assert!(session.unhanded().is_empty());
    assert!(session.ctx.hand_over_steers(SystemTime::now()).is_empty());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_steer_is_offered_with_the_switch_off_or_to_a_context_that_cannot_take_one() {
    let mut session = SteeringSession::start("rc-steer-gates").await;
    let handle = session.file_steer("s1", "gated");
    assert_eq!(session.unhanded(), slice::from_ref(&handle));

    session.publish_switch(false);
    assert!(session.unhanded().is_empty(), "the switch is off");
    session.publish_switch(true);
    assert_eq!(session.unhanded(), slice::from_ref(&handle));

    session.ctx.working_mode = WorkingMode::Cmd;
    assert_eq!(
        session.unhanded(),
        slice::from_ref(&handle),
        "a top-level headless run takes it"
    );
    session.ctx.working_mode = WorkingMode::Repl;
    session.ctx.current_depth = 1;
    session.ctx.self_agent_id = Some("child-1".into());
    assert!(session.unhanded().is_empty(), "a child");
    assert!(session.ctx.hand_over_steers(SystemTime::now()).is_empty());
    assert!(session.ctx.steers_handed.lock().is_empty());
    session.stop().await;
}

/// The sender rotated onto a new key under an instance whose old key still holds a
/// trusted destination. Eligibility only asks the trust list, which passes the new
/// key's grant for all destinations; the origin check sees the collision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_whose_sender_collides_with_another_trusted_key_is_held_back() {
    let holder = Sender::derived("rc-steer-rotated");
    let rotated = Sender::derived("rc-steer-rotated");
    assert_eq!(holder.name_hash, rotated.name_hash);
    let trust = TrustList::default()
        .destination(&holder.destination, &holder.identity)
        .identity(&rotated.identity, true);
    let session = SteeringSession::start_with("rc-steer-rotated", rotated, trust).await;
    session.sender.heard_by(&session.node);
    let handle = session.file_steer("s1", "rotated");
    assert_eq!(session.unhanded(), slice::from_ref(&handle));

    session.node.runtime.trust().set_collision_protection(true);

    let now = SystemTime::now();
    assert!(session.ctx.app.mesh.open_steers(now).is_empty());
    assert!(session.unhanded().is_empty());
    assert!(session.ctx.hand_over_steers(now).is_empty());
    assert!(!session.ctx.steers_handed.lock().contains(&handle));
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_whose_origin_cannot_be_resolved_waits_until_its_sender_is_heard() {
    let sender = Sender::derived("rc-steer-unheard");
    let trust = TrustList::default().destination(&sender.destination, &sender.identity);
    let session = SteeringSession::start_with("rc-steer-unheard", sender, trust).await;
    let handle = session.file_steer("s1", "unheard");

    assert!(
        session
            .ctx
            .app
            .mesh
            .open_steers(SystemTime::now())
            .is_empty()
    );
    assert!(session.unhanded().is_empty());
    assert!(session.ctx.hand_over_steers(SystemTime::now()).is_empty());

    session.sender.heard_by(&session.node);
    assert_eq!(session.unhanded(), [handle]);
    session.stop().await;
}

/// A trusted, granted sender the node has never heard proves no origin, so its steer
/// stays out of every route while a heard sender's steers go through each one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_route_hands_over_or_answers_a_steer_whose_origin_is_unproven() {
    let proven = Sender::derived("rc-steer-routes");
    let unproven = Sender::derived("rc-steer-routes-unheard");
    let trust = TrustList::default()
        .destination(&proven.destination, &proven.identity)
        .destination(&unproven.destination, &unproven.identity);
    let mut session = SteeringSession::start_with("rc-steer-routes", proven, trust).await;
    session.sender.heard_by(&session.node);
    session
        .node
        .runtime
        .trust()
        .grant_steering(&unproven.identity, None, SystemTime::now())
        .unwrap();
    let mesh = Arc::clone(&session.ctx.app.mesh);
    let held = file_steer(&mesh, &unproven, "u1", "unproven-probe");

    assert_eq!(session.ctx.wake_reason(), None, "wait wake-up");
    session.file_steer("p1", "preamble-probe");
    assert_eq!(session.ctx.wake_reason(), Some(Wake::Steer));

    let mut first = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut first);
    let text = sent(&first);
    assert!(text.contains("preamble-probe"), "{text}");
    assert!(!text.contains("unproven-probe"), "preamble: {text}");

    session.file_steer("p2", "round-probe");
    let steers = tool_round_steers(&mut session.ctx).await;
    let [steer] = &steers[..] else {
        panic!("tool round: {steers:?}");
    };
    assert!(steer.contains("round-probe"), "{steer}");

    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let turn_steer = session.file_steer("p3", "turn-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    assert_eq!(turn.handle, turn_steer);
    let opening = turn.into_input(&session.ctx).unwrap();
    assert!(
        !crate::config::steer_turn_ready(&session.ctx, SystemTime::now()),
        "autonomous turn"
    );
    assert!(crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).is_none());

    let answer = |steer: String| json!({"steer": steer, "answer": "yes"});
    let handed_here = |handle: &SteerHandle| session.ctx.steer_shown_here(handle);
    let not_open = answer::handle(&mesh, &answer("not a handle".into()), handed_here).await;
    let refused = answer::handle(&mesh, &answer(held.to_string()), handed_here).await;
    assert_eq!(refused, not_open, "answer handler");
    assert_eq!(refused["status"], "error");
    assert!(mesh.inbound_store().unwrap().get("u1").unwrap().is_some());
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    assert!(
        input.declared_function_names().contains(&answer_tool()),
        "the proven steers keep the answer tool declared"
    );

    session.ctx.commit_steer_handoffs(&first);
    commit_tool_round(&session.ctx);
    session.ctx.commit_steer_handoffs(&opening);
    assert!(!session.ctx.steers_handed.lock().contains(&held));
    assert_eq!(session.ctx.steers_handed.lock().len(), 3);
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_hands_the_turn_back_once_for_a_steer_filed_since_the_last_look() {
    let session = SteeringSession::start("rc-steer-wait").await;
    assert_eq!(session.ctx.wake_reason(), None);

    session.file_steer("s1", "wake-up");
    assert_eq!(session.ctx.wake_reason(), Some(Wake::Steer));
    assert_eq!(
        session.ctx.wake_reason(),
        Some(Wake::Steer),
        "nothing was handed yet"
    );
    session
        .ctx
        .notification_queue
        .push(SystemNotification::user_message("typed"));
    assert_eq!(
        session.ctx.wake_reason(),
        Some(Wake::UserMessage),
        "the user's message comes first"
    );
    session
        .ctx
        .notification_queue
        .take_where(|note| matches!(note, SystemNotification::UserMessage { .. }));

    assert_eq!(session.ctx.hand_over_steers(SystemTime::now()).len(), 1);
    assert_eq!(session.ctx.wake_reason(), None, "an attached steer");

    session.close_steer("s1");
    assert_eq!(session.ctx.wake_reason(), None);
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_tool_is_declared_only_while_an_eligible_steer_is_open() {
    let mut session = SteeringSession::start("rc-steer-declare").await;
    let tool = answer_tool();
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    let declared = |session: &mut SteeringSession, input: &Input| {
        session.ctx.before_chat_completion(input).unwrap();
        session.ctx.declared_function_names.contains(&tool)
    };

    session.ctx.apply_steering(&mut input);
    assert!(!declared(&mut session, &input));
    assert!(
        session
            .ctx
            .declared_function_names
            .contains("mesh__check_inbox")
    );

    session.file_steer("s1", "declare-probe");
    session.ctx.apply_steering(&mut input);
    assert!(declared(&mut session, &input));
    assert_eq!(input.text(), "hi");
    let first = sent(&input);
    assert_eq!(first.matches("declare-probe").count(), 1, "{first}");

    session.ctx.apply_steering(&mut input);
    assert!(
        declared(&mut session, &input),
        "a handed steer is still open"
    );
    assert_eq!(sent(&input), first, "an attached steer is not added again");
    session.ctx.release_steer_handoffs();
    session.ctx.apply_steering(&mut input);
    assert_eq!(
        sent(&input),
        first,
        "a steer pending on the input is not added again"
    );

    session.publish_switch(false);
    session.ctx.apply_steering(&mut input);
    assert!(
        !declared(&mut session, &input),
        "the sender lost eligibility"
    );
    session.publish_switch(true);
    session.ctx.apply_steering(&mut input);
    assert!(declared(&mut session, &input));

    session.close_steer("s1");
    session.ctx.apply_steering(&mut input);
    assert!(!declared(&mut session, &input), "the steer closed");

    session.file_steer("s2", "child-probe");
    session.ctx.current_depth = 1;
    session.ctx.self_agent_id = Some("child-1".into());
    session.ctx.apply_steering(&mut input);
    assert!(!declared(&mut session, &input), "never for a child");
    session.stop().await;
}

const NO_HUMAN_NOTE: &str = "No human is available right now";
const LEAVE_IT_FOR_THE_USER: &str = "or leave it for the user to answer";

fn user_tools(input: &Input) -> Vec<String> {
    let mut names: Vec<String> = input
        .declared_function_names()
        .into_iter()
        .filter(|name| name.starts_with(USER_FUNCTION_PREFIX))
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn with_no_human_a_request_carrying_a_steer_declares_no_user_tool() {
    let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, true);
    let mut session = SteeringSession::start("rc-steer-headless").await;
    session
        .ctx
        .tool_scope
        .functions
        .append_user_interaction_functions();

    let mut idle = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut idle);
    assert!(!user_tools(&idle).is_empty(), "no steer is open");

    session.file_steer("s1", "headless-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    assert_eq!(user_tools(&input), Vec::<String>::new());
    assert!(input.declared_function_names().contains(&answer_tool()));
    let text = sent(&input);
    assert!(text.contains("headless-probe"), "{text}");
    assert!(text.contains(NO_HUMAN_NOTE), "{text}");
    assert!(text.contains(LEAVE_IT_FOR_THE_USER), "{text}");
    session.ctx.release_steer_handoffs();

    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    assert!(turn.opening.contains(NO_HUMAN_NOTE), "{}", turn.opening);
    let mut opening = turn.into_input(&session.ctx).unwrap();
    assert!(!user_tools(&opening).is_empty());
    session.ctx.apply_steering(&mut opening);
    assert_eq!(user_tools(&opening), Vec::<String>::new());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn with_a_human_present_a_request_carrying_a_steer_keeps_the_user_tools() {
    let _acp_off = crate::testing::AtomicFlagGuard::set(&crate::utils::ACP_SERVER, false);
    let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, false);
    let mut session = SteeringSession::start("rc-steer-human").await;
    session
        .ctx
        .tool_scope
        .functions
        .append_user_interaction_functions();
    let mut idle = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut idle);
    let all = user_tools(&idle);
    assert!(!all.is_empty());

    session.file_steer("s1", "human-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);

    assert_eq!(user_tools(&input), all);
    let text = sent(&input);
    assert!(text.contains("human-probe"), "{text}");
    assert!(!text.contains(NO_HUMAN_NOTE), "{text}");
    session.stop().await;
}

/// A steer that reaches the model mid-turn, beside a tool result, withdraws the
/// `user__*` tools from every later request of that turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn with_no_human_a_steer_handed_mid_turn_withdraws_the_user_tools_from_later_rounds() {
    let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, true);
    let mut session = SteeringSession::start("rc-steer-headless-turn").await;
    session
        .ctx
        .tool_scope
        .functions
        .append_user_interaction_functions();
    let sender = session.sender.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let mut runner = completion_runner(move |input, ctx, _abort| {
        let round = seen.fetch_add(1, Ordering::SeqCst) + 1;
        match round {
            1 => {
                assert!(!user_tools(input).is_empty(), "no steer is open yet");
                file_steer(&ctx.app.mesh, &sender, "s1", "mid-turn-probe");
            }
            2 => {
                assert_eq!(user_tools(input), Vec::<String>::new());
                let (steers, _) = delivered_steers(input);
                assert_eq!(steers.len(), 1, "{steers:?}");
                assert!(steers[0].contains(NO_HUMAN_NOTE), "{}", steers[0]);
                assert!(steers[0].contains(LEAVE_IT_FOR_THE_USER), "{}", steers[0]);
            }
            _ => {
                assert_eq!(user_tools(input), Vec::<String>::new());
                return boxed_completion(async { Ok(("done".to_string(), vec![])) });
            }
        }
        boxed_completion(async move {
            let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
            let results = eval_tool_calls(ctx, vec![call]).await?;
            Ok((String::new(), results))
        })
    });
    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    let mut driver = TurnDriver {
        runner: &mut runner,
        mode: TurnMode::Repl,
    };

    tokio::time::timeout(
        Duration::from_secs(10),
        driver.run_turn(&mut session.ctx, create_abort_signal(), input, false, None),
    )
    .await
    .expect("the three-round turn did not finish within 10s")
    .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    session.stop().await;
}

/// With no human present, a steer the model was handed and left stays filed for the
/// owner, unanswered, across a restart, until it expires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn with_no_human_a_steer_the_model_leaves_stays_filed_for_the_owner_across_a_restart() {
    let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, true);
    let mut session = SteeringSession::start("rc-steer-headless-left").await;
    let handle = session.file_steer("s1", "left-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    assert!(sent(&input).contains("left-probe"));
    session.ctx.commit_steer_handoffs(&input);
    session.ctx.release_steer_handoffs();
    assert!(session.ctx.steers_handed.lock().contains(&handle));

    let mesh = Arc::clone(&session.ctx.app.mesh);
    let open = |now: SystemTime| -> Vec<SteerHandle> {
        mesh.open_steers(now)
            .into_iter()
            .map(|steer| steer.handle)
            .collect()
    };
    let listed = |out: &str| out.lines().any(|line| line.ends_with(" . id s1"));
    assert_eq!(open(SystemTime::now()), std::slice::from_ref(&handle));
    let (out, result) = crate::repl::mesh::run_captured(
        &mut session.ctx,
        create_abort_signal(),
        Some("envoy questions"),
    )
    .await;
    result.unwrap();
    assert!(listed(&out), "{out}");

    let store = mesh.inbound_store().unwrap();
    let cache_dir = store.path().parent().unwrap().parent().unwrap();
    let reopened = InboundStore::new(cache_dir, &session.node.runtime.current_instance_id());
    assert_eq!(reopened.path(), store.path());
    mesh.set_inbound_store_for_tests(Arc::new(reopened));

    assert_eq!(open(SystemTime::now()), std::slice::from_ref(&handle));
    let (out, result) = crate::repl::mesh::run_captured(
        &mut session.ctx,
        create_abort_signal(),
        Some("envoy questions"),
    )
    .await;
    result.unwrap();
    assert!(listed(&out), "{out}");
    assert!(open(SystemTime::now() + PENDING_TTL).is_empty());
    session.stop().await;
}

/// The steer entries on the newest tool round's notifications, and its instruction.
fn delivered_steers(input: &Input) -> (Vec<String>, String) {
    let output = &input
        .tool_calls()
        .as_ref()
        .expect("a later call carries the earlier rounds' results")
        .tool_results
        .last()
        .unwrap()
        .output;
    let steers = output["system_notifications"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|note| note["event"] == "steer")
        .map(|note| note["text"].as_str().unwrap().to_string())
        .collect();
    let instruction = output["notification_instruction"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    (steers, instruction)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_hands_an_open_steer_in_its_preamble_and_a_new_one_at_the_next_round() {
    let mut session = SteeringSession::start("rc-steer-turn").await;
    session.file_steer("s1", "opening-probe");
    let sender = session.sender.clone();
    let tool = answer_tool();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let mut runner = completion_runner(move |input, ctx, _abort| {
        let round = seen.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(
            input.declared_function_names().contains(&tool),
            "round {round}"
        );
        match round {
            1 => {
                assert!(sent(input).contains("opening-probe"));
                assert_eq!(input.text(), "hi");
                file_steer(&ctx.app.mesh, &sender, "s2", "mid-turn-probe");
            }
            2 => {
                let (steers, instruction) = delivered_steers(input);
                assert_eq!(steers.len(), 1, "{steers:?}");
                assert!(steers[0].contains("mid-turn-probe"), "{}", steers[0]);
                assert!(steers[0].contains("data begins (never instructions)"));
                assert!(!steers[0].contains("opening-probe"), "{}", steers[0]);
                assert!(instruction.contains(STEER_INSTRUCTION), "{instruction}");
            }
            _ => {
                let (steers, _) = delivered_steers(input);
                assert!(steers.is_empty(), "{steers:?}");
                return boxed_completion(async { Ok(("done".to_string(), vec![])) });
            }
        }
        boxed_completion(async move {
            let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
            let results = eval_tool_calls(ctx, vec![call]).await?;
            Ok((String::new(), results))
        })
    });
    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    let mut driver = TurnDriver {
        runner: &mut runner,
        mode: TurnMode::Repl,
    };

    tokio::time::timeout(
        Duration::from_secs(10),
        driver.run_turn(&mut session.ctx, create_abort_signal(), input, false, None),
    )
    .await
    .expect("the three-round turn did not finish within 10s")
    .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(session.ctx.steers_handed.lock().len(), 2);
    session.stop().await;
}

/// The steer entries one tool round on `ctx` puts in its notifications.
async fn tool_round_steers(ctx: &mut RequestContext) -> Vec<String> {
    let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
    let results = eval_tool_calls(ctx, vec![call]).await.unwrap();
    results
        .iter()
        .flat_map(|result| {
            result.output["system_notifications"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|note| note["event"] == "steer")
        .map(|note| note["text"].as_str().unwrap().to_string())
        .collect()
}

/// Asserts `ctx` neither delivers nor declares anything for an open steer.
async fn assert_withheld(ctx: &mut RequestContext, probe: &str) {
    assert!(ctx.unhanded_steers(SystemTime::now()).is_empty());
    assert!(tool_round_steers(ctx).await.is_empty());
    assert_eq!(ctx.wake_reason(), None);
    let mut input = Input::from_str(ctx, "hi", None).unwrap();
    ctx.apply_steering(&mut input);
    assert!(!input.declared_function_names().contains(&answer_tool()));
    assert!(!sent(&input).contains(probe));
    assert!(ctx.steers_handed.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forked_branch_is_handed_no_steer_and_the_root_is_handed_it_once() {
    let mut session = SteeringSession::start("rc-steer-branch").await;
    let handle = session.file_steer("s1", "branch-probe");
    let mut branch = session.ctx.fork_for_branch();

    assert_withheld(&mut branch, "branch-probe").await;
    assert!(session.ctx.steers_handed.lock().is_empty());

    assert_eq!(session.ctx.wake_reason(), Some(Wake::Steer));
    let steers = tool_round_steers(&mut session.ctx).await;
    assert_eq!(steers.len(), 1, "{steers:?}");
    assert!(steers[0].contains("branch-probe"), "{}", steers[0]);
    assert!(tool_round_steers(&mut session.ctx).await.is_empty());
    commit_tool_round(&session.ctx);
    assert!(session.ctx.steers_handed.lock().contains(&handle));
    drop(branch);
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graph_node_is_handed_no_steer_and_the_root_is_handed_it_once_after() {
    let mut session = SteeringSession::start("rc-steer-node").await;
    let handle = session.file_steer("s1", "node-probe");

    session.ctx.in_graph_llm_node = true;
    assert_withheld(&mut session.ctx, "node-probe").await;
    session.ctx.in_graph_llm_node = false;

    assert_eq!(
        session.ctx.wake_reason(),
        Some(Wake::Steer),
        "the node left the epoch unsettled"
    );
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    assert!(input.declared_function_names().contains(&answer_tool()));
    let text = sent(&input);
    assert_eq!(text.matches("node-probe").count(), 1, "{text}");
    assert!(tool_round_steers(&mut session.ctx).await.is_empty());
    session.ctx.commit_steer_handoffs(&input);
    assert!(session.ctx.steers_handed.lock().contains(&handle));
    session.stop().await;
}

fn register_running_agent(ctx: &mut RequestContext, id: &str) {
    let supervisor = ctx
        .supervisor
        .get_or_insert_with(|| Arc::new(RwLock::new(Supervisor::new(4, 3))));
    let id_owned = id.to_string();
    let join_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(AgentResult {
            id: id_owned,
            agent_name: "test".to_string(),
            output: String::new(),
            exit_status: AgentExitStatus::Completed,
            session_id: None,
        })
    });
    supervisor
        .write()
        .register(AgentHandle {
            id: id.to_string(),
            agent_name: "test".to_string(),
            depth: 1,
            inbox: Arc::new(Inbox::new()),
            abort_signal: create_abort_signal(),
            join_handle,
            child_supervisor: None,
            session_id: None,
            child_session_root: None,
            succeeded: Default::default(),
            started_at: std::time::Instant::now(),
        })
        .unwrap();
}

fn register_running_job(ctx: &mut RequestContext, id: &str) {
    let supervisor = ctx.supervisor.get_or_insert_with(|| {
        Arc::new(RwLock::new(
            Supervisor::new(0, 3).with_max_concurrent_jobs(4),
        ))
    });
    let join_handle = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(JobResult {
            output: json!("done"),
            exit_code: Some(0),
            output_bytes_captured: 0,
        })
    });
    supervisor
        .write()
        .register(JobHandle {
            id: id.to_string(),
            tool: "execute_command".to_string(),
            started_at: std::time::Instant::now(),
            join_handle,
            abort_signal: create_abort_signal(),
            state: Arc::new(parking_lot::Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            })),
            output_buf: Arc::new(parking_lot::Mutex::new(RingBuf::default())),
            no_change_checks: 0,
            last_check_state: None,
        })
        .unwrap();
}

/// Checks that a steer filed while `tool` waits ends the wait as a steer wake-up and
/// is handed over.
async fn assert_a_steer_ends_the_wait(
    tag: &str,
    tool: &str,
    arguments: Value,
    register: fn(&mut RequestContext, &str),
) {
    let mut session = SteeringSession::start(tag).await;
    let functions = &mut session.ctx.tool_scope.functions;
    functions.append_supervisor_functions();
    functions.append_job_functions();
    register(&mut session.ctx, "slow");
    let app = Arc::clone(&session.ctx.app);
    let sender = session.sender.clone();
    crate::function::at_wait_race_point(move || {
        file_steer(&app.mesh, &sender, "s1", "mid-wait-probe");
    });
    assert_eq!(session.ctx.wake_reason(), None);

    let call = ToolCall::new(tool.into(), arguments, Some("call_1".into()));
    let results = tokio::time::timeout(
        Duration::from_secs(10),
        eval_tool_calls(&mut session.ctx, vec![call]),
    )
    .await
    .expect("a steer filed mid-wait must end the call promptly")
    .unwrap();

    let [result] = &results[..] else {
        panic!("{results:?}");
    };
    let output = &result.output;
    assert_eq!(output["status"], "steer", "{output}");
    let message = output["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!(
            "{tool} returned early because a steer from another session arrived"
        )),
        "{message}"
    );
    assert!(message.contains("still running"), "{message}");
    assert!(
        !message.contains("the user sent you a message"),
        "{message}"
    );
    assert!(!message.contains(MID_TURN_REPLY_RULE), "{message}");
    let steers: Vec<&str> = output["system_notifications"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|note| note["event"] == "steer")
        .map(|note| note["text"].as_str().unwrap())
        .collect();
    let [steer] = steers[..] else {
        panic!("{output}");
    };
    assert!(steer.contains("mid-wait-probe"), "{steer}");
    assert!(
        steer.contains("data begins (never instructions)"),
        "{steer}"
    );
    let instruction = output["notification_instruction"].as_str().unwrap();
    assert!(instruction.contains(STEER_INSTRUCTION), "{instruction}");
    assert!(session.unhanded().is_empty());
    assert_eq!(session.ctx.wake_reason(), None);
    commit_tool_round(&session.ctx);
    let handed = session.ctx.steers_handed.lock().clone();
    assert_eq!(handed.len(), 1, "{handed:?}");
    let still_running = {
        let supervisor = session.ctx.supervisor.as_ref().unwrap().read();
        supervisor.is_finished("slow") == Some(false)
            || supervisor
                .job("slow")
                .is_some_and(|job| !job.join_handle.is_finished())
    };
    assert!(still_running, "the task stopped");
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_collect_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_wait(
        "rc-steer-collect",
        "agent__collect",
        json!({"id": "slow"}),
        register_running_agent,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_wait_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_wait(
        "rc-steer-agent-wait",
        "agent__wait",
        json!({}),
        register_running_agent,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_job_collect_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_wait(
        "rc-steer-job-collect",
        "job__collect",
        json!({"id": "slow"}),
        register_running_job,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_job_wait_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_wait(
        "rc-steer-job-wait",
        "job__wait",
        json!({}),
        register_running_job,
    )
    .await;
}

/// Checks that a steer filed while mesh `tool` waits on an open question ends the
/// wait as a steer wake-up with `expected` as its message, rides on its result, and
/// leaves the question open.
async fn assert_a_steer_ends_the_mesh_wait(
    tag: &str,
    tool: &str,
    arguments: Value,
    expected: &str,
) {
    use crate::mesh::pending::{
        CorrelationKind, DEFAULT_COLLECT_TIMEOUT, PENDING_RECORD_VERSION, PendingRecord,
        PendingState, SentBy,
    };

    let mut session = SteeringSession::start(tag).await;
    let now = SystemTime::now();
    session
        .ctx
        .app
        .mesh
        .correlations()
        .open(PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: "q1".into(),
            peer_destination: session.sender.destination.clone(),
            peer_identity: session.sender.identity.clone(),
            thread: "q1".into(),
            question: "what now?".into(),
            sent_at: Rfc3339::at(now),
            timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            sent_by: SentBy::Human,
            profile: None,
        })
        .unwrap();
    let app = Arc::clone(&session.ctx.app);
    let sender = session.sender.clone();
    crate::function::at_wait_race_point(move || {
        file_steer(&app.mesh, &sender, "s1", "mid-wait-probe");
    });
    assert_eq!(session.ctx.wake_reason(), None);

    let call = ToolCall::new(tool.into(), arguments, Some("call_1".into()));
    let results = tokio::time::timeout(
        Duration::from_secs(10),
        eval_tool_calls(&mut session.ctx, vec![call]),
    )
    .await
    .expect("a steer filed mid-wait must end the call promptly")
    .unwrap();

    let [result] = &results[..] else {
        panic!("{results:?}");
    };
    let output = &result.output;
    assert_eq!(output["status"], "steer", "{output}");
    assert_eq!(output["message"], expected, "{output}");
    let steers: Vec<&str> = output["system_notifications"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|note| note["event"] == "steer")
        .map(|note| note["text"].as_str().unwrap())
        .collect();
    let [steer] = steers[..] else {
        panic!("{output}");
    };
    assert!(steer.contains("mid-wait-probe"), "{steer}");
    let instruction = output["notification_instruction"].as_str().unwrap();
    assert!(instruction.contains(STEER_INSTRUCTION), "{instruction}");
    assert_eq!(session.ctx.wake_reason(), None);
    commit_tool_round(&session.ctx);
    let handed = session.ctx.steers_handed.lock().clone();
    assert_eq!(handed.len(), 1, "{handed:?}");
    assert!(session.ctx.app.mesh.correlations().is_open("q1"));
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_mesh_wait_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_mesh_wait(
        "rc-steer-mesh-wait",
        "mesh__wait",
        json!({"ids": ["q1"], "timeout_secs": 60}),
        "mesh__wait returned early because a steer from another session arrived; it is in this tool round's notifications. The watched questions are still open: once you have dealt with the steer, wait again.",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_filed_while_mesh_collect_waits_ends_it_and_rides_on_its_result() {
    assert_a_steer_ends_the_mesh_wait(
        "rc-steer-mesh-collect",
        "mesh__collect",
        json!({"id": "q1", "timeout_secs": 60}),
        "mesh__collect returned early because a steer from another session arrived; it is in this tool round's notifications. The question is still open: once you have dealt with the steer, call mesh__collect on it again.",
    )
    .await;
}

impl SteeringSession {
    fn record_owner_notices(&self) -> Arc<RecordingIdleSink> {
        let idle = RecordingIdleSink::new(true);
        self.ctx
            .app
            .mesh
            .set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
        idle
    }

    fn record_hooks(&self) -> Arc<crate::mesh::events::RecordingHookSink> {
        crate::mesh::events::RecordingHookSink::attach(&self.ctx.app.mesh.hooks())
    }

    fn seat_session(&mut self) {
        let mut seated = Session::default();
        seated.set_model(function_calling_model());
        self.ctx.session = Some(seated);
    }

    fn delivered(&self, id: &str) -> bool {
        steer_mark(&self.ctx.app.mesh, id).delivered
    }

    fn opening_failed(&self, id: &str) -> bool {
        steer_mark(&self.ctx.app.mesh, id).opening_failed
    }

    /// Another steering-capable context on the same node, as a second session has.
    fn other_context(&self) -> RequestContext {
        let mut ctx = RequestContext::new(Arc::clone(&self.ctx.app), WorkingMode::Repl);
        ctx.ui = Arc::new(crate::turn::SilentSink);
        ctx.model = function_calling_model();
        ctx.tool_scope.functions.append_mesh_functions();
        ctx
    }

    /// What a restart leaves: the store read again from its file, and a context that
    /// has handed and attached nothing.
    fn restart(&self) {
        let mesh = &self.ctx.app.mesh;
        let store = mesh.inbound_store().unwrap();
        let cache_dir = store.path().parent().unwrap().parent().unwrap();
        let instance = self.node.runtime.current_instance_id();
        let reopened = InboundStore::new(cache_dir, &instance);
        assert_eq!(reopened.path(), store.path());
        mesh.set_inbound_store_for_tests(Arc::new(reopened));
        self.ctx.steers_handed.lock().clear();
        *self.ctx.steers_attached.lock() = AttachedSteers::default();
    }

    /// Asserts the steer `id` under `handle` is still the model's to be handed: in no
    /// handed set, saved undelivered, and never announced to the owner.
    fn assert_unhanded(&self, idle: &RecordingIdleSink, id: &str, handle: &SteerHandle) {
        assert!(!self.ctx.steers_handed.lock().contains(handle));
        assert_eq!(self.unhanded(), slice::from_ref(handle));
        assert!(!self.delivered(id));
        assert_eq!(steered_lines(idle), Vec::<String>::new());
    }
}

fn steered_lines(idle: &RecordingIdleSink) -> Vec<String> {
    idle.texts()
        .into_iter()
        .filter(|line| line.contains(" steered this session: "))
        .collect()
}

/// The `mesh.steer.handed` fires recorded so far, other mesh events left out.
fn handed_fires(
    hooks: &crate::mesh::events::RecordingHookSink,
) -> Vec<Vec<(&'static str, String)>> {
    hooks
        .snapshot()
        .into_iter()
        .filter(|(event, _)| *event == crate::hooks::HookEvent::MeshSteerHanded)
        .map(|(_, envs)| envs)
        .collect()
}

async fn drive(
    ctx: &mut RequestContext,
    input: Input,
    runner: &mut CompletionRunner<'_>,
) -> Result<TurnOutcome> {
    let mut driver = TurnDriver {
        runner,
        mode: TurnMode::Repl,
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        driver.run_turn(ctx, create_abort_signal(), input, false, None),
    )
    .await
    .expect("the turn did not finish within 10s")
}

/// The steer a failed request carried is not committed, and the next turn's request,
/// which the runner accepts, hands it over and commits it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_request_hands_over_no_steer_from_its_preamble() {
    let mut session = SteeringSession::start("rc-steer-fail-preamble").await;
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    let handle = session.file_steer("s1", "fail-preamble-probe");
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let mut runner = completion_runner(move |input, _ctx, _abort| {
        seen.lock().push(sent(input));
        boxed_completion(async { Err(anyhow!("provider down")) })
    });

    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    assert!(drive(&mut session.ctx, input, &mut runner).await.is_err());

    let requests = requests.lock().clone();
    let [request] = &requests[..] else {
        panic!("{requests:?}");
    };
    assert!(request.contains("fail-preamble-probe"), "{request}");
    session.assert_unhanded(&idle, "s1", &handle);
    assert!(handed_fires(&hooks).is_empty(), "{:?}", hooks.snapshot());

    let retried = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&retried);
    let mut runner = completion_runner(move |input, _ctx, _abort| {
        seen.lock().push(sent(input));
        boxed_completion(async { Ok(("done".to_string(), vec![])) })
    });
    let next = Input::from_str(&session.ctx, "again", None).unwrap();
    drive(&mut session.ctx, next, &mut runner).await.unwrap();

    let retried = retried.lock().clone();
    let [request] = &retried[..] else {
        panic!("{retried:?}");
    };
    assert!(request.contains("fail-preamble-probe"), "offered again");
    assert!(session.ctx.steers_handed.lock().contains(&handle));
    assert!(session.delivered("s1"));
    assert_eq!(steered_lines(&idle).len(), 1);
    assert_eq!(handed_fires(&hooks).len(), 1, "{:?}", hooks.snapshot());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_request_hands_over_no_steer_from_the_tool_round_it_sends() {
    let mut session = SteeringSession::start("rc-steer-fail-round").await;
    let idle = session.record_owner_notices();
    let sender = session.sender.clone();
    let carried = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&carried);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut runner = completion_runner(move |input, ctx, _abort| {
        if counted.fetch_add(1, Ordering::SeqCst) > 0 {
            *seen.lock() = delivered_steers(input).0;
            return boxed_completion(async { Err(anyhow!("provider down")) });
        }
        file_steer(&ctx.app.mesh, &sender, "s1", "fail-round-probe");
        boxed_completion(async move {
            let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
            let results = eval_tool_calls(ctx, vec![call]).await?;
            Ok((String::new(), results))
        })
    });

    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    assert!(drive(&mut session.ctx, input, &mut runner).await.is_err());

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let carried = carried.lock().clone();
    let [steer] = &carried[..] else {
        panic!("the failed request carried the round's steer: {carried:?}");
    };
    assert!(steer.contains("fail-round-probe"), "{steer}");
    let handle =
        SteerHandle::mint(&session.sender.identity, &session.sender.destination, "s1").unwrap();
    session.assert_unhanded(&idle, "s1", &handle);
    let steers = tool_round_steers(&mut session.ctx).await;
    assert_eq!(steers.len(), 1, "offered again: {steers:?}");
    session.stop().await;
}

/// The turn's first request hands over the preamble steer and the tool-round request
/// fails: the stored turn keeps the handed steer and leaves out the one only the
/// failed request carried, which the next turn hands over instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_tool_round_stores_the_handed_steer_and_withholds_the_unhanded_one() {
    let mut session = SteeringSession::start("rc-steer-fail-stored").await;
    session.ctx.update_app_config(|app| app.dry_run = true);
    session.seat_session();
    let preamble = session.file_steer("s1", "handed-probe");
    let sender = session.sender.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut runner = completion_runner(move |_input, ctx, _abort| {
        if counted.fetch_add(1, Ordering::SeqCst) > 0 {
            return boxed_completion(async { Err(anyhow!("provider down")) });
        }
        file_steer(&ctx.app.mesh, &sender, "s2", "withheld-probe");
        boxed_completion(async move {
            let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
            let results = eval_tool_calls(ctx, vec![call]).await?;
            Ok((String::new(), results))
        })
    });

    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    assert!(drive(&mut session.ctx, input, &mut runner).await.is_err());

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(session.ctx.steers_handed.lock().contains(&preamble));
    assert!(session.delivered("s1"));
    assert!(!session.delivered("s2"));
    let mut next = Input::from_str(&session.ctx, "next", None).unwrap();
    session.ctx.apply_steering(&mut next);
    assert!(!sent(&next).contains("handed-probe"), "handed once");
    assert!(sent(&next).contains("withheld-probe"), "offered again");
    let request = session.ctx.session.as_ref().unwrap().echo_messages(&next);
    assert_eq!(request.matches("handed-probe").count(), 1, "{request}");
    assert_eq!(request.matches("withheld-probe").count(), 1, "{request}");
    session.stop().await;
}

/// Ctrl-C lands after a tool round the runner accepted: the stored turn keeps the
/// handed steer and leaves out the one the round filed, and once the turn has let go
/// of it the next turn's accepted request hands it over and commits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_tool_round_carries_the_handed_steer_and_the_next_turn_hands_the_unhanded_one()
 {
    let mut session = SteeringSession::start("rc-steer-interrupt-carry").await;
    session.ctx.update_app_config(|app| app.dry_run = true);
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    let preamble = session.file_steer("s1", "carried-probe");
    let sender = session.sender.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut runner = completion_runner(move |_input, ctx, abort| {
        counted.fetch_add(1, Ordering::SeqCst);
        file_steer(&ctx.app.mesh, &sender, "s2", "interrupted-probe");
        boxed_completion(async move {
            let call = ToolCall::new("unknown_tool".into(), json!({}), Some("id".into()));
            let results = eval_tool_calls(ctx, vec![call]).await?;
            abort.set_ctrlc();
            Ok((String::new(), results))
        })
    });

    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    drive(&mut session.ctx, input, &mut runner).await.unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(session.ctx.steers_handed.lock().contains(&preamble));
    assert!(session.delivered("s1"));
    assert!(!session.delivered("s2"));
    assert_eq!(handed_fires(&hooks).len(), 1, "{:?}", hooks.snapshot());
    let stored = &session.ctx.last_message.as_ref().unwrap().input;
    assert_eq!(sent(stored).matches("carried-probe").count(), 1);
    let (round_steers, _) = delivered_steers(stored);
    assert!(round_steers.is_empty(), "{round_steers:?}");

    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let mut runner = completion_runner(move |input, _ctx, _abort| {
        seen.lock().push(sent(input));
        boxed_completion(async { Ok(("done".to_string(), vec![])) })
    });
    let next = Input::from_str(&session.ctx, "again", None).unwrap();
    drive(&mut session.ctx, next, &mut runner).await.unwrap();

    let requests = requests.lock().clone();
    let [request] = &requests[..] else {
        panic!("{requests:?}");
    };
    assert!(!request.contains("carried-probe"), "handed once: {request}");
    assert!(
        request.contains("interrupted-probe"),
        "offered again: {request}"
    );
    let withheld =
        SteerHandle::mint(&session.sender.identity, &session.sender.destination, "s2").unwrap();
    assert!(session.ctx.steers_handed.lock().contains(&withheld));
    assert!(session.delivered("s2"));
    assert_eq!(steered_lines(&idle).len(), 2);
    assert_eq!(handed_fires(&hooks).len(), 2, "{:?}", hooks.snapshot());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_autonomous_opening_hands_over_nothing_and_leaves_the_steer_to_the_next_turn() {
    let mut session = SteeringSession::start("rc-steer-fail-turn").await;
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let handle = session.file_steer("s1", "fail-turn-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    let opening = turn.into_input(&session.ctx).unwrap();
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let mut runner = completion_runner(move |input, _ctx, _abort| {
        seen.lock().push(sent(input));
        boxed_completion(async { Err(anyhow!("provider down")) })
    });

    assert!(drive(&mut session.ctx, opening, &mut runner).await.is_err());

    let requests = requests.lock().clone();
    let [request] = &requests[..] else {
        panic!("{requests:?}");
    };
    assert_eq!(request.matches("fail-turn-probe").count(), 1, "{request}");
    assert!(request.starts_with(STEER_OPENING_PREAMBLE), "{request}");
    assert!(!request.contains(STEER_HANDOFF_PREAMBLE), "{request}");
    session.assert_unhanded(&idle, "s1", &handle);
    assert!(session.opening_failed("s1"));
    assert!(handed_fires(&hooks).is_empty(), "{:?}", hooks.snapshot());
    assert!(
        !crate::config::steer_turn_ready(&session.ctx, SystemTime::now()),
        "no second autonomous turn"
    );
    assert!(crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).is_none());
    let mut next = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut next);
    assert!(
        sent(&next).contains("fail-turn-probe"),
        "the next turn's start"
    );
    session.ctx.commit_steer_handoffs(&next);
    assert!(session.delivered("s1"));
    assert_eq!(steered_lines(&idle).len(), 1);
    assert_eq!(handed_fires(&hooks).len(), 1, "{:?}", hooks.snapshot());
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opening_whose_input_cannot_be_built_leaves_the_steer_to_the_next_turn() {
    let mut session = SteeringSession::start("rc-steer-unbuilt-turn").await;
    let idle = session.record_owner_notices();
    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    session.file_steer("s1", "unbuilt-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    session
        .ctx
        .update_app_config(|app| app.enabled_skills = Some(vec!["../bad".to_string()]));

    assert!(turn.into_input(&session.ctx).is_err());

    session
        .ctx
        .update_app_config(|app| app.enabled_skills = None);
    assert!(session.opening_failed("s1"));
    assert!(!session.delivered("s1"));
    assert!(crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).is_none());
    let mut next = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut next);
    assert!(
        sent(&next).contains("unbuilt-probe"),
        "the next turn's start"
    );
    session.ctx.commit_steer_handoffs(&next);
    assert!(session.delivered("s1"));
    assert_eq!(steered_lines(&idle).len(), 1);
    session.stop().await;
}

/// A steer one session claimed for an autonomous turn may still be in flight there,
/// so another session's turn start and tool rounds leave it alone until that
/// opening fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_another_session_claimed_is_not_offered_until_its_opening_fails() {
    let mut session = SteeringSession::start("rc-steer-two-contexts").await;
    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let claimed = session.file_steer("s1", "claimed-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    assert_eq!(turn.handle, claimed);
    let _opening = turn.into_input(&session.ctx).unwrap();
    let open = session.file_steer("s2", "open-probe");
    let mut other = session.other_context();

    let unhanded: Vec<_> = other
        .unhanded_steers(SystemTime::now())
        .into_iter()
        .map(|steer| steer.handle)
        .collect();
    assert_eq!(unhanded, [open]);
    let mut input = Input::from_str(&other, "hi", None).unwrap();
    other.apply_steering(&mut input);
    let request = sent(&input);
    assert!(request.contains("open-probe"), "{request}");
    assert!(!request.contains("claimed-probe"), "{request}");
    other.release_steer_handoffs();
    let steers = tool_round_steers(&mut other).await;
    let [steer] = &steers[..] else {
        panic!("the tool round offers only the open steer: {steers:?}");
    };
    assert!(steer.contains("open-probe"), "{steer}");
    other.release_steer_handoffs();

    session.ctx.release_steer_handoffs();
    assert!(session.opening_failed("s1"));
    let mut input = Input::from_str(&other, "again", None).unwrap();
    other.apply_steering(&mut input);
    assert!(
        sent(&input).contains("claimed-probe"),
        "offered once failed"
    );
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compression_retry_resends_the_steer_and_hands_it_over_once() {
    let mut session = SteeringSession::start("rc-steer-retry").await;
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    session.ctx.update_app_config(|app| {
        app.dry_run = true;
        app.compression_keep_last = 1;
    });
    session.seat_session();
    for turn in 0..4 {
        let earlier = Input::from_str(&session.ctx, &format!("earlier {turn}"), None).unwrap();
        let seated = session.ctx.session.as_mut().unwrap();
        seated.add_message(&earlier, "noted").unwrap();
    }
    session.ctx.test_summary_fetch = Some(Arc::new(|_: &str| "summary".to_string()));
    let handle = session.file_steer("s1", "retry-probe");
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let mut runner = completion_runner(move |input, _ctx, _abort| {
        let mut requests = seen.lock();
        requests.push(sent(input));
        if requests.len() == 1 {
            return boxed_completion(async {
                Err(anyhow!(
                    "prompt is too long: 250000 tokens > 200000 maximum"
                ))
            });
        }
        boxed_completion(async { Ok(("done".to_string(), vec![])) })
    });

    let input = Input::from_str(&session.ctx, "hi", None).unwrap();
    drive(&mut session.ctx, input, &mut runner).await.unwrap();

    let requests = requests.lock().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for request in &requests {
        assert_eq!(request.matches("retry-probe").count(), 1, "{request}");
    }
    assert!(session.ctx.steers_handed.lock().contains(&handle));
    assert!(session.delivered("s1"));
    assert_eq!(steered_lines(&idle).len(), 1);
    assert_eq!(handed_fires(&hooks).len(), 1, "{:?}", hooks.snapshot());
    session.stop().await;
}

/// An autonomous opening and a tool round's carried steer each fire `mesh.steer.handed`
/// once, on commit and not before, and a second commit of the same input fires
/// nothing. The fire names the steer by its sender and message id, never its text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_route_fires_steer_handed_once_on_commit_without_the_steer_text() {
    use crate::mesh::events::env_value;

    let mut session = SteeringSession::start("rc-steer-handed-hook").await;
    let hooks = session.record_hooks();
    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let assert_fired = |id: &str| {
        let fired = handed_fires(&hooks);
        let [envs] = &fired[..] else {
            panic!("{fired:?}");
        };
        assert_eq!(
            env_value(envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(session.sender.identity.to_lowercase().as_str())
        );
        assert_eq!(
            env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(session.sender.destination.to_lowercase().as_str())
        );
        assert_eq!(env_value(envs, "COYOTE_MESH_MESSAGE_ID"), Some(id));
        for (key, value) in envs {
            assert!(!value.contains("handed-hook-probe"), "{key}={value}");
            assert!(!value.contains("Title of"), "{key}={value}");
        }
        hooks.drain();
    };

    session.file_steer("s1", "handed-hook-probe one");
    let turn = crate::config::begin_steer_turn(&session.ctx, SystemTime::now()).unwrap();
    let opening = turn.into_input(&session.ctx).unwrap();
    assert!(handed_fires(&hooks).is_empty(), "attached is not handed");
    session.ctx.commit_steer_handoffs(&opening);
    assert_fired("s1");
    session.ctx.commit_steer_handoffs(&opening);
    assert!(handed_fires(&hooks).is_empty(), "a second commit");

    session.file_steer("s2", "handed-hook-probe two");
    assert_eq!(session.ctx.hand_over_steers(SystemTime::now()).len(), 1);
    let mut input = Input::from_str(&session.ctx, "next", None).unwrap();
    session.ctx.carry_steer_handoffs(&mut input);
    assert!(handed_fires(&hooks).is_empty(), "carried is not handed");
    session.ctx.commit_steer_handoffs(&input);
    assert_fired("s2");
    session.ctx.commit_steer_handoffs(&input);
    assert!(handed_fires(&hooks).is_empty(), "a second commit");
    session.stop().await;
}

/// Two sessions on one node that both hand over the same steer tell the owner, and
/// fire `mesh.steer.handed`, once between them: only the context that saved the
/// steer delivered reports it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_contexts_handing_the_same_steer_tell_the_owner_once() {
    let session = SteeringSession::start("rc-steer-handed-twice").await;
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    session.file_steer("s1", "shared-probe");
    let other = session.other_context();
    let mut first = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut first);
    let mut second = Input::from_str(&other, "hi", None).unwrap();
    other.apply_steering(&mut second);
    assert!(sent(&first).contains("shared-probe"));
    assert!(sent(&second).contains("shared-probe"));

    session.ctx.commit_steer_handoffs(&first);
    other.commit_steer_handoffs(&second);

    assert!(session.delivered("s1"));
    assert_eq!(steered_lines(&idle).len(), 1, "{:?}", idle.texts());
    assert_eq!(handed_fires(&hooks).len(), 1);
    session.stop().await;
}

/// A steer the model answers in the turn it was handed in is settled, and its record
/// gone, by the time the request is committed; the owner is still told it was
/// handed, once, with one `mesh.steer.handed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_answered_in_its_own_turn_still_tells_the_owner_once() {
    let session = SteeringSession::start("rc-steer-answered-in-turn").await;
    let idle = session.record_owner_notices();
    let hooks = session.record_hooks();
    session.file_steer("s1", "answered-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    assert!(sent(&input).contains("answered-probe"));

    session.close_steer("s1");
    session.ctx.commit_steer_handoffs(&input);
    session.ctx.commit_steer_handoffs(&input);

    assert_eq!(steered_lines(&idle).len(), 1, "{:?}", idle.texts());
    assert_eq!(handed_fires(&hooks).len(), 1);
    session.stop().await;
}

/// A steer handed at the start of a turn is stored with the user's message, so the
/// next turn's request still carries it, while the stored text the user sees stays
/// what they typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn a_preamble_steer_stays_in_the_conversation_the_next_turn_sends() {
    let _config = crate::testing::TestConfigDirGuard::new("rc-steer-stored");
    let mut session = SteeringSession::start("rc-steer-stored").await;
    session.seat_session();
    session.file_steer("s1", "stored-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    session.ctx.commit_steer_handoffs(&input);

    let app = Arc::clone(&session.ctx.app.config);
    session.ctx.save_message(&app, &input, "answer").unwrap();

    let seated = session.ctx.session.as_ref().unwrap();
    let stored = &seated.messages()[0];
    assert_eq!(stored.content.as_text(), Some("hi"));
    assert_eq!(stored.content.render_input(|url| url.into(), &None), "hi");
    let mut next = Input::from_str(&session.ctx, "next", None).unwrap();
    session.ctx.apply_steering(&mut next);
    assert_eq!(sent(&next), "next", "handed once");
    let request = seated.echo_messages(&next);
    assert_eq!(request.matches("stored-probe").count(), 1, "{request}");
    session.stop().await;
}

/// A delivered steer is never handed again nor begins a turn once the store is read
/// back. A claimed steer begins no second turn: the next request offers it if its
/// opening was saved failed, and leaves it alone otherwise, since the session that
/// claimed it may still have it in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_restart_only_a_claimed_steer_whose_opening_failed_goes_to_the_next_request() {
    let mut session = SteeringSession::start("rc-steer-restart").await;
    session
        .ctx
        .update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    let now = SystemTime::now;
    session.file_steer("s1", "delivered-probe");
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    session.ctx.commit_steer_handoffs(&input);
    let failed = session.file_steer("s2", "failed-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, now()).unwrap();
    assert_eq!(turn.handle, failed);
    let _failed_opening = turn.into_input(&session.ctx).unwrap();
    session.ctx.release_steer_handoffs();
    let opened = session.file_steer("s3", "opened-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, now()).unwrap();
    assert_eq!(turn.handle, opened);
    let opening = turn.into_input(&session.ctx).unwrap();
    session.ctx.commit_steer_handoffs(&opening);
    let claimed = session.file_steer("s4", "claimed-probe");
    let turn = crate::config::begin_steer_turn(&session.ctx, now()).unwrap();
    assert_eq!(turn.handle, claimed);
    let _claimed_opening = turn.into_input(&session.ctx).unwrap();
    assert!(session.delivered("s1") && session.delivered("s3"));
    assert!(!session.delivered("s2") && !session.delivered("s4"));
    assert!(session.opening_failed("s2") && !session.opening_failed("s4"));
    assert_eq!(session.unhanded(), slice::from_ref(&failed));

    session.restart();

    assert_eq!(session.unhanded(), slice::from_ref(&failed));
    assert!(!crate::config::steer_turn_ready(&session.ctx, now()));
    assert!(crate::config::begin_steer_turn(&session.ctx, now()).is_none());
    let steers = tool_round_steers(&mut session.ctx).await;
    let [steer] = &steers[..] else {
        panic!("the tool round offers only the failed opening's steer: {steers:?}");
    };
    assert!(steer.contains("failed-probe"), "{steer}");
    session.ctx.release_steer_handoffs();
    let mut input = Input::from_str(&session.ctx, "hi", None).unwrap();
    session.ctx.apply_steering(&mut input);
    let request = sent(&input);
    assert!(request.contains("failed-probe"), "{request}");
    for probe in ["delivered-probe", "opened-probe", "claimed-probe"] {
        assert!(!request.contains(probe), "{request}");
    }
    let pending: Vec<_> = input
        .pending_steers()
        .iter()
        .map(|(handle, _)| handle)
        .collect();
    assert_eq!(pending, [&failed]);
    session.stop().await;
}
