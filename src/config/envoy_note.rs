//! When this session's model may write the note in its envoy's brief.

use super::mesh_config::MeshBrief;
use super::{Input, RequestContext};
use crate::function::mesh::envoy_note;

impl RequestContext {
    /// Whether `mesh__envoy_note` is declared to this context's model, and so whether a
    /// call to it may run: the session's own model, outside a graph node or forked
    /// branch, calling functions while the mesh runs and serves an auto brief, the one
    /// mode that serves the note.
    pub(crate) fn envoy_note_open(&self) -> bool {
        self.owns_mesh_session()
            && !self.in_graph_llm_node
            && !self.forked_branch
            && self.app.mesh.takes_progress_points()
            && self.app.config.function_calling_support
            && self.current_model().supports_function_calling()
            && self.app.config.mesh.brief == MeshBrief::Auto
    }

    /// Declares `mesh__envoy_note` on `input` while `envoy_note_open` holds, and
    /// withdraws it otherwise.
    pub(crate) fn apply_envoy_note(&self, input: &mut Input) {
        input.set_declared(envoy_note::declaration(), self.envoy_note_open());
    }
}
