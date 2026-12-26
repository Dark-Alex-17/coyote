//! The mesh around the full-screen UI's turns: what the REPL sets up before its prompt
//! loop, refreshes after every line and stops on the way out, in the REPL's order.
//! The REPL's idle-time driver is deliberately not hosted here, so between turns peer
//! notices reach only the log and no automatic propagation sync runs.

use super::control::{late_output, spawn_work};
use super::redirect::FdRedirect;
use super::render;
use super::sink::UiMsg;
use crate::config::mesh_digest::MeshDigestHook;
use crate::config::mesh_envoy::ENVOY_STOP_GRACE;
use crate::config::{
    EnvoyRunner, MeshDigestDriver, MeshHookBridge, RequestContext, install_live_prefix,
    publish_mesh_snapshot,
};
use crate::events::NoticeKind;
use crate::mesh::events::MeshHookSink;
use crate::mesh::message::FAREWELL_BUDGET;
use crate::mesh::snapshot::TurnState;
use crate::mesh::{MeshSlot, POST_STOP_GRACE, SHUTDOWN_GRACE};
use crate::render::{MeshVerbError, command_error_text, render_command_error};
use crate::repl::mesh::{self, MESH_NEEDS_SESSION};
use crate::worker::notices::WorkWatch;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

/// What the join at start-up leaves for the transcript: what it printed, then the error
/// it failed with.
pub(super) type JoinNotices = Vec<(NoticeKind, String)>;

/// Shown once in place of the start-up refusal of a join that had no session to
/// join with, so that refusal does not replace the splash.
const SESSION_NOTE: &str = "The mesh starts with a session; start or resume one with .session to join. (mesh.enabled is on in your config.)";

/// The most `shutdown` waits: the envoy's worker, then the node's farewell to its
/// peers and its runtime's stop. That stop opens two `SHUTDOWN_GRACE` windows, one for
/// the task joins and a second for the transport's stop, the client joins and the
/// handler drain, and the second can run up to `POST_STOP_GRACE` past its deadline
/// when the transport's stop uses it all. Aborting a digest generation joins at once.
pub(super) const MESH_SHUTDOWN_BUDGET: Duration = ENVOY_STOP_GRACE
    .saturating_add(FAREWELL_BUDGET)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

pub(super) struct MeshHost {
    slot: Arc<MeshSlot>,
    hooks: Arc<MeshHookBridge>,
    digest: Arc<parking_lot::Mutex<MeshDigestDriver>>,
    envoy: Arc<EnvoyRunner>,
    session_note: AtomicBool,
    /// Shows the worker's task notices when this config runs one in another process.
    _work_watch: Option<WorkWatch>,
}

impl MeshHost {
    /// The live prefix, the hook bridge, the digest driver as the slot's progress hook,
    /// the worker's notices when the config enables a worker, and the envoy, attached
    /// last.
    pub(super) fn start(ctx: &RequestContext) -> Arc<Self> {
        install_live_prefix(ctx.app.mesh.command_prefix());
        let hooks = MeshHookBridge::new(Arc::clone(&ctx.app));
        ctx.app
            .mesh
            .set_hook_sink(Arc::clone(&hooks) as Arc<dyn MeshHookSink>);
        let digest = Arc::new(parking_lot::Mutex::new(MeshDigestDriver::new()));
        ctx.app
            .mesh
            .set_digest_hook(Arc::clone(&digest) as Arc<dyn MeshDigestHook>);
        let work_watch = WorkWatch::for_session(&ctx.app.config.mesh, Arc::clone(&ctx.app.mesh));
        let envoy = EnvoyRunner::start(Arc::clone(&ctx.app));
        envoy.attach();
        Arc::new(Self {
            slot: Arc::clone(&ctx.app.mesh),
            hooks,
            digest,
            envoy,
            session_note: AtomicBool::new(false),
            _work_watch: work_watch,
        })
    }

