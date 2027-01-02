//! The UI-free mesh host the REPL, the full-screen UI and the headless runs share.
//!
//! It owns what every front end runs around its turns: the hook bridge, the digest
//! driver behind the slot's progress hook, the idle-time driver and the envoy. Each front
//! end keeps its own notifier and its digest boundary, since the REPL refreshes the
//! digest through its shared context lock while the full-screen UI and the headless
//! hosts refresh it through the context they own between turns (`after_turn`).

use super::mesh_digest::MeshDigestHook;
use super::mesh_envoy::ENVOY_STOP_GRACE;
use super::{
    AppState, CommandPrefix, EnvoyRunner, LivePrefix, MeshDigestDriver, MeshHookBridge,
    RequestContext, install_live_prefix,
};
use crate::mesh::events::MeshHookSink;
use crate::mesh::message::FAREWELL_BUDGET;
use crate::mesh::notify::MeshVerbError;
use crate::mesh::{MeshSlot, POST_STOP_GRACE, SHUTDOWN_GRACE};
use crate::render::render_command_error;
use crate::repl::idle::{IDLE_STOP_TIMEOUT, IdleDriver, ModelNoteTarget, SteerWatch};
use crate::supervisor::notification::NotificationQueue;

use arc_swap::ArcSwap;
use std::sync::Arc;
use std::time::Duration;

/// The most the full-screen UI's shutdown waits: the idle driver's propagation fetch, the
/// envoy's worker, then the node's farewell to its peers and its runtime's stop. That stop
/// opens two `SHUTDOWN_GRACE` windows, one for the task joins and a second for the
/// transport's stop, the client joins and the handler drain, and the second can run up to
/// `POST_STOP_GRACE` past its deadline when the transport's stop uses it all. Aborting a
/// digest generation joins at once.
pub(crate) const MESH_SHUTDOWN_BUDGET: Duration = IDLE_STOP_TIMEOUT
    .saturating_add(ENVOY_STOP_GRACE)
    .saturating_add(FAREWELL_BUDGET)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

/// The slot's hooks, installed before the front end builds its screen. Nothing runs on a
/// task yet, so a front end that fails to come up leaves no worker behind.
pub(crate) struct InstalledMesh {
    app: Arc<AppState>,
    hooks: Arc<MeshHookBridge>,
    digest: Arc<parking_lot::Mutex<MeshDigestDriver>>,
}

pub(crate) struct MeshHost {
    hooks: Arc<MeshHookBridge>,
    pub(crate) digest: Arc<parking_lot::Mutex<MeshDigestDriver>>,
    pub(crate) envoy: Arc<EnvoyRunner>,
    idle: parking_lot::Mutex<Option<IdleDriver>>,
}

/// The notification queue the session holds, followed across session switches, for a
/// host that owns its context between turns. A full-screen UI line runs on a task that
/// owns the context, so the queue is re-read from the context the turn hands back; a
/// note delivered while a turn runs goes to the queue the session held when that turn
/// started.
#[derive(Clone)]
pub(crate) struct SessionQueue {
    queue: Arc<ArcSwap<NotificationQueue>>,
    prefix: LivePrefix,
}

impl SessionQueue {
    pub(crate) fn new(ctx: &RequestContext) -> Self {
        Self {
            queue: Arc::new(ArcSwap::new(Arc::clone(&ctx.notification_queue))),
            prefix: ctx.app.mesh.command_prefix().clone(),
        }
    }

