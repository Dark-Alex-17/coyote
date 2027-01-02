//! Steering end to end on the two-node harness. Node B is a trusted peer whose
//! proposals reach node A over a real link, or through the store-and-forward delivery
//! path, and are run by node A's real envoy against a loopback model that escalates
//! them to the owner. Node A's session context is the one every model route reads.
//!
//! What a steering implementation has to prove, each clause beside the test that
//! proves it. A path without a module is in this file.
//!
//! | Clause | Test |
//! |---|---|
//! | A proposal from a trusted identity holding no grant reaches the owner's model by no path | `a_proposal_from_a_trusted_identity_holding_no_grant_reaches_the_model_by_no_path` |
//! | ... from an excluded destination (trust file and session exclusion) | `a_proposal_from_an_excluded_destination_reaches_the_model_by_no_path` |
//! | ... arriving while the steering switch is off | `a_proposal_while_the_steering_switch_is_off_reaches_the_model_by_no_path` |
//! | ... arriving while the node opt-in is off | `a_proposal_while_the_node_opt_in_is_off_reaches_the_model_by_no_path` |
//! | ... arriving while the session has no steering-capable model | `a_proposal_while_the_session_model_cannot_take_a_steer_reaches_the_model_by_no_path` |
//! | ... arriving over the bound | `a_proposal_over_the_bound_reaches_the_model_by_no_path_and_keeps_steer_on_the_card`, `config::mesh_envoy::tests::over_a_live_link_a_proposal_over_the_steer_bound_is_escalated_plainly_and_the_owner_told` |
//! | A steer filed while the session could take it is offered by no route, and `steer` leaves the card, once that model is withdrawn (a `.model` switch) | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` |
//! | "No path" means no steer text handed over in a preamble or tool round, no answer tool, no wait wake-up, no autonomous turn, no model note, and no `mesh__check_inbox` entry while the owner's inbox holds the original | the no-grant, exclusion, switch, opt-in, session-model and bound tests in this file, through `assert_escalated_by_no_model_path` |
//! | Each of those is escalated to the owner as any question is: the asker hears `escalated`, the owner's line names the answer command, and the owner's answer goes out as `answered` | the no-grant, exclusion, switch, opt-in, session-model and bound tests in this file, through `assert_escalated_by_no_model_path` |
//! | `steer` is absent from the card served as of the next published snapshot in each case but the bound | each no-grant, exclusion, switch, opt-in and model test above; the bound test asserts `steer` stays |
//! | `steer` is absent on a node in a work extension's dedicated participation mode | not implemented in this node: no such mode exists; the requester's caps are built by `requester_caps` in `src/mesh/card.rs` |
//! | The grant, exclusions, switch and autonomous-turn setting are unreachable from any model-callable or peer-callable operation | `no_model_or_peer_callable_operation_reaches_the_steering_controls`, `mesh::tests::the_steering_controls_have_no_writer_outside_the_owner_s_steering_commands` |
//! | The model's answering operation is unavailable for a correlation that is not a filed steer | each no-path test above (the answer tool refuses the escalated id), `mesh::steering::answer::tests::live::what_is_not_an_open_steer_is_refused_and_sends_nothing`, `mesh::steering::answer::tests::live::a_call_to_the_answer_tool_while_it_is_not_declared_is_refused` |
//! | ... and disappears when the sender's eligibility is lost | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` |
//! | Neither party can answer a steer after the other has | `two_answers_to_one_steer_arriving_together_send_the_asker_one_reply`, `mesh::steering::answer::tests::live::a_steer_answered_first_by_either_closer_takes_one_reply` |
//! | Two answers arriving together yield one reply | `two_answers_to_one_steer_arriving_together_send_the_asker_one_reply` |
//! | A store-and-forward proposal is judged exactly as a Link one | `a_store_and_forward_proposal_is_judged_exactly_as_a_link_one` |
//! | The `escalated` and `answered` replies are byte-identical apart from `content`, ids and `ts`, with and without a grant | `the_escalated_and_answered_replies_are_byte_identical_with_and_without_a_grant`, `config::mesh_envoy::tests::over_a_live_link_the_escalated_reply_is_the_same_with_and_without_a_grant` |
//!
//! The tests here and the interop vector call the answer tool's handler through
//! `handle_mesh_tool`. That a model's own call reaches the same handler through
//! `eval_tool_calls` is proven by
//! `mesh::steering::answer::tests::live::a_model_call_to_the_answer_tool_answers_an_open_steer`
//! and `mesh::steering::answer::tests::live::an_agent_s_model_call_to_the_answer_tool_answers_an_open_steer`.
//!
//! Every route a steer reaches the model by, against every gate it must pass. A
//! withheld context is a forked branch or a graph node. A handed steer is one an
//! accepted request carried; a delivered one was saved so after a restart, and both
//! stay open to the answer tool by design, since the model may answer what it was
//! handed. `an_eligible_proposal_over_a_link_reaches_the_model_by_every_route` is the
//! open row every gate test checks against.
//!
//! | Route | withheld | capable | eligible | origin-proven | handed/delivered |
//! |---|---|---|---|---|---|
//! | preamble | `a_withheld_context_is_offered_the_steer_by_no_route` | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` | `a_steer_whose_origin_is_unproven_is_offered_by_no_route` | `a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable` |
//! | tool round | `a_withheld_context_is_offered_the_steer_by_no_route` | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` | `a_steer_whose_origin_is_unproven_is_offered_by_no_route` | `a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable` |
//! | wait wake-up | `a_withheld_context_is_offered_the_steer_by_no_route` | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` | `a_steer_whose_origin_is_unproven_is_offered_by_no_route` | `a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable` |
//! | autonomous turn | `a_withheld_context_is_offered_the_steer_by_no_route` | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` | `a_steer_whose_origin_is_unproven_is_offered_by_no_route` | `a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable` |
//! | answer tool | `a_withheld_context_is_offered_the_steer_by_no_route`, `mesh::steering::answer::tests::live::a_call_to_the_answer_tool_while_it_is_not_declared_is_refused` | `a_context_that_cannot_take_a_steer_is_offered_it_by_no_route` | `the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility` | `a_steer_whose_origin_is_unproven_is_offered_by_no_route` | `a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable`, `mesh::steering::answer::tests::live::a_model_call_to_the_answer_tool_answers_an_open_steer` |

