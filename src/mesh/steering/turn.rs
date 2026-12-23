//! Claiming and building one autonomous steer turn.

use super::handoff::HandOff;
use super::{SteerHandle, SteerRef};
use crate::config::{SteerNotice, SteerTurn};
use crate::mesh::MeshSlot;
use crate::mesh::pending::SteerMark;
use crate::mesh::redact_hashes;

use log::warn;
use std::time::SystemTime;

impl MeshSlot {
    /// Claims the newest open steer whose turn nobody has begun, passes it to
    /// `hand_over` so no later route adds it again, and builds its turn. Each steer is
    /// claimed once, across restarts. Whether the session takes autonomous turns is the
    /// caller's to judge.
    pub(crate) fn begin_steer_turn(
        &self,
        now: SystemTime,
        hand_over: impl FnOnce(&SteerHandle, SteerNotice),
    ) -> Option<SteerTurn> {
        for (open, handoff) in self.renderable_steers(now) {
            let Some(steer) = open.record.steer.as_ref() else {
                continue;
            };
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
            let record = &open.record;
            hand_over(
                &open.handle,
                SteerNotice {
                    peer: self.who(&record.peer_identity, &record.peer_destination),
                    title: notice_title(steer),
                },
            );
            return Some(SteerTurn {
                handle: open.handle,
                header: handoff.header().to_string(),
                opening: handoff.as_opening(),
            });
        }
        None
    }

    /// Whether `begin_steer_turn` would find a steer to claim; claims nothing.
    pub(crate) fn steer_turn_ready(&self, now: SystemTime) -> bool {
        self.renderable_steers(now).next().is_some()
    }

