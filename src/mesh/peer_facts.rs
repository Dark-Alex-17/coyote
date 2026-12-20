use crate::mesh::canonical_hash;
use crate::mesh::instances::Sessions;
use crate::mesh::node::MeshRuntime;
use crate::mesh::peers::PeerRecord;
use crate::mesh::trust::{TrustStore, Verdict, row_derives, same_hash, trust_label};

use rns_transport::hash::AddressHash;
use std::collections::HashMap;

/// What both peer listings read about a heard row; reachability is derived here only.
pub(crate) struct PeerFacts {
    pub(crate) left: bool,
    pub(crate) own_gone: bool,
    pub(crate) claimed_only: bool,
    pub(crate) trust_label: &'static str,
    pub(crate) reachable: bool,
    /// The hop count of the path held to the row, from the listing's one read; `None`
    /// when no path is held.
    pub(crate) hops: Option<u8>,
    grant: Verdict,
}

/// The parsed destination hash of `peer`, as a listing asks `MeshRuntime::routed` about it.
pub(crate) fn listed_destination(peer: &PeerRecord) -> Option<AddressHash> {
    canonical_hash(&peer.destination_hash)
        .and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
}

impl PeerFacts {
    /// `routed` is the listing's one `MeshRuntime::routed` read over every row.
    pub(crate) fn of(
        runtime: &MeshRuntime,
        peer: &PeerRecord,
        sessions: &Sessions,
        trust: &TrustStore,
        routed: &HashMap<AddressHash, u8>,
    ) -> Self {
        let destination = &peer.destination_hash;
        let grant = trust.authorize(&peer.identity_hash, destination);
        let standing = trust.identity_standing(&peer.identity_hash);
        let own_gone = same_hash(&peer.identity_hash, runtime.fingerprint())
            && !sessions.running.contains_key(destination)
            && sessions.gone.contains_key(destination);
        let left = peer.left_at.is_some();
        let hops = listed_destination(peer).and_then(|hash| routed.get(&hash).copied());
        Self {
            left,
            own_gone,
            claimed_only: !row_derives(peer),
            trust_label: trust_label(grant, standing),
            reachable: hops.is_some() && !own_gone && !left,
            hops,
            grant,
        }
    }

    pub(crate) fn path_known(&self) -> bool {
        self.hops.is_some()
    }

    pub(crate) fn grant(&self) -> Verdict {
        self.grant
    }
}
