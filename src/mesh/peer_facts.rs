use crate::mesh::instances::Sessions;
use crate::mesh::node::MeshRuntime;
use crate::mesh::peers::PeerRecord;
use crate::mesh::trust::{TrustStore, Verdict, row_derives, same_hash, trust_label};

/// What both peer listings read about a heard row; reachability is derived here only.
pub(crate) struct PeerFacts {
    pub(crate) left: bool,
    pub(crate) own_gone: bool,
    pub(crate) claimed_only: bool,
    pub(crate) trust_label: &'static str,
    pub(crate) reachable: bool,
    path_known: bool,
    grant: Verdict,
}

impl PeerFacts {
    pub(crate) async fn of(
        runtime: &MeshRuntime,
        peer: &PeerRecord,
        sessions: &Sessions,
        trust: &TrustStore,
    ) -> Self {
        let destination = &peer.destination_hash;
        let grant = trust.authorize(&peer.identity_hash, destination);
        let standing = trust.identity_standing(&peer.identity_hash);
        let own_gone = same_hash(&peer.identity_hash, runtime.fingerprint())
            && !sessions.running.contains_key(destination)
            && sessions.gone.contains_key(destination);
        let left = peer.left_at.is_some();
        let path_known = runtime.path_known(destination).await;
        Self {
            left,
            own_gone,
            claimed_only: !row_derives(peer),
            trust_label: trust_label(grant, standing),
            reachable: path_known && !runtime.link_failed(destination) && !own_gone && !left,
            path_known,
            grant,
        }
    }

    pub(crate) fn path_known(&self) -> bool {
        self.path_known
    }

    pub(crate) fn grant(&self) -> Verdict {
        self.grant
    }
}