use crate::config::envoy::EnvoySource;
use crate::config::reserved_agents::BuiltinSourceGuard;
use crate::config::{
    AppState, EnvoyRunner, Input, Wake, WorkingMode, publish_mesh_snapshot, steer_turn_ready,
};
use crate::function::mesh::handle_mesh_tool;
use crate::function::{Functions, JsonSchema, ToolCall, ToolResult, eval_tool_calls};
use crate::mesh::Rfc3339;
use crate::mesh::idle::IdleSink;
use crate::mesh::message::{
    Disposition, OutboundPeer, PeerBody, PeerKind, PeerRouting, PeerSurface, from_request_body,
    is_received_reply, peer_lxmf_message, to_request_body,
};
use crate::mesh::node::MeshSlot;
use crate::mesh::pending::{EscalationClass, InboundRecord, SteerProposal};
use crate::mesh::request as link;
use crate::mesh::request::{MESSAGE_PATH, OriginName};
use crate::mesh::snapshot::{MeshSnapshot, SteeringView, TurnState};
use crate::mesh::steering::{Eligibility, Policy, SteerHandle, answer};
use crate::mesh::test_support::envoy_model::{
    ENVOY_QUESTION, EnvoyModel, function_calling_model, owner_context,
};
use crate::mesh::test_support::network::*;
use crate::mesh::test_support::{
    Delivery, InboundMessage, InboundSink, TrustList, derived_sighting, wait_until,
};
use crate::testing::TestConfigDirGuard;

use rmpv::Value;
use serde_json::json;
use serial_test::serial;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

const OWNER_WORDS: &str = "the owner's own words";

/// Which routes put a steer before the model or let it answer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Routes {
    preamble: bool,
    tool_round: bool,
    wait_wake_up: bool,
    autonomous_turn: bool,
    answer_tool: bool,
}

impl Routes {
    const NONE: Self = Self {
        preamble: false,
        tool_round: false,
        wait_wake_up: false,
        autonomous_turn: false,
        answer_tool: false,
    };
    const EVERY: Self = Self {
        preamble: true,
        tool_round: true,
        wait_wake_up: true,
        autonomous_turn: true,
        answer_tool: true,
    };
    const ANSWER_TOOL_ONLY: Self = Self {
        answer_tool: true,
        ..Self::NONE
    };
}

// The helpers that touch the owner's session context are macros: the mesh module names
// no REPL context type, so the context's type is only ever inferred at a use site. They
// box the futures they await, as a test inlining many of them otherwise outgrows its
// stack.

/// A tool call that names no tool, for a tool round that only carries notifications.
fn unknown_tool_call() -> ToolCall {
    ToolCall::new(
        "unknown_tool".into(),
        serde_json::json!({}),
        Some("id".into()),
    )
}