    fn renderable_steers(&self, now: SystemTime) -> impl Iterator<Item = (SteerRef, HandOff)> {
        self.open_steers(now).into_iter().filter_map(|open| {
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

fn notice_title(steer: &SteerMark) -> String {
    let proposal = &steer.proposal;
    proposal
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| proposal.content.lines().next().unwrap_or_default())
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Model, ModelData};
    use crate::config::{
        AppState, Session, WorkingMode, begin_steer_turn, create_test_ctx, steer_turn_ready,
    };
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::{
        EscalationClass, InboundRecord, InboundStore, PENDING_TTL, SteerProposal,
    };
    use crate::mesh::steering::handoff::steer_opening_header;
    use crate::mesh::test_support::{
        TestNode, TestNodeHandle, TrustList, fake_hash, loopback_relay, snapshot_fixture,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::task::JoinHandle;

    #[cfg(unix)]
    fn identity() -> String {
        fake_hash(0x17)
    }

    #[cfg(unix)]
    fn destination() -> String {
        fake_hash(0x43)
    }

    #[cfg(unix)]
    fn steer_record(id: &str, received: SystemTime) -> InboundRecord {
        InboundRecord {
            id: id.to_string(),
            peer_identity: identity(),
            peer_destination: destination(),
            received_at: Rfc3339::at(received),
            class: EscalationClass::Proposal,
            steer: Some(SteerMark {
                handle: SteerHandle::mint(&identity(), &destination(), id).unwrap(),
                proposal: SteerProposal {
                    title: None,
                    content: format!("tidy the docs for {id}\nand the rest"),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
                turn_begun: false,
            }),
            ..InboundRecord::fixture()
        }
    }

    #[cfg(unix)]
    /// A running node that takes steers from `identity()` at `destination()`, in a slot
    /// with a snapshot published that takes them.
    async fn steering_node(tag: &str) -> (TestNodeHandle, Arc<MeshSlot>, JoinHandle<()>) {
        let (addr, relay_handle, _) = loopback_relay().await;
        let trusted = TrustList::default().destination(&destination(), &identity());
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
            .grant_steering(&identity(), None, SystemTime::now())
            .unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.steering.switch_on = true;
        snapshot.steering.capable = true;
        slot.publish(snapshot);
        (node, slot, relay_handle)
    }

    #[cfg(unix)]
    /// `begin_steer_turn`, keeping what it handed over.
    fn begin(slot: &MeshSlot, now: SystemTime) -> Option<(SteerTurn, SteerHandle, SteerNotice)> {
        let mut handed = None;
        let turn = slot.begin_steer_turn(now, |handle, notice| {
            handed = Some((handle.clone(), notice));
        });
        match (turn, handed) {
            (Some(turn), Some((handle, notice))) => Some((turn, handle, notice)),
            (None, None) => None,
            (turn, handed) => panic!(
                "a turn is begun exactly when a steer is handed over: turn {}, handed {}",
                turn.is_some(),
                handed.is_some()
            ),
        }
    }

    #[cfg(unix)]
    fn claimed(slot: &MeshSlot, id: &str) -> bool {
        let record = slot.inbound_store().unwrap().get(id).unwrap().unwrap();
        record.steer.unwrap().turn_begun
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_takes_a_steer_turn_only_when_autonomous_and_capable() {
        let (_node, slot, relay_handle) = steering_node("steer-turn-session").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(steer_record("s1", now - Duration::from_secs(1)), now)
            .unwrap();
        store.upsert(steer_record("s2", now), now).unwrap();
        assert!(slot.steer_turn_ready(now));

        let mut ctx = create_test_ctx();
        ctx.app = Arc::new(AppState {
            mesh: slot.clone(),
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
        assert!(ctx.steers_handed.lock().contains(&turn.handle));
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
        assert!(ctx.steers_handed.lock().contains(&second.handle));
        assert!(claimed(&slot, "s1"));
        assert!(begin_steer_turn(&ctx, now).is_none());
        assert!(!steer_turn_ready(&ctx, now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_open_steers_give_two_turns_then_none() {
        let (_node, slot, relay_handle) = steering_node("steer-turn-two").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(steer_record("s1", now - Duration::from_secs(1)), now)
            .unwrap();
        store.upsert(steer_record("s2", now), now).unwrap();

        assert!(slot.steer_turn_ready(now));
        assert!(slot.steer_turn_ready(now));
        assert!(
            !claimed(&slot, "s1") && !claimed(&slot, "s2"),
            "ready claims nothing"
        );

        let (first, first_handed, first_notice) = begin(&slot, now).unwrap();
        let (second, second_handed, _) = begin(&slot, now).unwrap();
        assert_ne!(first.handle, second.handle);
        assert_eq!(first_handed, first.handle);
        assert_eq!(second_handed, second.handle);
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
        assert_eq!(first_notice.title, "tidy the docs for s2");
        assert_eq!(first_notice.peer, slot.who(&identity(), &destination()));

        assert!(begin(&slot, now).is_none());
        assert!(!slot.steer_turn_ready(now));

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_steer_is_not_claimed() {
        let (_node, slot, relay_handle) = steering_node("steer-turn-expired").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record("s1", now), now).unwrap();

        let later = now + PENDING_TTL;
        assert!(!slot.steer_turn_ready(later));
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
        let (_node, slot, relay_handle) = steering_node("steer-turn-double").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store.upsert(steer_record("s1", now), now).unwrap();

        assert!(store.claim_turn("s1").unwrap());
        assert!(!slot.steer_turn_ready(now));
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_without_a_steer_gives_no_turn() {
        let (_node, slot, relay_handle) = steering_node("steer-turn-question").await;
        let now = SystemTime::now();
        let question = InboundRecord {
            id: "q1".to_string(),
            peer_identity: identity(),
            peer_destination: destination(),
            received_at: Rfc3339::at(now),
            ..InboundRecord::fixture()
        };
        slot.inbound_store().unwrap().upsert(question, now).unwrap();

        assert!(!slot.steer_turn_ready(now));
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claimed_steer_stays_claimed_after_a_restart() {
        let (node, slot, relay_handle) = steering_node("steer-turn-restart").await;
        let now = SystemTime::now();
        let store = slot.inbound_store().unwrap();
        store
            .upsert(steer_record("s1", now - Duration::from_secs(1)), now)
            .unwrap();
        store.upsert(steer_record("s2", now), now).unwrap();
        let (first, _, _) = begin(&slot, now).unwrap();

        let cache_dir = store.path().parent().unwrap().parent().unwrap();
        let reopened = InboundStore::new(cache_dir, &node.runtime.current_instance_id());
        assert_eq!(reopened.path(), store.path());
        slot.set_inbound_store_for_tests(Arc::new(reopened));

        let (second, _, _) = begin(&slot, now).unwrap();
        assert_ne!(second.handle, first.handle);
        assert!(begin(&slot, now).is_none());

        assert!(slot.stop().await.unwrap());
        relay_handle.abort();
    }
}
