//! Autonomous steer turns, for a session that takes them.

use super::RequestContext;
use super::request_context::steer_origin_holds;
use crate::mesh::steering::{SteerHandle, SteerRef};

use std::time::SystemTime;

/// One claimed steer, ready to open a turn with.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "read when the front-end opens the turn")
)]
pub(crate) struct SteerTurn {
    pub(crate) handle: SteerHandle,
    /// What the user's transcript shows for the turn.
    pub(crate) header: String,
    /// The turn's first message.
    pub(crate) opening: String,
}

/// Claims the newest unclaimed open steer and builds its turn, marking it handed to the
/// model; `None` unless the session takes autonomous turns and is steering-capable.
/// Only a steer not yet handed to the model whose sender still proves its origin is
/// taken.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "called when the front-end begins an autonomous turn"
    )
)]
pub(crate) fn begin_steer_turn(ctx: &RequestContext, now: SystemTime) -> Option<SteerTurn> {
    if !takes_steer_turns(ctx) {
        return None;
    }
    let mesh = ctx.app.mesh.as_ref();
    mesh.begin_steer_turn(
        now,
        |steer| admits_steer(ctx, steer, now),
        |handle, notice| ctx.mark_steer_handed(handle, notice),
    )
}

/// Whether `begin_steer_turn` would begin a turn now; claims nothing.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "polled while the front-end is idle")
)]
pub(crate) fn steer_turn_ready(ctx: &RequestContext, now: SystemTime) -> bool {
    takes_steer_turns(ctx)
        && ctx
            .app
            .mesh
            .steer_turn_ready(now, |steer| admits_steer(ctx, steer, now))
}

/// A graph node or a branch withholds steers, as every other delivery route does.
fn takes_steer_turns(ctx: &RequestContext) -> bool {
    !ctx.steers_withheld() && ctx.autonomous_turns().0 && ctx.steering_capable()
}

fn admits_steer(ctx: &RequestContext, steer: &SteerRef, now: SystemTime) -> bool {
    !ctx.steers_handed.lock().contains(&steer.handle)
        && steer_origin_holds(ctx.app.mesh.as_ref(), &steer.record, now)
}
