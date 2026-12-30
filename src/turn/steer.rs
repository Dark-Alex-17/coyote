//! Autonomous steer turns at an idle prompt, for the REPL and the full-screen UI. Each
//! front end keeps its own gate on when a ready steer may open a turn: the REPL's typed
//! draft and the steers it held back, the UI's composer.

use crate::config::{RequestContext, SteerTurn, autonomous_candidates};
use crate::graph::llm::CompletionRunner;
use crate::mesh::steering::SteerRef;
use crate::repl::ask_with_branch_with_runner;
use crate::utils::AbortSignal;

use anyhow::Result;
use std::time::{Duration, SystemTime};

/// How often `moved` looks at the steer epoch, which has no notifier.
const STEER_POLL: Duration = Duration::from_secs(1);

/// When an idle front end asks whether a steer can open a turn: the store's steer epoch
/// moved since the last look, autonomous turns were switched, a turn ended, or a steer
/// found ready still waits for the front end's gate.
#[derive(Default)]
pub(crate) struct SteerWatch {
    /// The epoch and the autonomous-turns switch at the last look. `None` before the
    /// first look and after a turn, so the next look asks again: a turn can change
    /// readiness, through trust or config, without moving the epoch.
    seen: Option<(u64, bool)>,
    waiting: bool,
}

/// What a look asked the slot: the candidates it derived, and whether a steer among
/// them was ready when the epoch last moved.
pub(crate) struct SteerLook {
    pub(crate) candidates: Vec<SteerRef>,
    pub(crate) ready: bool,
}

impl SteerWatch {
    pub(crate) fn turn_ended(&mut self) {
        self.seen = None;
    }

    /// `None` while nothing moved since the last look and a ready steer, if any, waits
    /// behind a closed gate, so a closed gate costs no store read. A look derives the
    /// candidates once, for the readiness question and for a claim.
    pub(crate) fn look(
        &mut self,
        ctx: &RequestContext,
        gate_open: bool,
        now: SystemTime,
    ) -> Option<SteerLook> {
        let mark = Self::mark(ctx);
        let changed = self.seen != Some(mark);
        if !self.needs_look(changed, gate_open) {
            return None;
        }
        let candidates = autonomous_candidates(ctx, now);
        if changed {
            self.seen = Some(mark);
            self.waiting = ctx.app.mesh.steer_turn_ready(candidates.clone());
        }
        Some(SteerLook {
            candidates,
            ready: self.waiting,
        })
    }

    fn needs_look(&self, changed: bool, gate_open: bool) -> bool {
        changed || (self.waiting && gate_open)
    }

    /// Claims the newest steer `look` found ready; `None` when it found none or the
    /// steer was claimed since.
    pub(crate) fn claim(&mut self, ctx: &RequestContext, look: SteerLook) -> Option<SteerTurn> {
        if !look.ready {
            return None;
        }
        self.waiting = false;
        ctx.app.mesh.begin_steer_turn(look.candidates)
    }

    /// Resolves once the epoch or the autonomous-turns switch differs from the last
    /// look; never while the context is away.
    pub(crate) async fn moved(&self, ctx: Option<&RequestContext>) {
        let Some(ctx) = ctx else {
            return std::future::pending().await;
        };
        loop {
            tokio::time::sleep(STEER_POLL).await;
            if self.seen != Some(Self::mark(ctx)) {
                return;
            }
        }
    }

    fn mark(ctx: &RequestContext) -> (u64, bool) {
        (ctx.app.mesh.steer_epoch(), ctx.runs_autonomous_turns())
    }
}

