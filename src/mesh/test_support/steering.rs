//! A node that takes steers, the steers filed on it, and their saved progress, for the
//! steering tests across the mesh, config, REPL and TUI.

use super::{PeerSighting, TestNode, TestNodeHandle, TrustList, loopback_relay, snapshot_fixture};
use crate::mesh::pending::{InboundRecord, SteerMark};
use crate::mesh::{MeshSlot, Rfc3339};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::task::JoinHandle;

/// `InboundRecord::steer_fixture` from `sender` under `id`, received at `received`.
pub(crate) fn steer_record(sender: &PeerSighting, id: &str, received: SystemTime) -> InboundRecord {
    InboundRecord {
        received_at: Rfc3339::at(received),
        ..InboundRecord::steer_fixture(&sender.identity_hash, &sender.destination_hash, id)
    }
}

/// A running node opted in to steering that trusts and grants steering to `sender`, in
/// a slot with a snapshot published that takes steers. The node has not heard the
/// sender, so its origin does not prove until `heard_by` files it.
pub(crate) async fn steering_node(
    tag: &str,
    sender: &PeerSighting,
) -> (TestNodeHandle, Arc<MeshSlot>, JoinHandle<()>) {
    let (addr, relay_handle, _) = loopback_relay().await;
    let trusted = TrustList::default().destination(&sender.destination_hash, &sender.identity_hash);
    let node = TestNode::new(tag)
        .rnsd_port(addr.port())
        .adjust(|config| config.steering.enabled = true)
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    let slot = Arc::new(MeshSlot::default());
    slot.install(node.runtime.clone()).unwrap();
    node.runtime
        .trust()
        .grant_steering(&sender.identity_hash, None, SystemTime::now())
        .unwrap();
    let mut snapshot = snapshot_fixture();
    snapshot.steering.switch_on = true;
    snapshot.steering.capable = true;
    slot.publish(snapshot);
    (node, slot, relay_handle)
}

/// Files `sender` in the node's peer table, as its announce would, so its origin
/// proves.
pub(crate) fn heard_by(node: &TestNodeHandle, sender: &PeerSighting) {
    node.runtime.peers().observe(
        PeerSighting {
            destination_hash: sender.destination_hash.clone(),
            identity_hash: sender.identity_hash.clone(),
            name_hash: sender.name_hash.clone(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
        },
        SystemTime::now(),
    );
}

/// The steer filed under `id` as `slot`'s inbound store holds it now.
pub(crate) fn steer_mark(slot: &MeshSlot, id: &str) -> SteerMark {
    let record = slot.inbound_store().unwrap().get(id).unwrap().unwrap();
    record.steer.unwrap()
}
