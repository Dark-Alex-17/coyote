use super::ModelNoteTarget;
use crate::config::{CommandPrefix, RequestContext};
use crate::supervisor::notification::NotificationQueue;

use parking_lot::RwLock;
use std::sync::Arc;

/// Holds the lock only for the synchronous `deliver` call, so the guard is gone before
/// the driver awaits again. The read side is enough, since the queue's `push` takes
/// `&self`.
impl ModelNoteTarget for Arc<RwLock<RequestContext>> {
    fn try_deliver(&self, deliver: &mut dyn FnMut(&NotificationQueue, CommandPrefix)) {
        if let Some(ctx) = self.try_read() {
            deliver(
                &ctx.notification_queue,
                ctx.app.mesh.command_prefix().load(),
            );
        }
    }
}