    /// The join config.yaml asks for, on a work task with fds 1 and 2 captured like a
    /// turn's: the join prints, and the screen is up. The context comes back with the
    /// notices. A refusal for want of a session adds none and holds a note for
    /// `take_session_note` instead.
    pub(super) fn autostart(
        self: &Arc<Self>,
        mut ctx: RequestContext,
        ui: UnboundedSender<UiMsg>,
    ) -> JoinHandle<(RequestContext, JoinNotices)> {
        let host = Arc::clone(self);
        spawn_work(async move {
            let guard = match FdRedirect::begin(late_output(ui.clone())) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    let _ = ui.send(UiMsg::Notice {
                        kind: NoticeKind::ToolWarning,
                        text: format!("Joining the mesh without output capture: {err}"),
                    });
                    None
                }
            };
            publish_mesh_snapshot(&ctx, TurnState::working_now());
            let result = mesh::autostart(&mut ctx).await;
            host.envoy.refresh(&ctx.app);
            host.hooks.refresh(&ctx.app);
            publish_mesh_snapshot(&ctx, TurnState::idle_now());
            let captured = guard.map(FdRedirect::finish).unwrap_or_default();
            let mut notices = Vec::new();
            if !captured.trim().is_empty() {
                notices.push((NoticeKind::Routing, render::plain_text(&captured)));
            }
            if let Err(err) = result {
                if err.root_cause().to_string() == MESH_NEEDS_SESSION {
                    host.session_note.store(true, Ordering::SeqCst);
                } else {
                    let text = command_error_text(
                        &MeshVerbError::wrap(err),
                        ctx.app.mesh.command_prefix().load(),
                    );
                    notices.push((NoticeKind::ToolWarning, render::plain_text(&text)));
                }
            }
            (ctx, notices)
        })
    }

    /// The note a session-less start-up join held back, in `ctx`'s command prefix, on
    /// the first call only. A node already up by then (the line entered a session and
    /// joined) makes the note moot, and the one chance is spent all the same.
    pub(super) fn take_session_note(&self, ctx: &RequestContext) -> Option<String> {
        if !self.session_note.swap(false, Ordering::SeqCst) || ctx.app.mesh.get().is_some() {
            return None;
        }
        Some(ctx.render_hints(SESSION_NOTE).into_owned())
    }

    /// Seeds the digest's boundary fingerprint once the join is done, so the first turn's
    /// progress points have one to compare against.
    pub(super) fn observe_session(&self, ctx: &RequestContext) {
        self.digest.lock().observe_session(ctx);
    }

    /// Runs on the context every line hands back. The envoy and the hook bridge follow an
    /// app state the line replaced before the digest observes the session. A line that
    /// exits, or one a quit cut short, gets no boundary refresh: the shutdown would only
    /// abort what it spawned.
    pub(super) fn after_line(&self, ctx: &RequestContext, exiting: bool) {
        self.after_line_then(ctx, exiting, |digest| {
            digest.maybe_refresh_at_boundary(ctx);
        });
    }

    /// `after_line` with the boundary's model call and clock injectable.
    #[cfg(test)]
    pub(super) fn after_line_with<F, Fut>(
        &self,
        ctx: &RequestContext,
        exiting: bool,
        now: std::time::Instant,
        fetch: F,
    ) where
        F: Fn(crate::config::Input) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = anyhow::Result<crate::config::ChatText>> + Send,
    {
        self.after_line_then(ctx, exiting, |digest| {
            digest.maybe_refresh_at_boundary_with(ctx, now, fetch);
        });
    }

    fn after_line_then(
        &self,
        ctx: &RequestContext,
        exiting: bool,
        boundary: impl FnOnce(&mut MeshDigestDriver),
    ) {
        self.envoy.refresh(&ctx.app);
        self.hooks.refresh(&ctx.app);
        let mut digest = self.digest.lock();
        digest.observe_session(ctx);
        if !exiting {
            boundary(&mut digest);
        }
    }

    /// Stops the mesh ahead of the background tasks and the session exit. A refused stop
    /// goes to stderr, which the exit work captures and prints once the terminal is back.
    pub(super) async fn shutdown(&self, ctx: &RequestContext) {
        // Notifier first: the notices the node gives while winding down then go to
        // stderr, which the exit work captures and prints on the restored terminal,
        // instead of only to the log.
        ctx.app.mesh.clear_notifier();
        ctx.app.mesh.clear_digest_hook();
        let digest_shutdown = self.digest.lock().shutdown();
        digest_shutdown.await;
        self.envoy.stop().await;
        let mesh = Arc::clone(&ctx.app.mesh);
        if let Err(err) = mesh.stop().await {
            render_command_error(MeshVerbError::wrap(err), mesh.command_prefix().load());
        }
        // After the node's own `mesh.stopped`, so nothing left in the slot can run hooks
        // against a session on its way out.
        mesh.clear_hook_sink();
    }

    /// What can be let go of without waiting when the UI leaves a task holding the
    /// context behind, or loses it to a panic: the slot stops offering progress points,
    /// envoy runs and hooks, and a digest generation in flight is aborted by its driver's
    /// drop. A driver the stuck task has locked is left to it.
    ///
    /// The node itself is not stopped: its stop has to be awaited, and these paths are
    /// on their way out of the process without waiting on anything, so the node goes
    /// down with the process.
    pub(super) fn leave_behind(&self) {
        self.slot.clear_digest_hook();
        self.envoy.detach();
        if let Some(mut driver) = self.digest.try_lock() {
            drop(std::mem::replace(&mut *driver, MeshDigestDriver::new()));
        }
        self.slot.clear_hook_sink();
    }

    #[cfg(test)]
    pub(super) fn envoy_app(&self) -> Arc<crate::config::AppState> {
        self.envoy.app()
    }

    /// Swaps in `driver` behind the hook the slot already holds.
    #[cfg(test)]
    pub(super) fn use_digest_driver(&self, driver: MeshDigestDriver) {
        *self.digest.lock() = driver;
    }

    #[cfg(test)]
    pub(super) fn digest_driver(&self) -> &parking_lot::Mutex<MeshDigestDriver> {
        &self.digest
    }

    #[cfg(test)]
    pub(super) fn watches_work(&self) -> bool {
        self._work_watch.is_some()
    }
}
