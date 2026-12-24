//! Claiming and building one autonomous steer turn, and saving a steer delivered.

use super::handoff::HandOff;
use super::{SteerHandle, SteerNotice, SteerRef};
use crate::config::SteerTurn;
use crate::mesh::MeshSlot;
use crate::mesh::redact_hashes;

use log::warn;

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
            match store.claim_turn(&open.record.id) {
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

    /// Saves the steer `handle` names delivered to the model, so no route hands it over
    /// again, after a restart included. A failed write is only logged: the steer stays
    /// handed for this process.
    pub(crate) fn mark_steer_delivered(&self, handle: &SteerHandle) {
        let Some(store) = self.inbound_store() else {
            return;
        };
        if let Err(err) = store.mark_delivered(handle.correlation_id()) {
            warn!(
                "Mesh inbound store could not mark a steer delivered: {}",
                redact_hashes(&format!("{err:#}"))
            );
        }
    }

    /// Saves that the autonomous turn claimed for `handle` was let go without its
    /// opening reaching the model, so the turn-start and tool-round routes may hand
    /// the steer over, after a restart included. The claim stays: no second
    /// autonomous turn is begun. A failed write is only logged.
    pub(crate) fn mark_steer_opening_failed(&self, handle: &SteerHandle) {
        let Some(store) = self.inbound_store() else {
            return;
        };
        if let Err(err) = store.mark_opening_failed(handle.correlation_id()) {
            warn!(
                "Mesh inbound store could not mark a steer turn failed: {}",
                redact_hashes(&format!("{err:#}"))
            );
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
            let unclaimed = open
                .record
                .steer
                .as_ref()
                .is_some_and(|steer| !steer.turn_begun);
            if !unclaimed {
                return None;
            }
            let handoff = HandOff::load(self, &open.record)?;
            Some((open, handoff))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Model, ModelData};
    use crate::config::{
        AppState, Session, WorkingMode, begin_steer_turn, create_test_ctx, steer_turn_ready,
    };
    use crate::mesh::Rfc3339;
    use crate::mesh::idle::IdleSink;
    use crate::mesh::pending::{
        EscalationClass, InboundRecord, InboundStore, PENDING_TTL, SteerMark, SteerProposal,
    };
    use crate::mesh::steering::handoff::steer_opening_header;
    use crate::mesh::test_support::{
        PeerSighting, RecordingIdleSink, TestNode, TestNodeHandle, TrustList, derived_sighting,
        loopback_relay, snapshot_fixture,
    };
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio::task::JoinHandle;

    #[cfg(unix)]
    fn steer_record(sender: &PeerSighting, id: &str, received: SystemTime) -> InboundRecord {
        let (identity, destination) = (&sender.identity_hash, &sender.destination_hash);
        InboundRecord {
            id: id.to_string(),
            peer_identity: identity.clone(),
            peer_destination: destination.clone(),
            received_at: Rfc3339::at(received),
            class: EscalationClass::Proposal,
            steer: Some(SteerMark {
                handle: SteerHandle::mint(identity, destination, id).unwrap(),
                proposal: SteerProposal {
                    title: None,
                    content: format!("tidy the docs for {id}\nand the rest"),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
                turn_begun: false,
                delivered: false,
                opening_failed: false,
            }),
            ..InboundRecord::fixture()
        }
    }

    #[cfg(unix)]
    /// A running node that trusts and grants steering to the sender it returns, in a slot
    /// with a snapshot published that takes steers. The node has not heard the sender.
    async fn steering_node(
        tag: &str,
    ) -> (TestNodeHandle, Arc<MeshSlot>, PeerSighting, JoinHandle<()>) {
        let (addr, relay_handle, _) = loopback_relay().await;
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
        let mut snapshot = snapshot_fixture();
        snapshot.steering.switch_on = true;
        snapshot.steering.capable = true;
        slot.publish(snapshot);
        (node, slot, sender, relay_handle)
    }

    #[cfg(unix)]
    /// Files `sender` in the node's peer table, as its announce would, so its origin
    /// proves.
    fn heard_by(node: &TestNodeHandle, sender: &PeerSighting) {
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
    }

    #[cfg(unix)]
    /// `begin_steer_turn` offered every open steer.
    fn begin(slot: &MeshSlot, now: SystemTime) -> Option<SteerTurn> {
        slot.begin_steer_turn(slot.open_steers(now))
    }

    #[cfg(unix)]
    fn ready(slot: &MeshSlot, now: SystemTime) -> bool {
        slot.steer_turn_ready(slot.open_steers(now))
    }

    #[cfg(unix)]
    fn claimed(slot: &MeshSlot, id: &str) -> bool {
        let record = slot.inbound_store().unwrap().get(id).unwrap().unwrap();
        record.steer.unwrap().turn_begun
    }

    /// A test context on `$slot`, steering-capable with autonomous turns off.
    #[cfg(unix)]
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_takes_a_steer_turn_only_when_autonomous_and_capable() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-session").await;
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
        assert!(!ctx.steering_capable());
        assert!(!steer_turn_ready(&ctx, now));
        assert!(begin_steer_turn(&ctx, now).is_none());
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_already_handed_to_the_model_is_not_claimed_as_a_turn() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-handed").await;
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unproven_or_withheld_session_takes_no_steer_turn() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-unproven").await;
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_open_steers_give_two_turns_then_none() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-two").await;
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
        assert_eq!(first.notice.title, "(untitled steer)");
        assert_eq!(
            first.notice.peer,
            slot.who(&sender.identity_hash, &sender.destination_hash)
        );

        assert!(begin(&slot, now).is_none());
        assert!(!ready(&slot, now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_steer_is_not_claimed() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-expired").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();

        let later = now + PENDING_TTL;
        assert!(!ready(&slot, later));
        assert!(begin(&slot, later).is_none());
        assert!(!claimed(&slot, "s1"));
        assert!(
            store.claim_turn("s1").unwrap(),
            "the store itself would claim an expired steer"
        );

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_claimed_elsewhere_gives_no_turn() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-double").await;
        heard_by(&node, &sender);
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record(&sender, "s1", now), now).unwrap();

        assert!(store.claim_turn("s1").unwrap());
        assert!(!ready(&slot, now));
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_without_a_steer_gives_no_turn() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-question").await;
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claimed_steer_stays_claimed_after_a_restart() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-restart").await;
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untitled_steer_taken_as_a_turn_is_named_untitled_to_the_owner() {
        let (node, slot, sender, relay_handle) = steering_node("steer-turn-untitled").await;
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
            line.ends_with(" steered this session: (untitled steer)"),
            "{line}"
        );
        assert!(!line.contains("tidy the docs"), "{line}");

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }
}