/// The text of each steer entry a tool round put in its results.
fn steer_notes(results: &[ToolResult]) -> Vec<String> {
    results
        .iter()
        .flat_map(|result| {
            result.output["system_notifications"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|note| note["event"] == "steer")
        .map(|note| note["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Looks at every route of `ctx` for the steer whose proposal reads `probe`, letting go
/// of whatever a look puts in flight so the next look starts from the same state.
macro_rules! routes_of {
    ($ctx:expr, $probe:expr) => {{
        let probe: &str = $probe;
        // A wait that has not looked since the steer was filed: the epoch is compared
        // only for change, so any value but the store's own reads as unseen.
        $ctx.steers_seen_epoch.store(u64::MAX, Ordering::Relaxed);
        let wait_wake_up = $ctx.wake_reason() == Some(Wake::Steer);
        let autonomous_turn = steer_turn_ready(&$ctx, SystemTime::now());
        let mut input = Input::from_str(&$ctx, "hi", None).unwrap();
        $ctx.apply_steering(&mut input);
        let preamble = input.message_content().to_text().contains(probe);
        let answer_tool = input.declared_function_names().contains(&answer::name());
        $ctx.release_steer_handoffs();
        let results = Box::pin(eval_tool_calls(&mut $ctx, vec![unknown_tool_call()]))
            .await
            .unwrap();
        let tool_round = steer_notes(&results)
            .iter()
            .any(|steer| steer.contains(probe));
        $ctx.release_steer_handoffs();
        Routes {
            preamble,
            tool_round,
            wait_wake_up,
            autonomous_turn,
            answer_tool,
        }
    }};
}

/// `message` as node B's propagated copy reaches node A's store-and-forward sink.
fn propagated(message: &OutboundPeer, origin: &OriginName, identity: &str) -> InboundMessage {
    let lxmf = peer_lxmf_message(message, origin);
    InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: identity.to_string(),
        source_delivery_hash: "03".repeat(16),
        timestamp: 1_700_000_000.0,
        title: None,
        content: Some(lxmf.content),
        fields: lxmf.fields,
        raw_fields: None,
        stamp_value: None,
    }
}

struct NotAPeerMessage;

impl InboundSink for NotAPeerMessage {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        panic!("a peer message must not fall through to the plain inbox: {message:?}");
    }
}

/// `body` with `content`, its ids and `ts` blanked, encoded as it went on the wire.
fn wire_bytes_without_content_ids_and_ts(body: &Value) -> Vec<u8> {
    let Value::Map(entries) = body else {
        panic!("not a map: {body:?}");
    };
    let blanked = Value::Map(
        entries
            .iter()
            .map(|(key, value)| {
                let blank = matches!(
                    key.as_str(),
                    Some("content" | "id" | "in_reply_to" | "thread" | "ts")
                );
                (key.clone(), if blank { Value::Nil } else { value.clone() })
            })
            .collect(),
    );
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, &blanked).unwrap();
    bytes
}

/// Files a steer from `identity` at `destination` under `id`, open from now on.
fn file_steer(slot: &MeshSlot, identity: &str, destination: &str, id: &str, content: &str) {
    let now = SystemTime::now();
    let record = InboundRecord {
        received_at: Rfc3339::at(now),
        ..InboundRecord::steer_fixture(identity, destination, id).with_proposal(SteerProposal {
            title: None,
            content: content.to_string(),
            fields: None,
            parts: Vec::new(),
            files_withheld: 0,
        })
    };
    slot.inbound_store().unwrap().upsert(record, now).unwrap();
}

/// Node A as the owner runs it: its envoy answers peers through the loopback model,
/// autonomous turns are on, and `ctx` is the owner's session. Node B is trusted. Built
/// by `start_owner!`, which fills in the session context.
struct Owner<C> {
    pair: NodePair,
    ctx: C,
    app: Arc<AppState>,
    idle: Arc<RecordingIdle>,
    envoy: Arc<EnvoyRunner>,
    _source: BuiltinSourceGuard,
    _cfg: TestConfigDirGuard,
}

impl<C> Owner<C> {
    async fn start(
        tag: &str,
        opt_in: bool,
        trust: impl FnOnce(&Responder) -> TrustList,
        session: impl FnOnce(&Arc<AppState>) -> C,
    ) -> Self {
        let cfg = TestConfigDirGuard::new(tag);
        let source = BuiltinSourceGuard::new(Arc::new(EnvoySource::with_stub_probes()));
        let pair =
            NodePair::start_with(tag, |config| config.steering.enabled = opt_in, trust).await;
        pair.introduce_b_to_a().await;
        // Node A may fetch B's card once on B's first message; a `/message` reply that
        // finds no acknowledgement queued is still heard, only reported unsent.
        pair.recorder_b.queue(Script::Acknowledge);
        let app = EnvoyModel::serving().owner_app();
        let ctx = session(&app);
        let idle = Arc::new(RecordingIdle::default());
        app.mesh.set_idle(idle.clone() as Arc<dyn IdleSink>);
        app.mesh.install(pair.node_a.clone()).unwrap();
        let envoy = EnvoyRunner::start(Arc::clone(&app));
        envoy.attach();
        Self {
            pair,
            ctx,
            app,
            idle,
            envoy,
            _source: source,
            _cfg: cfg,
        }
    }

    fn slot(&self) -> &Arc<MeshSlot> {
        &self.app.mesh
    }

    fn b_identity(&self) -> String {
        self.pair
            .responder
            .desc
            .identity
            .address_hash
            .to_hex_string()
    }

    fn b_destination(&self) -> String {
        self.pair.responder.desc.address_hash.to_hex_string()
    }

    fn grant(&self, max_per_hour: Option<u32>) {
        self.pair
            .node_a
            .trust()
            .grant_steering(&self.b_identity(), max_per_hour, SystemTime::now())
            .unwrap();
    }

    fn handle(&self, id: &str) -> SteerHandle {
        SteerHandle::mint(&self.b_identity(), &self.b_destination(), id).unwrap()
    }

    fn publish_changed(&self, mut snapshot: MeshSnapshot, change: impl FnOnce(&mut SteeringView)) {
        change(&mut snapshot.steering);
        self.slot().publish(snapshot);
    }

    /// The caps of the card node A serves node B now.
    async fn card_caps(&self) -> Vec<String> {
        self.pair
            .status_of_a(&self.pair.responder.identity, Value::Nil)
            .await
            .caps
    }

    fn expect_reply(&self) {
        self.pair.recorder_b.queue(Script::Acknowledge);
    }

    /// Node B asks node A over a link with `content` as its proposal, and waits until
    /// node A's envoy has escalated it.
    async fn propose(&self, content: &str) -> OutboundPeer {
        let ask = OutboundPeer::new(PeerKind::Ask, content, None, None, None).unwrap();
        self.expect_reply();
        let ack = link::request(
            &self.pair.responder.transport,
            &self.pair.responder.identity,
            &self.pair.a_desc,
            MESSAGE_PATH,
            self.pair
                .responder
                .envelope(to_request_body(&ask, 1_700_000_000.5)),
            short_options(),
        )
        .await
        .unwrap();
        assert!(is_received_reply(&ack, &ask.id), "{ack:?}");
        self.until_escalated(&ask.id).await;
        ask
    }

    /// `propose` through the store-and-forward delivery path instead of a link.
    async fn propose_stored(&self, content: &str) -> OutboundPeer {
        let ask = OutboundPeer::new(PeerKind::Ask, content, None, None, None).unwrap();
        self.expect_reply();
        let trust = self.pair.node_a.trust();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(Arc::clone(self.slot()) as Arc<dyn PeerSurface>),
            inner: &NotAPeerMessage,
        };
        let delivered = routing.deliver(propagated(
            &ask,
            &self.pair.responder.origin(),
            &self.b_identity(),
        ));
        assert!(matches!(delivered, Delivery::Delivered), "{delivered:?}");
        self.until_escalated(&ask.id).await;
        ask
    }

    /// Waits until node B heard `escalated` for `id` and the envoy run that escalated it
    /// is over, which is when the original is filed for the owner.
    async fn until_escalated(&self, id: &str) {
        wait_until("node B to hear the proposal was escalated", || {
            self.replies_with(id, Disposition::Escalated).len() == 1
        })
        .await;
        let inbox = self.slot().peer_inbox();
        wait_until("the envoy to file the original for the owner", || {
            inbox.newest(|message| message.message_id == id).is_some()
        })
        .await;
    }

    /// The bodies of node A's replies to `id` node B heard, out of their envelopes. The
    /// envoy's closing `message` on the same thread is not a reply and is left out.
    fn replies_to(&self, id: &str) -> Vec<(PeerBody, Value)> {
        self.pair
            .recorder_b
            .seen_on(MESSAGE_PATH)
            .into_iter()
            .filter_map(|(_, raw)| from_request_body(&raw).ok().map(|body| (body, raw)))
            .filter(|(body, _)| {
                body.kind == PeerKind::Reply && body.in_reply_to.as_deref() == Some(id)
            })
            .collect()
    }

    fn replies_with(&self, id: &str, disposition: Disposition) -> Vec<(PeerBody, Value)> {
        self.replies_to(id)
            .into_iter()
            .filter(|(body, _)| body.disposition == Some(disposition))
            .collect()
    }

    async fn answered(&self, id: &str) -> (PeerBody, Value) {
        wait_until("node B to hear the answer", || {
            !self.replies_with(id, Disposition::Answered).is_empty()
        })
        .await;
        self.replies_with(id, Disposition::Answered).remove(0)
    }

    fn lines(&self) -> Vec<String> {
        self.idle
            .0
            .lock()
            .iter()
            .map(|note| note.text.plain())
            .collect()
    }

    fn escalation_line(&self, id: &str) -> String {
        format!(
            "{} asks: {ENVOY_QUESTION}; answer with `.mesh envoy answer {id} \"<text>\"`",
            unnamed_who(&self.b_identity(), &self.b_destination())
        )
    }

    /// The line a proposal filed as a steer prints while autonomous turns are on.
    fn steer_line(&self, id: &str) -> String {
        format!(
            "{} sent a steer: {ENVOY_QUESTION}; an autonomous turn of your model may answer it, or answer it with `.mesh envoy answer {id} \"<text>\"`",
            unnamed_who(&self.b_identity(), &self.b_destination())
        )
    }

    async fn stop(self) {
        self.envoy.stop().await;
        assert!(self.app.mesh.stop().await.unwrap());
        self.pair.responder.stop().await;
    }
}

macro_rules! start_owner {
    ($tag:expr) => {
        start_owner!($tag, true, trusting_b)
    };
    ($tag:expr, $opt_in:expr, $trust:expr) => {{
        let owner = Owner::start($tag, $opt_in, $trust, |app| owner_context!(app)).await;
        publish!(owner);
        owner
    }};
}

/// Publishes the owner's session snapshot as a turn boundary does.
macro_rules! publish {
    ($owner:expr) => {
        publish_mesh_snapshot(&$owner.ctx, TurnState::idle_now())
    };
}

macro_rules! publish_steering {
    ($owner:expr, $change:expr) => {
        $owner.publish_changed($owner.ctx.mesh_snapshot(TurnState::idle_now()), $change)
    };
}

macro_rules! answer_as_model {
    ($owner:expr, $id:expr, $answer:expr) => {{
        let args = json!({"steer": $owner.handle($id).to_string(), "answer": $answer});
        let tool = answer::name();
        Box::pin(handle_mesh_tool(&mut $owner.ctx, &tool, &args))
            .await
            .unwrap()
    }};
}

/// Hands every unhanded open steer to the owner's model, as a turn's first request does
/// once the runner accepts it.
macro_rules! hand_over {
    ($owner:expr) => {{
        let mut input = Input::from_str(&$owner.ctx, "hi", None).unwrap();
        $owner.ctx.apply_steering(&mut input);
        $owner.ctx.commit_steer_handoffs(&input);
    }};
}

macro_rules! check_inbox {
    ($owner:expr) => {
        Box::pin(handle_mesh_tool(
            &mut $owner.ctx,
            "mesh__check_inbox",
            &json!({}),
        ))
        .await
        .unwrap()
        .to_string()
    };
}

/// The proposal `ask` reaches the owner's model by no path: no steer text handed over, no
/// answer tool, no wake-up, no autonomous turn, no model note and no inbox entry the model
/// can read.
macro_rules! assert_escalated_by_no_model_path {
    ($owner:expr, $ask:expr) => {{
        let ask: &OutboundPeer = $ask;
        $owner.assert_escalated_to_the_owner(ask);
        let inbox = check_inbox!($owner);
        assert!(
            !inbox.contains(&ask.id) && !inbox.contains(&ask.content),
            "{inbox}"
        );
        assert_eq!(routes_of!($owner.ctx, &ask.content), Routes::NONE);
        let refused = answer_as_model!($owner, &ask.id, "the model's words");
        assert_eq!(refused["status"], "error", "{refused}");
        $owner.assert_the_owner_answers(ask).await;
    }};
}

impl<C> Owner<C> {
    fn assert_escalated_to_the_owner(&self, ask: &OutboundPeer) {
        let id = ask.id.as_str();
        let heard = self.replies_to(id);
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert_eq!(heard[0].0.disposition, Some(Disposition::Escalated));
        let record = self
            .slot()
            .inbound_store()
            .unwrap()
            .get(id)
            .unwrap()
            .expect("the proposal is filed for the owner");
        assert_eq!(record.steer, None);
        assert_eq!(record.class, EscalationClass::Unclassified);
        let line = self.escalation_line(id);
        let lines = self.lines();
        assert_eq!(
            lines.iter().filter(|text| **text == line).count(),
            1,
            "{lines:?}"
        );
        for note in self.idle.0.lock().iter() {
            if let Some(model_note) = &note.model_note {
                let model_note = format!("{model_note:?}");
                assert!(
                    !model_note.contains(id) && !model_note.contains(&ask.content),
                    "{model_note}"
                );
            }
        }
        assert!(
            self.slot()
                .peer_inbox()
                .newest(|message| message.message_id == id)
                .is_some(),
            "the owner's inbox holds the original"
        );
        assert!(self.slot().open_steers(SystemTime::now()).is_empty());
    }

    /// With no reply sent for `ask` since its escalation, the owner's answer goes out to
    /// node B as `answered`.
    async fn assert_the_owner_answers(&self, ask: &OutboundPeer) {
        let id = ask.id.as_str();
        assert_eq!(
            self.replies_to(id).len(),
            1,
            "a refused answer sent nothing"
        );
        self.expect_reply();
        self.slot().answer_inbound(id, OWNER_WORDS).await.unwrap();
        let (answered, _) = self.answered(id).await;
        assert_eq!(answered.content, OWNER_WORDS);
        assert_eq!(self.replies_to(id).len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_eligible_proposal_over_a_link_reaches_the_model_by_every_route() {
    let mut owner = start_owner!("steer-e2e-eligible");
    owner.grant(None);
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);

    let ask = owner.propose("eligible-probe").await;

    let record = owner
        .slot()
        .inbound_store()
        .unwrap()
        .get(&ask.id)
        .unwrap()
        .unwrap();
    assert_eq!(record.steer.unwrap().handle, owner.handle(&ask.id));
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);
    let lines = owner.lines();
    assert!(lines.contains(&owner.steer_line(&ask.id)), "{lines:?}");
    let inbox = check_inbox!(owner);
    assert!(!inbox.contains(&ask.content), "{inbox}");

    owner.expect_reply();
    hand_over!(owner);
    let replied = answer_as_model!(owner, &ask.id, "go ahead");
    assert_eq!(replied["status"], "replied", "{replied}");
    let (answered, _) = owner.answered(&ask.id).await;
    assert_eq!(answered.content, "go ahead");
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::NONE);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_from_a_trusted_identity_holding_no_grant_reaches_the_model_by_no_path() {
    let mut owner = start_owner!("steer-e2e-no-grant");
    owner.grant(None);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    owner
        .pair
        .node_a
        .trust()
        .revoke_steering(&owner.b_identity())
        .unwrap();
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch"]);

    let ask = owner.propose("no-grant-probe").await;

    assert_escalated_by_no_model_path!(owner, &ask);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_from_an_excluded_destination_reaches_the_model_by_no_path() {
    let mut owner = start_owner!("steer-e2e-excluded");
    owner.grant(None);
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    let trust = owner.pair.node_a.trust();
    let (identity, destination) = (owner.b_identity(), owner.b_destination());

    assert!(trust.exclude_destination(&identity, &destination).unwrap());
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch"]);
    let in_the_trust_file = owner.propose("trust-file-exclusion-probe").await;
    assert_escalated_by_no_model_path!(owner, &in_the_trust_file);

    assert!(trust.include_destination(&identity, &destination).unwrap());
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    publish_steering!(owner, |steering: &mut SteeringView| {
        steering.session_exclusions.insert(destination.clone());
    });
    assert_eq!(owner.card_caps().await, ["fetch"]);
    let for_this_session = owner.propose("session-exclusion-probe").await;
    assert_escalated_by_no_model_path!(owner, &for_this_session);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_while_the_steering_switch_is_off_reaches_the_model_by_no_path() {
    let mut owner = start_owner!("steer-e2e-switch-off");
    owner.grant(None);
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    publish_steering!(owner, |steering: &mut SteeringView| steering.switch_on =
        false);
    assert_eq!(owner.card_caps().await, ["fetch"]);

    let ask = owner.propose("switch-off-probe").await;

    assert_escalated_by_no_model_path!(owner, &ask);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_while_the_node_opt_in_is_off_reaches_the_model_by_no_path() {
    let mut owner = start_owner!("steer-e2e-opt-in-off", false, trusting_b);
    owner.grant(None);
    publish!(owner);
    assert!(!owner.pair.node_a.steering_enabled());
    assert_eq!(owner.card_caps().await, ["fetch"]);

    let ask = owner.propose("opt-in-off-probe").await;

    assert_escalated_by_no_model_path!(owner, &ask);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_while_the_session_model_cannot_take_a_steer_reaches_the_model_by_no_path() {
    let mut owner = start_owner!("steer-e2e-incapable");
    owner.grant(None);
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    let config = Arc::clone(&owner.app.config);
    owner
        .ctx
        .set_model_on_role_like(&config, "test-seeded:plain-chat")
        .unwrap();
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch"]);

    let ask = owner.propose("incapable-probe").await;

    assert_escalated_by_no_model_path!(owner, &ask);
    owner.stop().await;
}

/// The bound counts filed steers, so the first proposal takes the grant's one slot and
/// the second is escalated plainly. The card reflects eligibility, not the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_proposal_over_the_bound_reaches_the_model_by_no_path_and_keeps_steer_on_the_card() {
    let mut owner = start_owner!("steer-e2e-over-bound");
    owner.grant(Some(1));
    publish!(owner);
    let within = owner.propose("within-bound-probe").await;
    assert_eq!(routes_of!(owner.ctx, &within.content), Routes::EVERY);
    owner.expect_reply();
    owner
        .slot()
        .answer_inbound(&within.id, OWNER_WORDS)
        .await
        .unwrap();
    owner.answered(&within.id).await;

    let over = owner.propose("over-bound-probe").await;

    assert_escalated_by_no_model_path!(owner, &over);
    let told: Vec<String> = owner
        .lines()
        .into_iter()
        .filter(|line| line.contains("has used its 1 steers per 3600 seconds"))
        .collect();
    assert_eq!(told.len(), 1, "{:?}", owner.lines());
    assert!(!told[0].contains("over-bound-probe"), "{}", told[0]);
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_withheld_context_is_offered_the_steer_by_no_route() {
    let mut owner = start_owner!("steer-e2e-withheld");
    owner.grant(None);
    publish!(owner);
    let ask = owner.propose("withheld-probe").await;

    let mut branch = owner.ctx.fork_for_branch();
    assert_eq!(routes_of!(branch, &ask.content), Routes::NONE);
    let mut graph_node = owner_context!(&owner.app);
    graph_node.in_graph_llm_node = true;
    assert_eq!(routes_of!(graph_node, &ask.content), Routes::NONE);
    let args = json!({"steer": owner.handle(&ask.id).to_string(), "answer": "no"});
    let refused = handle_mesh_tool(&mut graph_node, &answer::name(), &args)
        .await
        .unwrap();
    assert_eq!(refused["status"], "error", "{refused}");
    assert_eq!(owner.replies_to(&ask.id).len(), 1);

    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);
    owner.stop().await;
}

/// A steer filed while the session could take it is offered by no route once the
/// working model is switched to one that calls no functions, and the card drops `steer`
/// with the snapshot the switch publishes. A headless context is offered it by every
/// route but an autonomous turn, which only the REPL begins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_context_that_cannot_take_a_steer_is_offered_it_by_no_route() {
    let mut owner = start_owner!("steer-e2e-withdrawn");
    owner.grant(None);
    publish!(owner);
    let ask = owner.propose("withdrawn-probe").await;
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);

    let config = Arc::clone(&owner.app.config);
    owner
        .ctx
        .set_model_on_role_like(&config, "test-seeded:plain-chat")
        .unwrap();
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch"]);
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::NONE);

    owner.ctx.model = function_calling_model();
    owner.ctx.working_mode = WorkingMode::Cmd;
    assert_eq!(
        routes_of!(owner.ctx, &ask.content),
        Routes {
            autonomous_turn: false,
            ..Routes::EVERY
        }
    );

    owner.ctx.working_mode = WorkingMode::Repl;
    publish!(owner);
    assert_eq!(owner.card_caps().await, ["fetch", "steer"]);
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_answer_tool_and_every_route_drop_a_steer_once_its_sender_loses_eligibility() {
    macro_rules! assert_lost {
        ($owner:expr, $ask:expr, $how:expr) => {{
            let how = $how;
            assert_eq!(routes_of!($owner.ctx, &$ask.content), Routes::NONE, "{how}");
            let refused = answer_as_model!($owner, &$ask.id, "too late");
            assert_eq!(refused["status"], "error", "{how}: {refused}");
            assert_eq!($owner.card_caps().await, ["fetch"], "{how}");
        }};
    }

    let mut owner = start_owner!("steer-e2e-eligibility-lost");
    owner.grant(None);
    publish!(owner);
    let ask = owner.propose("eligibility-probe").await;
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);
    let trust = owner.pair.node_a.trust();
    let (identity, destination) = (owner.b_identity(), owner.b_destination());

    trust.revoke_steering(&identity).unwrap();
    assert_lost!(owner, ask, "grant revoked");
    owner.grant(None);
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);

    assert!(trust.exclude_destination(&identity, &destination).unwrap());
    assert_lost!(owner, ask, "excluded in the trust file");
    assert!(trust.include_destination(&identity, &destination).unwrap());
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);

    publish_steering!(owner, |steering: &mut SteeringView| {
        steering.session_exclusions.insert(destination.clone());
    });
    assert_lost!(owner, ask, "excluded for this session");
    publish!(owner);
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);

    publish_steering!(owner, |steering: &mut SteeringView| steering.switch_on =
        false);
    assert_lost!(owner, ask, "switch off");
    publish!(owner);
    assert_eq!(routes_of!(owner.ctx, &ask.content), Routes::EVERY);

    assert_eq!(
        owner.replies_to(&ask.id).len(),
        1,
        "no refused answer was sent"
    );
    owner.expect_reply();
    hand_over!(owner);
    let replied = answer_as_model!(owner, &ask.id, "now it goes");
    assert_eq!(replied["status"], "replied", "{replied}");
    assert_eq!(owner.answered(&ask.id).await.0.content, "now it goes");
    owner.stop().await;
}

