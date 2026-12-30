//! Settling a background mesh join into the request context.

use super::mesh_snapshot::refresh_mesh_snapshot;
use super::{Input, RequestContext};
use crate::function::mesh::is_mesh_tool;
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
    /// which said the session could be steered while the join was parked.
    pub(crate) fn adopt_finished_join(&mut self) -> Option<JoinedNode> {
        match self.app.mesh.take_joined()? {
            Ok(node) => {
                self.adopt_joined_node(&node);
                Some(node)
            }
            Err(err) => {
                err_text(&format!("{err:#}"));
                refresh_mesh_snapshot(self);
                None
            }
        }
    }

    /// Settles the join parked on the slot once its task has finished; nothing happens
    /// while it runs or when none is parked. A node that came up is adopted, its mesh
    /// tools are declared on `input` from this request on, the published snapshot is
    /// refreshed so peers see the session can be steered, and the join's lines go to
    /// stderr. A refused join is one stderr line, the published snapshot stops saying
    /// the session can be steered, and the session goes on without the mesh.
    pub(crate) fn settle_mesh_join(&mut self, input: &mut Input) {
        let Some(node) = self.adopt_finished_join() else {
            return;
        };
        let mesh_tools = self
            .select_functions(input.role())
            .into_iter()
            .flatten()
            .filter(|declaration| is_mesh_tool(&declaration.name));
        for declaration in mesh_tools {
            input.set_declared(declaration, true);
        }
        refresh_mesh_snapshot(self);
        for line in node.lines.iter().chain(&node.warnings) {
            err_text(line);
        }
    }
}
