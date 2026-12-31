//! Autonomous steer turns, for a session that takes them.

use super::{Input, RequestContext};
use crate::mesh::steering::{NotedStep, SteerHandle, SteerNotice, SteerRef};

use anyhow::Result;
use std::time::SystemTime;

/// One claimed steer, ready to open a turn with.
pub(crate) struct SteerTurn {
    pub(crate) handle: SteerHandle,
    /// What the owner is told once the opening reaches the model.
    pub(crate) notice: SteerNotice,
    /// What the user's transcript shows for the turn.
    pub(crate) header: String,
    pub(crate) opening: String,
}

impl SteerTurn {
    /// The input that opens the turn, the only one a front-end sends for it. It carries
    /// the steer, which the turn driver marks handed once the runner accepts it.
    /// When the input cannot be built, the opening is saved failed, so the steer goes
    /// to the next request instead of staying claimed.
    pub(crate) fn into_input(self, ctx: &RequestContext) -> Result<Input> {
        let mut input = match Input::from_str(ctx, &self.opening, None) {
            Ok(input) => input,
            Err(err) => {
                ctx.app
                    .mesh
                    .note_steer(&self.handle, NotedStep::OpeningFailed);
                return Err(err);
            }
        };
        ctx.attach_opening(&mut input, self.handle, self.notice);
        Ok(input)
    }
}

impl RequestContext {
    /// Whether this session begins turns of its own for steers: the REPL with autonomous
    /// turns switched on. A one-shot run never does, since nobody is left to see a turn
    /// begun after its last.
    pub(crate) fn runs_autonomous_turns(&self) -> bool {
        self.working_mode.is_repl() && self.autonomous_turns().0
    }
}

/// The steers an autonomous turn may be begun for now, newest first: `unhanded_steers`,
/// or none unless `runs_autonomous_turns`. Steer turns read it only here.
pub(crate) fn autonomous_candidates(ctx: &RequestContext, now: SystemTime) -> Vec<SteerRef> {
    if !ctx.runs_autonomous_turns() {
        return Vec::new();
    }
    ctx.unhanded_steers(now)
}

/// Claims the newest unclaimed steer of `autonomous_candidates` and builds its turn. A
/// claimed steer never begins another.
pub(crate) fn begin_steer_turn(ctx: &RequestContext, now: SystemTime) -> Option<SteerTurn> {
    ctx.app
        .mesh
        .begin_steer_turn(autonomous_candidates(ctx, now))
}

/// Whether `begin_steer_turn` would begin a turn now; claims nothing.
#[cfg(all(test, unix))]
pub(crate) fn steer_turn_ready(ctx: &RequestContext, now: SystemTime) -> bool {
    ctx.app
        .mesh
        .steer_turn_ready(autonomous_candidates(ctx, now))
}

/// Every steer `begin_steer_turn` could claim now, newest first; claims nothing.
pub(crate) fn claimable_steers(ctx: &RequestContext, now: SystemTime) -> Vec<SteerHandle> {
    ctx.app
        .mesh
        .claimable_steers(autonomous_candidates(ctx, now))
}
