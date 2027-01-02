use super::MeshRuntime;
use crate::mesh::routes::{Affected, Routes};
use crate::mesh::upstream::UpstreamChange;

use rns_transport::hash::AddressHash;
use std::pin::Pin;
use std::sync::Arc;

/// Route work `MeshRuntime::spawn_with_routes` runs, boxed because it borrows the runtime
/// and a transport the task looked up itself, which an opaque future cannot name.
type RouteWork<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

impl MeshRuntime {
    /// After the watch saw rnsd's upstream come back or the host's network change: every
    /// path over the interface that changed (every path, for a network change) is marked
    /// suspect, so its next request asks the network first. Runs off the watcher, which it
    /// never holds up.
    pub(super) fn after_upstream_change(self: &Arc<Self>, change: &UpstreamChange) {
        let reconnected = change.reconnected.clone();
        let moved = !change.network_changed.is_empty();
        self.spawn_with_routes(move |runtime, routes| {
            Box::pin(async move {
                let mut affected: Vec<Affected> = reconnected
                    .iter()
                    .cloned()
                    .map(Affected::Interface)
                    .collect();
                if moved {
                    affected = vec![Affected::Everything];
                }
                for affected in &affected {
                    let marked = routes.destinations_over(affected).await;
                    debug!(
                        "Mesh marked {} path(s) over {affected:?} suspect",
                        marked.len()
                    );
                    runtime.route_book.mark(marked);
                }
            })
        });
    }

    /// Runs route work off the caller as a task the node owns: registered, and ended when
    /// the node stops, so nothing drops or asks for a path after it.
    fn spawn_route_work<F, Fut>(self: &Arc<Self>, work: F)
    where
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let cancel = self.cancellation_token();
        let work = work(self.clone());
        self.register_task(tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = work => {}
            }
        }));
    }

    /// `spawn_route_work` for work that needs the node's routes: the transport is looked up
    /// on the spawned task, and the work is skipped when the node has none.
    fn spawn_with_routes<F>(self: &Arc<Self>, work: F)
    where
        F: for<'a> FnOnce(&'a Arc<Self>, Routes<'a>) -> RouteWork<'a> + Send + 'static,
    {
        self.spawn_route_work(move |runtime| async move {
            let Some(transport) = runtime.transport_handle().await else {
                return;
            };
            work(&runtime, runtime.routes(&transport)).await;
        });
    }

    /// `after_upstream_change` for an in-process interface that connected: every own path
    /// over it is marked suspect.
    pub(super) fn after_interface_back(self: &Arc<Self>, iface: AddressHash) {
        self.spawn_with_routes(move |runtime, routes| {
            Box::pin(async move {
                let marked = routes.own_destinations_over(iface).await;
                runtime.route_book.mark(marked);
            })
        });
    }
}
