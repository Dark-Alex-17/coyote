//! Claiming and building one autonomous steer turn, and saving a steer delivered.

use super::handoff::HandOff;
use super::{SteerHandle, SteerNotice, SteerRef};
use crate::config::SteerTurn;
use crate::mesh::MeshSlot;
use crate::mesh::pending::{SteerStep, StepOutcome};
use crate::mesh::redact_hashes;

use log::warn;

/// A step `note_steer` saves. Claiming a turn is not one: only `begin_steer_turn`
/// claims, through the store.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NotedStep<'a> {
    Delivered,
    /// `Delivered`, to the session with this `mesh_instance_id`.
    DeliveredTo(&'a str),
    OpeningFailed,
}

impl MeshSlot {
    /// Claims the first of `candidates` whose turn nobody has begun and builds its turn,
    /// with the notice the owner is told once its opening reaches the model. Each steer
    /// is claimed once, across restarts. The candidates are trusted to come from
    /// `open_steers`, newest first, already narrowed to what the session may take;
    /// whether it takes autonomous turns at all is the caller's to judge.
    ///
    /// The claim is at-most-once: it is saved before the turn starts, so a turn that
    /// never starts uses up its turn; the steer itself waits for another route.
    pub(crate) fn begin_steer_turn(&self, candidates: Vec<SteerRef>) -> Option<SteerTurn> {
        for (open, handoff) in self.renderable_steers(candidates) {
            let store = self.inbound_store()?;
            match store.advance_steer(&open.record.id, SteerStep::ClaimTurn) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    warn!(
                        "Mesh inbound store could not claim a steer turn: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    return None;
                }
            }
            return Some(SteerTurn {
                notice: SteerNotice::of(self, &open.record),
                handle: open.handle,
                header: handoff.header().to_string(),
                opening: handoff.as_opening(),
            });
        }
        None
    }

    /// Saves `step` for the steer `handle` names, after a restart included, and says
    /// whether this call took it. `Delivered` keeps every route from handing the steer
    /// over again. `OpeningFailed` lets the turn-start and tool-round routes hand over
    /// a steer whose autonomous turn was let go before its opening reached the model;
    /// the claim stays, so no second autonomous turn is begun. A failed write is only
    /// logged and reported `Unsaved`: the steer stays as this process already treats it.
    pub(crate) fn note_steer(&self, handle: &SteerHandle, step: NotedStep<'_>) -> StepOutcome {
        let Some(store) = self.inbound_store() else {
            return StepOutcome::Unsaved;
        };
        let (step, what) = match step {
            NotedStep::Delivered => (SteerStep::Delivered, "mark a steer delivered"),
            NotedStep::DeliveredTo(session) => {
                (SteerStep::DeliveredTo(session), "mark a steer delivered")
            }
            NotedStep::OpeningFailed => (SteerStep::OpeningFailed, "mark a steer turn failed"),
        };
        match store.take_steer_step(handle.correlation_id(), step) {
            Ok(outcome) => outcome,
            Err(err) => {
                warn!(
                    "Mesh inbound store could not {what}: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                StepOutcome::Unsaved
            }
        }
    }

    /// Whether `begin_steer_turn` would find a steer to claim; claims nothing.
    pub(crate) fn steer_turn_ready(&self, candidates: Vec<SteerRef>) -> bool {
        self.renderable_steers(candidates).next().is_some()
    }

    /// Every steer of `candidates` `begin_steer_turn` could claim, in their order;
    /// claims nothing.
    pub(crate) fn claimable_steers(&self, candidates: Vec<SteerRef>) -> Vec<SteerHandle> {
        self.renderable_steers(candidates)
            .map(|(open, _)| open.handle)
            .collect()
    }

    fn renderable_steers(
        &self,
        candidates: Vec<SteerRef>,
    ) -> impl Iterator<Item = (SteerRef, HandOff)> {
        candidates.into_iter().filter_map(move |open| {
            let claimable = open
                .record
                .steer
                .as_ref()
                .is_some_and(|steer| steer.turn_claimable());
            if !claimable {
                return None;
            }
            let handoff = HandOff::load(self, &open.record)?;
            Some((open, handoff))
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::client::{Model, ModelData};
    use crate::config::{
        AppState, Session, WorkingMode, begin_steer_turn, claimable_steers, create_test_ctx,
        steer_turn_ready,
    };
    use crate::mesh::Rfc3339;
    use crate::mesh::idle::IdleSink;
    use crate::mesh::pending::{InboundRecord, InboundStore, PENDING_TTL};
    use crate::mesh::steering::handoff::steer_opening_header;
    use crate::mesh::test_support::{
        PeerSighting, RecordingIdleSink, TestNodeHandle, derived_sighting, heard_by, steer_mark,
        steer_record, steering_node,
    };
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio::task::JoinHandle;

    /// A node from `steering_node` for a sender derived from `tag`, which it has not
    /// heard.
    async fn steering_node_for(
        tag: &str,
    ) -> (TestNodeHandle, Arc<MeshSlot>, PeerSighting, JoinHandle<()>) {
        let sender = derived_sighting(tag, None);
        let (node, slot, relay_handle) = steering_node(tag, &sender).await;
        (node, slot, sender, relay_handle)
    }

    fn begin(slot: &MeshSlot, now: SystemTime) -> Option<SteerTurn> {
        slot.begin_steer_turn(slot.open_steers(now))
    }

    fn ready(slot: &MeshSlot, now: SystemTime) -> bool {
        slot.steer_turn_ready(slot.open_steers(now))
    }

    fn claimed(slot: &MeshSlot, id: &str) -> bool {
        steer_mark(slot, id).turn_begun
    }

    /// A test context on `$slot`, steering-capable with autonomous turns off.
    macro_rules! capable_ctx {
        ($slot:expr) => {{
            let mut ctx = create_test_ctx();
            ctx.app = Arc::new(AppState {
                mesh: $slot.clone(),
                ..AppState::test_default()
            });
            ctx.working_mode = WorkingMode::Repl;
            ctx.session = Some(Session::default());
            let mut data = ModelData::new("with-fc");
            data.supports_function_calling = true;
            ctx.role_like_mut()
                .unwrap()
                .set_model(Model::from_config("openai", &[data]).remove(0));
            ctx.tool_scope.functions.append_mesh_functions();
            assert!(ctx.steering_capable());
            ctx
        }};
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_takes_a_steer_turn_only_when_autonomous_and_capable() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-session").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(
                steer_record(&sender, "s1", now - Duration::from_secs(1)),
                now,
            )
            .unwrap();
        store.upsert(steer_record(&sender, "s2", now), now).unwrap();
        assert!(ready(&slot, now));

        let mut ctx = capable_ctx!(slot);
        assert!(
            !ctx.autonomous_turns().0,
            "autonomous turns are off by default"
        );
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!claimed(&slot, "s1") && !claimed(&slot, "s2"));

        ctx.update_session_steering(|s| s.autonomous = Some(true))
            .unwrap();
        assert!(steer_turn_ready(&ctx, now));
        assert!(
            !claimed(&slot, "s1") && !claimed(&slot, "s2"),
            "ready claims nothing"
        );
        let turn = begin_steer_turn(&ctx, now).unwrap();
        assert!(
            !ctx.steers_handed.lock().contains(&turn.handle),
            "a begun turn hands nothing over"
        );
        assert_eq!(
            steer_opening_header(&turn.opening).as_deref(),
            Some(turn.header.as_str())
        );
        assert!(claimed(&slot, "s2"));

        ctx.working_mode = WorkingMode::Cmd;
        assert!(ctx.steering_capable());
        assert!(!ctx.runs_autonomous_turns());
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(claimable_steers(&ctx, now).is_empty());
        assert!(!claimed(&slot, "s1"));

        ctx.working_mode = WorkingMode::Repl;
        let second = begin_steer_turn(&ctx, now).unwrap();
        assert_ne!(second.handle, turn.handle);
        assert!(claimed(&slot, "s1"));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!steer_turn_ready(&ctx, now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_already_handed_to_the_model_is_not_claimed_as_a_turn() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-handed").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(
                steer_record(&sender, "s1", now - Duration::from_secs(1)),
                now,
            )
            .unwrap();
        let mut ctx = capable_ctx!(slot);
        ctx.update_session_steering(|s| s.autonomous = Some(true))
            .unwrap();

        assert_eq!(ctx.hand_over_steers(now).len(), 1);
        assert!(ready(&slot, now), "the slot alone would take the steer");
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!claimed(&slot, "s1"));

        store.upsert(steer_record(&sender, "s2", now), now).unwrap();
        assert!(steer_turn_ready(&ctx, now));
        let turn = begin_steer_turn(&ctx, now).unwrap();
        assert!(claimed(&slot, "s2"));
        assert!(!claimed(&slot, "s1"));
        assert!(!ctx.steers_handed.lock().contains(&turn.handle));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!steer_turn_ready(&ctx, now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn in_a_headless_run_only_the_owner_s_autonomous_session_takes_a_steer_turn() {
        let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, true);
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-headless").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();
        let mut ctx = capable_ctx!(slot);

        assert!(!ctx.autonomous_turns().0);
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());

        ctx.update_session_steering(|s| s.autonomous = Some(true))
            .unwrap();
        ctx.current_depth = 1;
        ctx.self_agent_id = Some("envoy-1".to_string());
        assert!(!steer_turn_ready(&ctx, now), "a run for a peer");
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!claimed(&slot, "s1"));

        ctx.current_depth = 0;
        ctx.self_agent_id = None;
        let turn = begin_steer_turn(&ctx, now).unwrap();
        assert!(claimed(&slot, "s1"));
        assert!(
            turn.opening.contains("No human is available right now"),
            "{}",
            turn.opening
        );
        assert_eq!(
            steer_opening_header(&turn.opening).as_deref(),
            Some(turn.header.as_str())
        );

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unproven_or_withheld_session_takes_no_steer_turn() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-unproven").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();
        let mut ctx = capable_ctx!(slot);
        ctx.update_session_steering(|s| s.autonomous = Some(true))
            .unwrap();

        assert!(!ready(&slot, now), "the slot holds back an unproven steer");
        assert!(
            !steer_turn_ready(&ctx, now),
            "an unheard sender proves nothing"
        );
        assert!(begin_steer_turn(&ctx, now).is_none());

        heard_by(&node, &sender);
        ctx.in_graph_llm_node = true;
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
        ctx.in_graph_llm_node = false;
        ctx.forked_branch = true;
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!claimed(&slot, "s1"));
        assert!(ctx.steers_handed.lock().is_empty());

        ctx.forked_branch = false;
        assert!(
            steer_turn_ready(&ctx, now),
            "a heard sender proves its origin"
        );
        assert!(begin_steer_turn(&ctx, now).is_some());
        assert!(claimed(&slot, "s1"));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_open_steers_give_two_turns_then_none() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-two").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(
                steer_record(&sender, "s1", now - Duration::from_secs(1)),
                now,
            )
            .unwrap();
        store.upsert(steer_record(&sender, "s2", now), now).unwrap();

        assert!(ready(&slot, now));
        assert!(ready(&slot, now));
        assert!(
            !claimed(&slot, "s1") && !claimed(&slot, "s2"),
            "ready claims nothing"
        );

        let first = begin(&slot, now).unwrap();
        let second = begin(&slot, now).unwrap();
        assert_ne!(first.handle, second.handle);
        assert!(claimed(&slot, "s1") && claimed(&slot, "s2"));
        for turn in [&first, &second] {
            assert_eq!(
                steer_opening_header(&turn.opening).as_deref(),
                Some(turn.header.as_str())
            );
        }
        assert!(
            first.header.contains("tidy the docs for s2"),
            "{}",
            first.header
        );
        assert_eq!(first.notice.title(), "tidy the docs for s2");
        assert!(
            first
                .header
                .ends_with(&format!(": {}", first.notice.title())),
            "{}",
            first.header
        );
        assert_eq!(
            first.notice.peer(),
            slot.who(&sender.identity_hash, &sender.destination_hash)
        );

        assert!(begin(&slot, now).is_none());
        assert!(!ready(&slot, now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_steer_is_not_claimed() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-expired").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();

        let later = now + PENDING_TTL;
        assert!(!ready(&slot, later));
        assert!(begin(&slot, later).is_none());
        assert!(!claimed(&slot, "s1"));
        assert!(
            store.advance_steer("s1", SteerStep::ClaimTurn).unwrap(),
            "the store itself would claim an expired steer"
        );

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_claimed_elsewhere_gives_no_turn() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-double").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();

        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());
        assert!(!ready(&slot, now));
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn noting_a_steer_step_tells_taken_from_refused_and_unsaved() {
        let (_node, slot, sender, relay_handle) = steering_node_for("steer-turn-note").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();
        let handle =
            SteerHandle::mint(&sender.identity_hash, &sender.destination_hash, "s1").unwrap();

        let note = |handle: &SteerHandle, step| slot.note_steer(handle, step);
        assert_eq!(
            note(&handle, NotedStep::OpeningFailed),
            StepOutcome::Refused
        );
        assert!(!steer_mark(&slot, "s1").opening_failed);

        assert_eq!(note(&handle, NotedStep::Delivered), StepOutcome::Taken);
        assert!(steer_mark(&slot, "s1").delivered);
        assert_eq!(note(&handle, NotedStep::Delivered), StepOutcome::Refused);

        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());
        assert!(claimed(&slot, "s1"));
        assert!(!store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());

        assert_eq!(note(&handle, NotedStep::OpeningFailed), StepOutcome::Taken);
        assert!(steer_mark(&slot, "s1").opening_failed);
        assert_eq!(
            note(&handle, NotedStep::OpeningFailed),
            StepOutcome::Refused
        );

        let gone =
            SteerHandle::mint(&sender.identity_hash, &sender.destination_hash, "gone").unwrap();
        assert_eq!(note(&gone, NotedStep::Delivered), StepOutcome::Unsaved);
        assert_eq!(
            MeshSlot::default().note_steer(&handle, NotedStep::Delivered),
            StepOutcome::Unsaved
        );

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_without_a_steer_gives_no_turn() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-question").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let question = InboundRecord {
            id: "q1".to_string(),
            peer_identity: sender.identity_hash.clone(),
            peer_destination: sender.destination_hash.clone(),
            received_at: Rfc3339::at(now),
            ..InboundRecord::fixture()
        };
        slot.inbound_store().unwrap().upsert(question, now).unwrap();

        assert!(!ready(&slot, now));
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claimed_steer_stays_claimed_after_a_restart() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-restart").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(
                steer_record(&sender, "s1", now - Duration::from_secs(1)),
                now,
            )
            .unwrap();
        store.upsert(steer_record(&sender, "s2", now), now).unwrap();
        let first = begin(&slot, now).unwrap();

        let cache_dir = store.path().parent().unwrap().parent().unwrap();
        let reopened = InboundStore::new(cache_dir, &node.runtime.current_instance_id());
        assert_eq!(reopened.path(), store.path());
        slot.set_inbound_store_for_tests(Arc::new(reopened));

        let second = begin(&slot, now).unwrap();
        assert_ne!(second.handle, first.handle);
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untitled_steer_taken_as_a_turn_is_named_by_its_first_line_to_the_owner() {
        let (node, slot, sender, relay_handle) = steering_node_for("steer-turn-untitled").await;
        heard_by(&node, &sender);
        let idle = RecordingIdleSink::new(true);
        slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();
        let mut ctx = capable_ctx!(slot);
        ctx.update_session_steering(|s| s.autonomous = Some(true))
            .unwrap();

        let turn = begin_steer_turn(&ctx, now).unwrap();
        assert!(
            turn.opening.contains("tidy the docs for s1"),
            "{}",
            turn.opening
        );
        assert!(
            !idle
                .texts()
                .iter()
                .any(|line| line.contains(" steered this session: ")),
            "told before the model saw it"
        );

        let input = turn.into_input(&ctx).unwrap();
        ctx.commit_steer_handoffs(&input);
        let lines: Vec<String> = idle
            .notes()
            .iter()
            .map(|note| note.text.plain())
            .filter(|line| line.contains(" steered this session: "))
            .collect();
        let [line] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert!(
            line.ends_with(" steered this session: tidy the docs for s1"),
            "{line}"
        );
        assert!(!line.contains("and the rest"), "{line}");

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }
}
