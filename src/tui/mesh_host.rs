//! The mesh around the full-screen UI's turns: the shared host the REPL also runs, set
//! up before the loop, refreshed after every line and stopped on the way out, in the
//! REPL's order. Its idle-time driver leaves model notes in the session's queue, folds
//! bursts and runs the automatic propagation sync, as between REPL turns.

use super::control::{late_output, spawn_work};
use super::idle_target::SessionQueue;
use super::redirect::FdRedirect;
use super::render;
use super::sink::UiMsg;
use crate::config::mesh_envoy::ENVOY_STOP_GRACE;
use crate::config::{MeshDigestDriver, RequestContext, publish_mesh_snapshot};
use crate::events::NoticeKind;
use crate::mesh::message::FAREWELL_BUDGET;
use crate::mesh::notify::{MeshVerbError, command_error_text};
use crate::mesh::snapshot::TurnState;
use crate::mesh::{MeshSlot, POST_STOP_GRACE, SHUTDOWN_GRACE};
use crate::repl::idle::IDLE_STOP_TIMEOUT;
use crate::repl::mesh::{self, MESH_NEEDS_SESSION};
use crate::worker::notices::WorkWatch;
use std::ops::Deref;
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

/// The most `shutdown` waits: the idle driver's propagation fetch, the envoy's worker,
/// then the node's farewell to its peers and its runtime's stop. That stop opens two
/// `SHUTDOWN_GRACE` windows, one for the task joins and a second for the transport's
/// stop, the client joins and the handler drain, and the second can run up to
/// `POST_STOP_GRACE` past its deadline when the transport's stop uses it all. Aborting a
/// digest generation joins at once.
pub(super) const MESH_SHUTDOWN_BUDGET: Duration = IDLE_STOP_TIMEOUT
    .saturating_add(ENVOY_STOP_GRACE)
    .saturating_add(FAREWELL_BUDGET)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

/// The shared host with what only the full-screen UI needs on top. It derefs to the
/// shared host so the steps below read the parts they order directly.
pub(super) struct MeshHost {
    host: crate::config::mesh_host::MeshHost,
    slot: Arc<MeshSlot>,
    notes: SessionQueue,
    session_note: AtomicBool,
    /// Shows the worker's task notices when this config runs one in another process.
    _work_watch: Option<WorkWatch>,
}

impl Deref for MeshHost {
    type Target = crate::config::mesh_host::MeshHost;

    fn deref(&self) -> &Self::Target {
        &self.host
    }
}

impl MeshHost {
    /// The shared host's hooks, then the worker's notices when the config enables a
    /// worker, then its idle driver delivering into the session's queue, then its envoy,
    /// attached last.
    pub(super) fn start(ctx: &RequestContext) -> Arc<Self> {
        let notes = SessionQueue::new(ctx);
        let installed = crate::config::mesh_host::MeshHost::install(&ctx.app);
        let work_watch = WorkWatch::for_session(&ctx.app.config.mesh, Arc::clone(&ctx.app.mesh));
        let host = installed.start_workers(notes.clone());
        Arc::new(Self {
            host,
            slot: Arc::clone(&ctx.app.mesh),
            notes,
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
            host.refresh(&ctx.app);
            host.notes.follow(&ctx);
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
    /// app state the line replaced, and idle notes the queue of a session it switched to,
    /// before the digest observes the session. A line that exits, or one a quit cut
    /// short, gets no boundary refresh: the shutdown would only abort what it spawned.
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
        self.refresh(&ctx.app);
        self.notes.follow(ctx);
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
        if let Some(idle) = self.take_idle() {
            idle.stop().await;
        }
        self.stop_envoy_and_node(Arc::clone(&ctx.app.mesh)).await;
    }

    /// What can be let go of without waiting when the UI leaves a task holding the
    /// context behind, or loses it to a panic: the slot stops offering progress points,
    /// envoy runs, idle notes and hooks, a digest generation in flight is aborted by its
    /// driver's drop, and the idle driver's drop takes down its loop and the fetch it
    /// owns. A digest driver the stuck task has locked is left to it.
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
        drop(self.take_idle());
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
