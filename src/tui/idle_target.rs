//! Where idle notes land in the full-screen UI.

use crate::config::{CommandPrefix, LivePrefix, RequestContext};
use crate::repl::idle::ModelNoteTarget;
use crate::supervisor::notification::NotificationQueue;

use arc_swap::ArcSwap;
use std::sync::Arc;

/// The notification queue the session holds, followed across session switches. The run
/// loop moves the context into each line's work task, so the queue is re-read from the
/// context the line hands back; a note delivered while a line runs goes to the queue
/// the session held when that line started.
#[derive(Clone)]
pub(super) struct SessionQueue {
    queue: Arc<ArcSwap<NotificationQueue>>,
    prefix: LivePrefix,
}

impl SessionQueue {
    pub(super) fn new(ctx: &RequestContext) -> Self {
        Self {
            queue: Arc::new(ArcSwap::new(Arc::clone(&ctx.notification_queue))),
            prefix: ctx.app.mesh.command_prefix().clone(),
        }
    }

    pub(super) fn follow(&self, ctx: &RequestContext) {
        if !Arc::ptr_eq(&self.queue.load(), &ctx.notification_queue) {
            self.queue.store(Arc::clone(&ctx.notification_queue));
        }
    }
}

impl ModelNoteTarget for SessionQueue {
    fn try_deliver(&self, deliver: &mut dyn FnMut(&NotificationQueue, CommandPrefix)) {
        deliver(&self.queue.load(), self.prefix.load());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::mesh::idle::{IdleNotify, NoticeOrigin};
    use crate::mesh::notify::{Source, mesh_notification};
    use crate::tui::mesh_host::MeshHost;

    use serial_test::serial;
    use std::time::Duration;
    use tokio::time::{Instant, sleep};

    const NOTE_WAIT: Duration = Duration::from_secs(5);
    const POLL: Duration = Duration::from_millis(10);

    fn ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl)
    }

    /// A first note from a peer, which flood control admits at once.
    fn peer_note(id: &str) -> IdleNotify {
        IdleNotify {
            source: Source::Message,
            text: "peer wrote".into(),
            origin: NoticeOrigin::Peer("abcdef01".into()),
            model_note: Some(Box::new(mesh_notification(
                "mesh_message",
                id,
                "peer",
                true,
                "read it".into(),
            ))),
        }
    }

    async fn lands_in(queue: &NotificationQueue, id: &str) -> bool {
        let deadline = Instant::now() + NOTE_WAIT;
        while Instant::now() < deadline {
            if queue.drain().iter().any(|note| note.id() == Some(id)) {
                return true;
            }
            sleep(POLL).await;
        }
        false
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_peer_note_after_a_session_switch_lands_in_the_new_queue() {
        let mut ctx = ctx();
        let mesh = MeshHost::start(&ctx);
        let old_queue = Arc::clone(&ctx.notification_queue);
        ctx.notification_queue = Arc::new(NotificationQueue::new());

        mesh.after_line(&ctx, false);
        assert!(ctx.app.mesh.push_idle(peer_note("switched")));

        assert!(lands_in(&ctx.notification_queue, "switched").await);
        assert!(old_queue.drain().is_empty());
        mesh.shutdown(&ctx).await;
    }

    /// Without an idle sink the slot drops a note's model copy, so a copy reaching the
    /// queue shows the sink is installed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn the_idle_sink_is_installed_from_start_until_shutdown() {
        let ctx = ctx();
        let mesh = MeshHost::start(&ctx);
        assert!(ctx.app.mesh.push_idle(peer_note("running")));
        assert!(lands_in(&ctx.notification_queue, "running").await);

        mesh.shutdown(&ctx).await;
        assert!(ctx.app.mesh.push_idle(peer_note("stopped")));

        assert!(ctx.notification_queue.drain().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn leave_behind_detaches_the_idle_sink() {
        let ctx = ctx();
        let mesh = MeshHost::start(&ctx);
        assert!(ctx.app.mesh.push_idle(peer_note("running")));
        assert!(lands_in(&ctx.notification_queue, "running").await);

        mesh.leave_behind();
        assert!(ctx.app.mesh.push_idle(peer_note("left")));

        assert!(ctx.notification_queue.drain().is_empty());
    }
}
