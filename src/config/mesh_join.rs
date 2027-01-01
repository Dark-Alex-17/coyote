//! Settling a background mesh join into the request context.

use super::mesh_snapshot::refresh_mesh_snapshot;
use super::{Input, RequestContext};
use crate::function::mesh::is_mesh_tool;
use crate::mesh::InstanceLockHeld;
use crate::repl::mesh::{JoinedNode, err_text};

use std::sync::Arc;

impl RequestContext {
    /// The context's half of a join `JoinPlan::start` finished: the session runs under
    /// the node's instance id, the in-memory `mesh.enabled` is on and the catalogs carry
    /// the mesh__* tools.
    pub(crate) fn adopt_joined_node(&mut self, node: &JoinedNode) {
        if let (Some(session), Some(id)) = (self.session.as_mut(), node.instance_id.as_deref()) {
            session.set_mesh_instance_id(id.to_string());
        }
        self.set_mesh_enabled_for_session(true);
        let app = Arc::clone(&self.app.config);
        self.refresh_mesh_tools(&app);
    }

    /// The join parked on the slot, once its task has finished: a node that came up is
    /// adopted and handed back, a refused join is one stderr line and `None`, as is a
    /// join still running or none parked. A refused join also republishes the snapshot,
    /// which said the session could be steered while the join was parked. A session
    /// already on the mesh elsewhere is told the run's own remedies rather than the
    /// REPL's `.mesh` commands.
    pub(crate) fn adopt_finished_join(&mut self) -> Option<JoinedNode> {
        match self.app.mesh.take_joined()? {
            Ok(node) => {
                self.adopt_joined_node(&node);
                Some(node)
            }
            Err(err) => {
                let text = err
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<InstanceLockHeld>())
                    .map_or_else(|| format!("{err:#}"), InstanceLockHeld::headless_text);
                err_text(&text);
                refresh_mesh_snapshot(self);
                None
            }
        }
    }

    /// Settles the join parked on the slot once its task has finished; nothing happens
    /// while it runs or when none is parked. A node that came up is adopted, its mesh
    /// tools are declared on `input` from this request on and the published snapshot is
    /// refreshed so peers see the session can be steered. The join's own lines were
    /// printed by the task when the node came up. A refused join is one stderr line, the
    /// published snapshot stops saying the session can be steered, and the session goes
    /// on without the mesh.
    pub(crate) fn settle_mesh_join(&mut self, input: &mut Input) {
        if self.adopt_finished_join().is_none() {
            return;
        }
        let mesh_tools = self
            .select_functions(input.role())
            .into_iter()
            .flatten()
            .filter(|declaration| is_mesh_tool(&declaration.name));
        for declaration in mesh_tools {
            input.set_declared(declaration, true);
        }
        refresh_mesh_snapshot(self);
    }
}