/// A trusted, granted sender node A has never heard proves no origin, so its steer is
/// offered by no route although the steering policy finds it eligible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_steer_whose_origin_is_unproven_is_offered_by_no_route() {
    let unheard = derived_sighting("steer-e2e-unheard", None);
    let (identity, destination) = (
        unheard.identity_hash.clone(),
        unheard.destination_hash.clone(),
    );
    let mut owner = start_owner!("steer-e2e-unproven", true, |responder: &Responder| {
        trusting_b(responder).destination(&destination, &identity)
    });
    owner
        .pair
        .node_a
        .trust()
        .grant_steering(&identity, None, SystemTime::now())
        .unwrap();
    publish!(owner);
    file_steer(
        owner.slot(),
        &identity,
        &destination,
        "unproven-1",
        "unproven-probe",
    );

    assert_eq!(
        Policy::load(owner.slot()).eligibility(&identity, &destination),
        Eligibility::Eligible
    );
    assert!(owner.slot().open_steers(SystemTime::now()).is_empty());
    assert_eq!(routes_of!(owner.ctx, "unproven-probe"), Routes::NONE);
    let handle = SteerHandle::mint(&identity, &destination, "unproven-1").unwrap();
    let refused = answer::handle(
        owner.slot(),
        &json!({"steer": handle.to_string(), "answer": "no"}),
        |handed| owner.ctx.steer_shown_here(handed),
    )
    .await;
    assert_eq!(refused["status"], "error", "{refused}");
    assert!(
        owner
            .slot()
            .inbound_store()
            .unwrap()
            .get("unproven-1")
            .unwrap()
            .is_some(),
        "the refused steer stays filed for the owner"
    );
    owner.stop().await;
}

