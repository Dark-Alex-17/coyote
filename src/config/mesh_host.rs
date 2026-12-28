//! The UI-free mesh host the REPL and the full-screen UI share.
//!
//! It owns what both front ends run around their turns: the hook bridge, the digest
//! driver behind the slot's progress hook, the idle-time driver and the envoy. Each front
//! end keeps its own notifier and its digest boundary, since the REPL refreshes the
//! digest through its shared context lock and the full-screen UI through the context it
//! owns between lines.

use super::mesh_digest::MeshDigestHook;
use super::{AppState, EnvoyRunner, MeshDigestDriver, MeshHookBridge, install_live_prefix};
use crate::mesh::MeshSlot;
use crate::mesh::events::MeshHookSink;
use crate::mesh::notify::MeshVerbError;
use crate::render::render_command_error;
use crate::repl::idle::{IdleDriver, ModelNoteTarget, SteerWatch};

use std::sync::Arc;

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