/// Sends the steer's opening down the plain-text path, never the command parser, so a
/// steer cannot run a dot-command. Not a user turn, so the todo list's user-turn mark
/// is left alone, and with no query of the owner's there is nothing to retrieve on.
pub(crate) async fn run_steer_turn(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    turn: SteerTurn,
    runner: &mut CompletionRunner<'_>,
) -> Result<()> {
    // A typed line gets the same reset where the REPL dispatches it.
    ctx.pending_tasks_guardrail_count = 0;
    let input = turn.into_input(ctx)?;
    ask_with_branch_with_runner(ctx, abort_signal, input, false, None, runner).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::mesh::MeshSlot;
    use crate::mesh::pending::InboundStore;
    use crate::mesh::test_support::TempDir;
    use std::sync::Arc;

    fn idle_context(name: &str) -> (TempDir, Arc<InboundStore>, RequestContext) {
        let tmp = TempDir::new(name);
        let store = Arc::new(InboundStore::new(&tmp.path, "inst"));
        let slot = Arc::new(MeshSlot::default());
        slot.set_inbound_store_for_tests(Arc::clone(&store));
        let mut app = AppState::test_default();
        app.mesh = slot;
        let ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        (tmp, store, ctx)
    }

    #[test]
    fn a_look_asks_again_only_once_the_epoch_moves_or_a_turn_ends() {
        let (_tmp, store, ctx) = idle_context("steer-watch-look");
        let mut watch = SteerWatch::default();
        let now = SystemTime::now();

        assert!(watch.look(&ctx, true, now).is_some(), "the first look asks");
        assert!(
            watch.look(&ctx, true, now).is_none(),
            "the epoch has not moved"
        );

        store.bump_epoch();
        let look = watch
            .look(&ctx, true, now)
            .expect("the moved epoch asks again");
        assert!(!look.ready, "no steer is filed");
        assert!(watch.look(&ctx, true, now).is_none());

        watch.turn_ended();
        assert!(
            watch.look(&ctx, true, now).is_some(),
            "the ended turn asks again"
        );
        assert!(watch.look(&ctx, true, now).is_none());
    }

    /// A steer found ready waits for the gate without the candidates being derived
    /// again on every look, and the gate opening brings it back.
    #[test]
    fn a_waiting_steer_is_not_looked_at_again_while_the_gate_stays_closed() {
        let (_tmp, _store, ctx) = idle_context("steer-watch-gate");
        let mut watch = SteerWatch::default();
        let now = SystemTime::now();
        assert!(
            watch.look(&ctx, false, now).is_some(),
            "the first look asks"
        );
        watch.waiting = true;

        assert!(!watch.needs_look(false, false));
        assert!(watch.look(&ctx, false, now).is_none());
        assert!(watch.waiting, "the steer still waits for the gate");

        assert!(watch.needs_look(false, true));
        let look = watch
            .look(&ctx, true, now)
            .expect("the open gate looks again");
        assert!(look.ready);
    }

    /// A moved epoch and an ended turn each ask the slot again even behind a closed
    /// gate, so a draft never hides a change from the next look.
    #[test]
    fn a_closed_gate_still_looks_once_the_epoch_moves_or_a_turn_ends() {
        let (_tmp, store, ctx) = idle_context("steer-watch-closed-gate");
        let mut watch = SteerWatch::default();
        let now = SystemTime::now();
        assert!(
            watch.look(&ctx, false, now).is_some(),
            "the first look asks"
        );
        assert!(watch.look(&ctx, false, now).is_none(), "nothing moved");

        store.bump_epoch();
        assert!(
            watch.look(&ctx, false, now).is_some(),
            "the moved epoch asks again behind a closed gate"
        );
        assert!(watch.look(&ctx, false, now).is_none());

        watch.turn_ended();
        assert!(
            watch.look(&ctx, false, now).is_some(),
            "the ended turn asks again behind a closed gate"
        );
        assert!(watch.look(&ctx, false, now).is_none());
    }

    /// Flipping autonomous turns on moves no epoch, yet an idle loop waiting on `moved`
    /// wakes within one poll and looks again.
    #[tokio::test(start_paused = true)]
    async fn the_autonomous_switch_wakes_an_idle_loop_within_one_poll() {
        let (_tmp, _store, mut ctx) = idle_context("steer-watch-switch");
        let mut watch = SteerWatch::default();
        assert!(watch.look(&ctx, true, SystemTime::now()).is_some());
        assert!(watch.look(&ctx, true, SystemTime::now()).is_none());

        ctx.update_app_config(|app| app.mesh.steering.autonomous_turns = true);

        tokio::time::timeout(STEER_POLL * 2, watch.moved(Some(&ctx)))
            .await
            .expect("the switch woke no idle loop");
        assert!(
            watch.look(&ctx, true, SystemTime::now()).is_some(),
            "the switch asks the slot again"
        );
    }
}