    pub(crate) fn follow(&self, ctx: &RequestContext) {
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

impl MeshHost {
    /// The live prefix, the hook bridge, then the digest driver as the slot's progress
    /// hook.
    pub(crate) fn install(app: &Arc<AppState>) -> InstalledMesh {
        install_live_prefix(app.mesh.command_prefix());
        let hooks = MeshHookBridge::new(Arc::clone(app));
        app.mesh
            .set_hook_sink(Arc::clone(&hooks) as Arc<dyn MeshHookSink>);
        let digest = Arc::new(parking_lot::Mutex::new(MeshDigestDriver::new()));
        app.mesh
            .set_digest_hook(Arc::clone(&digest) as Arc<dyn MeshDigestHook>);
        InstalledMesh {
            app: Arc::clone(app),
            hooks,
            digest,
        }
    }

    /// Points the envoy, then the hook bridge, at an app state a line or the start-up
    /// join may have replaced.
    pub(crate) fn refresh(&self, app: &Arc<AppState>) {
        self.envoy.refresh(app);
        self.hooks.refresh(app);
    }

    /// Runs on the context every turn hands back. The envoy and the hook bridge follow an
    /// app state the turn replaced, and idle notes `notes`, the queue of a session it
    /// switched to, before the digest observes the session. A turn that exits, or one a
    /// quit cut short, gets no boundary refresh: the shutdown would only abort what it
    /// spawned.
    pub(crate) fn after_turn(&self, ctx: &RequestContext, notes: &SessionQueue, exiting: bool) {
        self.after_turn_then(ctx, notes, exiting, |digest| {
            digest.maybe_refresh_at_boundary(ctx);
        });
    }

    /// `after_turn` with the boundary's model call and clock injectable.
    #[cfg(test)]
    pub(crate) fn after_turn_with<F, Fut>(
        &self,
        ctx: &RequestContext,
        notes: &SessionQueue,
        exiting: bool,
        now: std::time::Instant,
        fetch: F,
    ) where
        F: Fn(super::Input) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = anyhow::Result<super::ChatText>> + Send,
    {
        self.after_turn_then(ctx, notes, exiting, |digest| {
            digest.maybe_refresh_at_boundary_with(ctx, now, fetch);
        });
    }

    fn after_turn_then(
        &self,
        ctx: &RequestContext,
        notes: &SessionQueue,
        exiting: bool,
        boundary: impl FnOnce(&mut MeshDigestDriver),
    ) {
        self.refresh(&ctx.app);
        notes.follow(ctx);
        let mut digest = self.digest.lock();
        digest.observe_session(ctx);
        if !exiting {
            boundary(&mut digest);
        }
    }

    /// The idle driver, once: whoever takes it stops it, or drops it to detach it from
    /// the slot without waiting.
    pub(crate) fn take_idle(&self) -> Option<IdleDriver> {
        self.idle.lock().take()
    }

    /// The end of the way out, once the digest and the idle driver are down: the envoy,
    /// then the node, whose refused stop goes to stderr.
    pub(crate) async fn stop_envoy_and_node(&self, mesh: Arc<MeshSlot>) {
        self.envoy.stop().await;
        if let Err(err) = mesh.stop().await {
            render_command_error(MeshVerbError::wrap(err), mesh.command_prefix().load());
        }
        // After the node's own `mesh.stopped`, so nothing left in the slot can run hooks
        // against a session on its way out.
        mesh.clear_hook_sink();
    }
}

impl InstalledMesh {
    /// Starts the idle driver delivering model notes into `target`, then the envoy,
    /// attached last.
    pub(crate) fn start_workers(self, target: impl ModelNoteTarget) -> MeshHost {
        let idle = IdleDriver::start(target, Arc::clone(&self.app));
        self.attach_workers(idle)
    }

    /// `start_workers` for a front end whose editor `watch` breaks when a steer is ready.
    pub(crate) fn start_workers_with_steering(
        self,
        target: impl ModelNoteTarget,
        watch: SteerWatch,
    ) -> MeshHost {
        let idle = IdleDriver::start_with_steering(target, Arc::clone(&self.app), watch);
        self.attach_workers(idle)
    }

    fn attach_workers(self, idle: IdleDriver) -> MeshHost {
        let envoy = EnvoyRunner::start(self.app);
        envoy.attach();
        MeshHost {
            hooks: self.hooks,
            digest: self.digest,
            envoy,
            idle: parking_lot::Mutex::new(Some(idle)),
        }
    }
}
