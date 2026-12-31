//! The mesh around a headless run's turns: the shared host, a join that runs on a task
//! while the first turn goes ahead, and one bounded stop on the way out.

use super::RequestContext;
use super::mesh_host::{MeshHost, SessionQueue};
use super::mesh_snapshot::refresh_mesh_snapshot;
use crate::mesh::notify::MeshVerbError;
use crate::render::render_command_error;
use crate::repl::mesh::{JoinPlan, JoinedNode, autostart_wanted, err_text};
use crate::tui::job_kill_grace;

use anyhow::Result;
use std::future::Future;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

/// How long a run that ended on its own waits for a join still in flight before it
/// aborts it, which keeps the farewell well inside the stop's budget.
const END_OF_RUN_JOIN_WAIT: Duration = Duration::from_secs(1);

/// The most `HeadlessMesh::finish` may take: a second under the grace the runs daemon
/// gives a cancelled job before it kills it, read at runtime since a debug build can
/// shorten that grace.
pub(crate) fn headless_stop_budget() -> Duration {
    job_kill_grace().saturating_sub(Duration::from_secs(1))
}

/// Runs the join and prints its lines, then its warnings, to stderr as soon as the node
/// is up, so they show even when the run ends before a request settles the join. The
/// node comes back with both taken.
pub(super) async fn join_and_report(
    join: impl Future<Output = Result<JoinedNode>>,
) -> Result<JoinedNode> {
    let mut node = join.await?;
    let lines = mem::take(&mut node.lines);
    for line in lines.iter().chain(&mem::take(&mut node.warnings)) {
        err_text(line);
    }
    Ok(node)
}

/// Why a headless run is stopping its mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopCause {
    /// A termination signal: the process is asked to go now, so a join in flight is
    /// aborted without waiting.
    Signal,
    /// The run finished; a join in flight gets `END_OF_RUN_JOIN_WAIT` to land.
    EndOfRun,
}

/// The shared host around a headless run, with the session queue its idle driver
/// delivers model notes into.
pub(crate) struct HeadlessMesh {
    host: MeshHost,
    notes: SessionQueue,
    /// Hangs `stop` just before its last step, so a test can watch the budget cut it off.
    #[cfg(test)]
    stuck_before_the_last_clear: bool,
}

impl HeadlessMesh {
    /// Starts the mesh for a session config.yaml wants on it, or `None` with nothing
    /// installed: without a session, with the mesh off for this run (`--no-mesh` among
    /// the ways), or when the join is refused up front, which is one stderr line. The
    /// join itself runs on a task parked on the slot, so the first turn never waits for
    /// it, and prints its lines when the node comes up; each round settles it once it
    /// has finished.
    pub(crate) fn begin(ctx: &RequestContext) -> Option<Self> {
        if ctx.session.is_none() || !autostart_wanted(ctx) {
            return None;
        }
        // Prepared before anything is installed: the plan takes the slot's shared hook
        // handle, which sees the sink whenever it is set, so a refusal leaves nothing
        // to take down.
        let plan = match JoinPlan::prepare(ctx, false) {
            Ok(plan) => plan,
            Err(err) => {
                err_text(&format!("{err:#}"));
                return None;
            }
        };
        let mesh = Self::attach(ctx);
        let join = tokio::spawn(join_and_report(plan.start(Arc::clone(&ctx.app.mesh))));
        ctx.app.mesh.begin_join(join);
        refresh_mesh_snapshot(ctx);
        Some(mesh)
    }

    /// The shared host's hooks, then its idle driver delivering into the session's
    /// queue, then its envoy, with no join started.
    pub(super) fn attach(ctx: &RequestContext) -> Self {
        let notes = SessionQueue::new(ctx);
        let host = MeshHost::install(&ctx.app).start_workers(notes.clone());
        Self {
            host,
            notes,
            #[cfg(test)]
            stuck_before_the_last_clear: false,
        }
    }

    #[cfg(test)]
    pub(super) fn stuck_before_the_last_clear(mut self) -> Self {
        self.stuck_before_the_last_clear = true;
        self
    }

    /// The shared host's step after a turn. A headless turn never exits the host from
    /// inside, so the digest boundary always runs.
    pub(crate) fn after_turn(&self, ctx: &RequestContext) {
        self.host.after_turn(ctx, &self.notes, false);
    }

    /// Stops the mesh within `headless_stop_budget`; whatever is still running past it
    /// is abandoned to the process exit. The hook sink is cleared again after the budget,
    /// since a stop cut off by it never reaches its own clear.
    pub(crate) async fn finish(self, ctx: &mut RequestContext, cause: StopCause) {
        let slot = Arc::clone(&ctx.app.mesh);
        let _ = tokio::time::timeout(headless_stop_budget(), self.stop(ctx, cause)).await;
        slot.clear_hook_sink();
    }

    /// The join in flight is settled first, so a node it brought up is in the slot to say
    /// goodbye and its instance id reaches the session. The node goes before the
    /// workers: its stop sends the farewell before anything else and interrupts an envoy
    /// run itself, while the envoy's own stop can wait out `ENVOY_STOP_GRACE`, longer
    /// than the runs daemon's kill grace leaves.
    async fn stop(self, ctx: &mut RequestContext, cause: StopCause) {
        match cause {
            StopCause::Signal => {
                ctx.adopt_finished_join();
                // The abort is deliberate, so its "did not finish" outcome is dropped
                // rather than printed at termination.
                ctx.app.mesh.await_join(Duration::ZERO).await;
                let _ = ctx.app.mesh.take_joined();
            }
            StopCause::EndOfRun => {
                ctx.app.mesh.await_join(END_OF_RUN_JOIN_WAIT).await;
                ctx.adopt_finished_join();
            }
        }
        let slot = Arc::clone(&ctx.app.mesh);
        slot.clear_digest_hook();
        if let Err(err) = slot.stop().await {
            render_command_error(MeshVerbError::wrap(err), slot.command_prefix().load());
        }
        if let Some(idle) = self.host.take_idle() {
            idle.stop().await;
        }
        let digest_shutdown = self.host.digest.lock().shutdown();
        digest_shutdown.await;
        self.host.envoy.stop().await;
        #[cfg(test)]
        if self.stuck_before_the_last_clear {
            std::future::pending::<()>().await;
        }
        slot.clear_hook_sink();
    }
}
