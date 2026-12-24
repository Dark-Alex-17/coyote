//! `coyote --worker`: a mesh node with no REPL, no full-screen UI and no envoy. With no
//! envoy attached, every peer message and ask lands in the node's inbox unanswered.

mod runs_bridge;

use crate::config::{MeshConfig, RequestContext, Session};
use crate::mesh::message::FAREWELL_BUDGET;
use crate::mesh::{MeshPaths, MeshRuntime, MeshSlot, NodeOptions, POST_STOP_GRACE, SHUTDOWN_GRACE};
use anyhow::{Result, bail};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// The most the stop waits: the farewell to peers, then the runtime's two
/// `SHUTDOWN_GRACE` windows, the second of which can run `POST_STOP_GRACE` past its
/// deadline.
const STOP_BUDGET: Duration = FAREWELL_BUDGET
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(SHUTDOWN_GRACE)
    .saturating_add(POST_STOP_GRACE);

#[cfg(unix)]
const STOP_HINT: &str = "SIGTERM or Ctrl-C stops it";
#[cfg(windows)]
const STOP_HINT: &str = "Ctrl-C stops it";

pub async fn run_worker(ctx: RequestContext) -> Result<()> {
    // Armed before the node starts, so a signal sent once the up line is out is never
    // met by the default disposition.
    let mut signals = StopSignals::install()?;
    let config = &ctx.app.config;
    let runtime = start(
        &ctx.app.mesh,
        &config.mesh,
        config.function_calling_support,
        MeshPaths::from_env(),
    )
    .await?;
    eprintln!(
        "Worker node up as {} (identity {}); {STOP_HINT}.",
        runtime.current_destination_hash(),
        runtime.fingerprint()
    );
    drop(runtime);
    serve_until(&ctx.app.mesh, signals.recv()).await?;
    eprintln!("Worker node stopped.");
    Ok(())
}

/// Starts the node on a session that lives only in memory and installs it in `slot`.
/// The slot's hook handle goes to the node, as the REPL's join passes it.
async fn start(
    slot: &Arc<MeshSlot>,
    config: &MeshConfig,
    function_calling_support: bool,
    paths: MeshPaths,
) -> Result<Arc<MeshRuntime>> {
    let mut session = Session::default();
    let runtime = MeshRuntime::start(
        config,
        function_calling_support,
        &mut session,
        paths,
        NodeOptions {
            hooks: slot.hooks(),
            ..NodeOptions::default()
        },
    )
    .await?;
    slot.install(Arc::clone(&runtime))?;
    Ok(runtime)
}

/// Serves until `shutdown` resolves, then stops the node in `slot` within `STOP_BUDGET`.
async fn serve_until(slot: &MeshSlot, shutdown: impl Future<Output = ()>) -> Result<()> {
    shutdown.await;
    match tokio::time::timeout(STOP_BUDGET, slot.stop()).await {
        Ok(stopped) => stopped.map(drop),
        Err(_) => bail!(
            "The worker's mesh node did not stop within {}s; the process exits anyway and \
             the worker can be started again",
            STOP_BUDGET.as_secs()
        ),
    }
}

#[cfg(unix)]
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

#[cfg(windows)]
struct StopSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl StopSignals {
    fn install() -> Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn recv(&mut self) {
        self.ctrl_c.recv().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::mesh::message::PeerKind;
    use crate::mesh::test_support::{
        TempDir, loopback_relay, mesh_paths, peer_message, rnsd_config,
    };
    use crate::supervisor::mailbox::EnvelopePayload;
    use tokio::sync::oneshot;

    async fn started_slot(tag: &str) -> (Arc<MeshSlot>, TempDir, tokio::task::JoinHandle<()>) {
        let (addr, relay, _) = loopback_relay().await;
        let tmp = TempDir::new(tag);
        let slot = Arc::new(MeshSlot::default());
        start(&slot, &rnsd_config(addr.port()), true, mesh_paths(&tmp))
            .await
            .unwrap();
        (slot, tmp, relay)
    }

    #[tokio::test]
    async fn the_worker_node_attaches_no_envoy_and_keeps_messages_and_asks_in_its_inbox() {
        let (slot, _tmp, relay) = started_slot("worker-inbox").await;
        assert!(slot.get().is_some());
        assert!(!slot.envoy_attached());

        slot.deliver_peer(peer_message(PeerKind::Message, "m-1", None));
        slot.deliver_peer(peer_message(PeerKind::Ask, "a-1", None));

        let (envelopes, _) = slot.peer_inbox().drain();
        let ids: Vec<&str> = envelopes
            .iter()
            .map(|envelope| match &envelope.payload {
                EnvelopePayload::Peer(message) => message.message_id.as_str(),
                other => panic!("not a peer envelope: {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["m-1", "a-1"]);
        slot.stop().await.unwrap();
        relay.abort();
    }

    #[tokio::test]
    async fn serving_waits_for_the_shutdown_and_then_stops_the_node() {
        let (slot, _tmp, relay) = started_slot("worker-serve").await;
        let (stop, stopped) = oneshot::channel::<()>();
        let mut serving = tokio::spawn({
            let slot = Arc::clone(&slot);
            async move {
                serve_until(&slot, async {
                    let _ = stopped.await;
                })
                .await
            }
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut serving)
                .await
                .is_err(),
            "serving ended before the shutdown"
        );
        assert!(slot.get().is_some());

        stop.send(()).unwrap();
        tokio::time::timeout(STOP_BUDGET, serving)
            .await
            .expect("the stop finishes within its budget")
            .unwrap()
            .unwrap();
        assert!(slot.get().is_none());
        relay.abort();
    }
}