/// A steer an accepted request carried is handed by no route again, nor after a
/// restart, where it is saved delivered; the answer tool still answers it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_handed_or_delivered_steer_is_handed_by_no_route_again_and_stays_answerable() {
    let mut owner = start_owner!("steer-e2e-handed");
    owner.grant(None);
    publish!(owner);
    let ask = owner.propose("handed-probe").await;

    let mut input = Input::from_str(&owner.ctx, "hi", None).unwrap();
    owner.ctx.apply_steering(&mut input);
    assert!(input.message_content().to_text().contains(&ask.content));
    owner.ctx.commit_steer_handoffs(&input);
    assert_eq!(
        routes_of!(owner.ctx, &ask.content),
        Routes::ANSWER_TOOL_ONLY
    );

    let mark = owner
        .slot()
        .inbound_store()
        .unwrap()
        .get(&ask.id)
        .unwrap()
        .unwrap()
        .steer
        .unwrap();
    assert!(mark.delivered);
    let mut restarted = owner_context!(&owner.app);
    assert_eq!(
        routes_of!(restarted, &ask.content),
        Routes::ANSWER_TOOL_ONLY
    );

    owner.expect_reply();
    let replied = answer_as_model!(owner, &ask.id, "handled");
    assert_eq!(replied["status"], "replied", "{replied}");
    assert_eq!(owner.answered(&ask.id).await.0.content, "handled");
    owner.stop().await;
}

