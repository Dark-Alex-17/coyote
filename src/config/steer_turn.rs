//! Autonomous steer turns, for a session that takes them.

use super::{Input, RequestContext};
use crate::mesh::steering::{SteerHandle, SteerNotice};

use anyhow::Result;
use std::time::SystemTime;

/// One claimed steer, ready to open a turn with.
pub(crate) struct SteerTurn {
    pub(crate) handle: SteerHandle,
    /// What the owner is told once the opening reaches the model.
    pub(crate) notice: SteerNotice,
    /// What the user's transcript shows for the turn.
    pub(crate) header: String,
    /// The turn's first message.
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
                ctx.app.mesh.mark_steer_opening_failed(&self.handle);
                return Err(err);
            }
        };
        ctx.attach_opening(&mut input, self.handle, self.notice);
        Ok(input)
    }
}

/// Claims the newest unclaimed steer of `unhanded_steers` and builds its turn; `None`
/// unless the session takes autonomous turns. A claimed steer never begins another.
pub(crate) fn begin_steer_turn(ctx: &RequestContext, now: SystemTime) -> Option<SteerTurn> {
    if !ctx.autonomous_turns().0 {
        return None;
    }
    ctx.app.mesh.begin_steer_turn(ctx.unhanded_steers(now))
}

/// Whether `begin_steer_turn` would begin a turn now; claims nothing.
pub(crate) fn steer_turn_ready(ctx: &RequestContext, now: SystemTime) -> bool {
    ctx.autonomous_turns().0 && ctx.app.mesh.steer_turn_ready(ctx.unhanded_steers(now))
}

/// Every steer `begin_steer_turn` could claim now, newest first; claims nothing.
pub(crate) fn claimable_steers(ctx: &RequestContext, now: SystemTime) -> Vec<SteerHandle> {
    if !ctx.autonomous_turns().0 {
        return Vec::new();
    }
    ctx.app.mesh.claimable_steers(ctx.unhanded_steers(now))
}