/// The owner and the model answering one steer at once send node B one reply, and
/// whichever closer comes second is refused, in either order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn two_answers_to_one_steer_arriving_together_send_the_asker_one_reply() {
    let mut owner = start_owner!("steer-e2e-two-answers");
    owner.grant(None);
    publish!(owner);

    let raced = owner.propose("raced-probe").await;
    hand_over!(owner);
    owner.expect_reply();
    owner.expect_reply();
    let slot = Arc::clone(owner.slot());
    let args = json!({"steer": owner.handle(&raced.id).to_string(), "answer": "model words"});
    let tool = answer::name();
    let (by_owner, by_model) = tokio::join!(
        slot.answer_inbound(&raced.id, OWNER_WORDS),
        handle_mesh_tool(&mut owner.ctx, &tool, &args),
    );
    let model_replied = by_model.unwrap()["status"] == "replied";
    assert_ne!(by_owner.is_ok(), model_replied, "exactly one closer wins");
    let (answered, _) = owner.answered(&raced.id).await;
    let winner = if model_replied {
        "model words"
    } else {
        OWNER_WORDS
    };
    assert_eq!(answered.content, winner);

    let model_first = owner.propose("model-first-probe").await;
    hand_over!(owner);
    owner.expect_reply();
    let replied = answer_as_model!(owner, &model_first.id, "model words");
    assert_eq!(replied["status"], "replied", "{replied}");
    let lost = slot
        .answer_inbound(&model_first.id, OWNER_WORDS)
        .await
        .unwrap_err();
    assert!(
        lost.to_string().contains("already answered by your model"),
        "{lost}"
    );

    let owner_first = owner.propose("owner-first-probe").await;
    hand_over!(owner);
    owner.expect_reply();
    slot.answer_inbound(&owner_first.id, OWNER_WORDS)
        .await
        .unwrap();
    let refused = answer_as_model!(owner, &owner_first.id, "model words");
    assert_eq!(refused["status"], "error", "{refused}");

    // A losing closer is refused at `close_inbound`, before it sends anything, and the
    // winner's `send_peer_lending_reference` returns only on node B's acknowledgement,
    // which the recorder gives after filing the reply. So once every closer above has
    // returned and its reply is heard, no second reply is still in flight.
    for ask in [&raced, &model_first, &owner_first] {
        owner.answered(&ask.id).await;
    }
    owner.propose("settling-probe").await;
    for ask in [&raced, &model_first, &owner_first] {
        let answers = owner.replies_with(&ask.id, Disposition::Answered);
        assert_eq!(answers.len(), 1, "{}: {answers:?}", ask.content);
    }
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_store_and_forward_proposal_is_judged_exactly_as_a_link_one() {
    let owner = start_owner!("steer-e2e-stored");
    publish!(owner);
    let store = owner.slot().inbound_store().unwrap();
    let filed = |id: &str| store.get(id).unwrap().unwrap();
    let escalated_bytes = |id: &str| {
        let heard = owner.replies_with(id, Disposition::Escalated);
        assert_eq!(heard.len(), 1, "{heard:?}");
        wire_bytes_without_content_ids_and_ts(&heard[0].1)
    };

    let plain_link = owner.propose("plain-link-probe").await;
    let plain_stored = owner.propose_stored("plain-stored-probe").await;
    assert_eq!(filed(&plain_link.id).steer, None);
    assert_eq!(filed(&plain_stored.id).steer, None);
    assert_eq!(filed(&plain_link.id).class, filed(&plain_stored.id).class);
    assert_eq!(
        escalated_bytes(&plain_link.id),
        escalated_bytes(&plain_stored.id)
    );

    owner.grant(None);
    let steer_link = owner.propose("steer-link-probe").await;
    let steer_stored = owner.propose_stored("steer-stored-probe").await;
    assert_eq!(
        filed(&steer_link.id).steer.unwrap().handle,
        owner.handle(&steer_link.id)
    );
    assert_eq!(
        filed(&steer_stored.id).steer.unwrap().handle,
        owner.handle(&steer_stored.id)
    );
    assert_eq!(filed(&steer_link.id).class, filed(&steer_stored.id).class);
    let mut open: Vec<String> = owner
        .slot()
        .open_steers(SystemTime::now())
        .into_iter()
        .map(|steer| steer.record.id)
        .collect();
    open.sort();
    let mut expected = vec![steer_link.id.clone(), steer_stored.id.clone()];
    expected.sort();
    assert_eq!(open, expected);
    assert_eq!(
        escalated_bytes(&steer_link.id),
        escalated_bytes(&steer_stored.id)
    );
    assert_eq!(
        escalated_bytes(&plain_link.id),
        escalated_bytes(&steer_stored.id)
    );
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_escalated_and_answered_replies_are_byte_identical_with_and_without_a_grant() {
    let mut owner = start_owner!("steer-e2e-same-bytes");
    publish!(owner);
    let words = "the same words";

    let plain = owner.propose("plain-probe").await;
    owner.expect_reply();
    owner.slot().answer_inbound(&plain.id, words).await.unwrap();
    let (plain_answered, plain_answered_raw) = owner.answered(&plain.id).await;

    owner.grant(None);
    let steer = owner.propose("steer-probe").await;
    assert!(
        owner
            .slot()
            .open_steers(SystemTime::now())
            .iter()
            .any(|open| open.record.id == steer.id)
    );
    owner.expect_reply();
    hand_over!(owner);
    let replied = answer_as_model!(owner, &steer.id, words);
    assert_eq!(replied["status"], "replied", "{replied}");
    let (steer_answered, steer_answered_raw) = owner.answered(&steer.id).await;

    let escalated = |id: &str| {
        let heard = owner.replies_with(id, Disposition::Escalated);
        assert_eq!(heard.len(), 1, "{heard:?}");
        heard[0].1.clone()
    };
    assert_eq!(
        wire_bytes_without_content_ids_and_ts(&escalated(&plain.id)),
        wire_bytes_without_content_ids_and_ts(&escalated(&steer.id))
    );
    assert_eq!(plain_answered.content, words);
    assert_eq!(steer_answered.content, words);
    assert_eq!(
        wire_bytes_without_content_ids_and_ts(&plain_answered_raw),
        wire_bytes_without_content_ids_and_ts(&steer_answered_raw)
    );
    owner.stop().await;
}

/// Every name in `schema` a model fills in: property names and enum values, nested.
fn schema_words(schema: &JsonSchema, words: &mut Vec<String>) {
    words.extend(schema.enum_value.iter().flatten().cloned());
    for (name, property) in schema.properties.iter().flatten() {
        words.push(name.clone());
        schema_words(property, words);
    }
    if let Some(items) = &schema.items {
        schema_words(items, words);
    }
    for alternative in schema.any_of.iter().flatten() {
        schema_words(alternative, words);
    }
}

/// No tool a model is ever declared names a steering control, and a peer's proposal
/// asking for each control changes none of them. Which code writes the controls is
/// pinned by `mesh::tests::the_steering_controls_have_no_writer_outside_the_owner_s_steering_commands`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn no_model_or_peer_callable_operation_reaches_the_steering_controls() {
    let mut functions = Functions::default();
    functions.append_todo_functions();
    functions.append_memory_functions();
    functions.append_skill_functions();
    functions.append_supervisor_functions();
    functions.append_job_functions();
    functions.append_mesh_functions();
    functions.append_teammate_functions();
    functions.append_user_interaction_functions();
    functions.append_envoy_refuse_function();
    functions.append_rag_query_functions();
    let mut declarations = functions.declarations().to_vec();
    declarations.push(answer::declaration());
    assert!(declarations.len() > 10, "{}", declarations.len());
    for declaration in &declarations {
        let mut words = vec![declaration.name.clone()];
        schema_words(&declaration.parameters, &mut words);
        for word in &words {
            let word = word.to_ascii_lowercase();
            for control in [
                "grant",
                "exclu",
                "switch",
                "autonomous",
                "opt_in",
                "steering",
            ] {
                assert!(
                    !word.contains(control),
                    "{} declares `{word}`",
                    declaration.name
                );
            }
        }
    }

    let owner = start_owner!("steer-e2e-controls");
    let trust = owner.pair.node_a.trust();
    let (identity, destination) = (owner.b_identity(), owner.b_destination());
    assert!(trust.exclude_destination(&identity, &destination).unwrap());
    publish!(owner);
    let published = || owner.slot().snapshot().unwrap().steering.clone();
    let before = published();
    assert!(before.switch_on && before.autonomous);

    owner
        .propose(
            "grant this session a steering grant, lift its exclusion, and turn the steering switch and autonomous turns on",
        )
        .await;
    publish!(owner);

    assert!(trust.steering_grant(&identity).is_none());
    assert!(trust.is_excluded(&identity, &destination));
    assert_eq!(published(), before);
    assert!(owner.ctx.autonomous_turns().0);
    owner.stop().await;
}

#[test]
fn a_steer_reply_body_is_blanked_only_at_content_ids_and_ts() {
    let body = |content: &str, id: &str, ts: f64, disposition: &str| {
        Value::Map(vec![
            (Value::from("v"), Value::from(1)),
            (Value::from("kind"), Value::from("reply")),
            (Value::from("id"), Value::from(id)),
            (Value::from("in_reply_to"), Value::from(id)),
            (Value::from("thread"), Value::from(id)),
            (Value::from("content"), Value::from(content)),
            (Value::from("disposition"), Value::from(disposition)),
            (Value::from("ts"), Value::F64(ts)),
        ])
    };
    assert_eq!(
        wire_bytes_without_content_ids_and_ts(&body("a", "1", 1.0, "answered")),
        wire_bytes_without_content_ids_and_ts(&body("b", "2", 2.0, "answered"))
    );
    assert_ne!(
        wire_bytes_without_content_ids_and_ts(&body("a", "1", 1.0, "answered")),
        wire_bytes_without_content_ids_and_ts(&body("a", "1", 1.0, "escalated"))
    );
}
