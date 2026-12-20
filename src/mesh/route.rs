use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::canonical_hash;
use crate::mesh::message::FirstContactMiss;
use crate::mesh::node::MeshRuntime;
use crate::mesh::peers::PeerRecord;
use crate::mesh::request::{RequestOptions, short};
use crate::mesh::trust::same_hash;

use rns_transport::destination::DestinationDesc;
use rns_transport::hash::AddressHash;
use std::fmt;
use std::time::Duration;

/// How long a path response's announce is given to reach the peer table once it has been
/// heard, and how often the table is looked at meanwhile.
const PATH_RESPONSE_FILING_GRACE: Duration = Duration::from_secs(1);
const PATH_RESPONSE_FILING_POLL: Duration = Duration::from_millis(25);

/// The description a request links to, with whether the resolve that found it already
/// sent a path request for it during this request. A link opened on a route that asked
/// fails at once for want of a path instead of asking a second time. `foreground` marks
/// a route the user typed a command over, whose requests are foreground ones.
/// `first_contact` marks a route whose command asked the mesh for the unheard peer just
/// before; its requests carry that on as `RequestOptions::first_contact`.
#[derive(Clone, Copy)]
pub(crate) struct Route {
    pub(crate) desc: DestinationDesc,
    pub(crate) path_requested: bool,
    pub(crate) foreground: bool,
    pub(crate) first_contact: bool,
}

impl Route {
    /// A route to `desc` whose resolve sent no path request: a description held at
    /// once, or one that came back only with the path that answered.
    pub(crate) fn unasked(desc: DestinationDesc) -> Self {
        Self {
            desc,
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    }

    /// This route, for a command the user typed.
    pub(crate) fn foreground(self) -> Self {
        Self {
            foreground: true,
            ..self
        }
    }

    /// This route, marked as a first contact when `first_contact` holds. How its link
    /// asks for a path is unchanged.
    pub(crate) fn first_contact(self, first_contact: bool) -> Self {
        Self {
            first_contact: self.first_contact || first_contact,
            ..self
        }
    }

    /// `options` for a request over this route.
    pub(crate) fn options(self, options: RequestOptions) -> RequestOptions {
        RequestOptions {
            path_requested: options.path_requested || self.path_requested,
            foreground: options.foreground || self.foreground,
            first_contact: options.first_contact || self.first_contact,
            ..options
        }
    }
}

/// The destination by its address hash; `DestinationDesc` itself has no `Debug`.
impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("destination", &self.desc.address_hash.to_hex_string())
            .field("path_requested", &self.path_requested)
            .field("foreground", &self.foreground)
            .field("first_contact", &self.first_contact)
            .finish()
    }
}

impl MeshRuntime {
    /// The description `resolve_route` finds, for the tests that check what a resolve
    /// returns rather than link over it.
    #[cfg(all(test, unix))]
    pub(crate) async fn resolve_destination(
        &self,
        destination_hex: &str,
    ) -> Option<DestinationDesc> {
        self.resolve_route(destination_hex)
            .await
            .map(|route| route.desc)
    }

    /// The route a request to `destination_hex` links over, with `name` the announce's
    /// truncated name hash. A key the peer table kept from an earlier announce comes first,
    /// once it proves it derives the destination, so a restart does not wait on a fresh
    /// announce. It is answered at once when the transport already holds a description or
    /// a path for it; otherwise a single path request is sent and waited on for up to
    /// `PATH_REQUEST_TIMEOUT`, and the route says so, so the request that follows fails at
    /// its link without asking again. The kept description is returned whether or not a
    /// path arrived: `send` then holds the message on a propagation node, which needs only
    /// the key. Without such a key the transport's description is used: one it holds is
    /// answered at once with no request, even when its path has expired (the link then
    /// asks for the path itself), and one it does not hold is asked for once over the
    /// network and waited for up to `PATH_REQUEST_TIMEOUT`, coming back only with the path
    /// that answered. `None` otherwise. A peer that said it left is resolved as any other.
    pub(crate) async fn resolve_route(&self, destination_hex: &str) -> Option<Route> {
        let destination = canonical_hash(destination_hex)?;
        let address_hash = AddressHash::new_from_hex_string(&destination).ok()?;
        let transport = self.transport_handle().await?;
        let persisted = self
            .peers()
            .get(&destination)
            .and_then(|record| record.verified_destination());
        let route = match persisted {
            Some(desc) => {
                let known = transport.destination_desc(&address_hash).await.is_some()
                    || transport.has_path(&address_hash).await;
                if !known
                    && !transport
                        .await_path(&address_hash, PATH_REQUEST_TIMEOUT, None)
                        .await
                {
                    debug!(
                        "Mesh found no path to {} within {} s; using its stored key, so a send can fall back to a propagation node without asking again",
                        short(&destination),
                        PATH_REQUEST_TIMEOUT.as_secs()
                    );
                }
                Some(Route {
                    desc,
                    path_requested: !known,
                    foreground: false,
                    first_contact: false,
                })
            }
            None => transport
                .resolve_destination(&address_hash, PATH_REQUEST_TIMEOUT)
                .await
                .map(Route::unasked),
        };
        if route.is_none() {
            debug!("Mesh found no route to {}", short(&destination));
        }
        route
    }

    /// The peer table's row for `destination_hex`. A destination without one is asked for
    /// with one path request on the network, even when the transport still holds a path
    /// to it (a row swept after `PEER_TTL`), since only a fresh announce files a row. The
    /// answer is waited for up to `PATH_REQUEST_TIMEOUT`, and an announce that arrives is
    /// given `PATH_RESPONSE_FILING_GRACE` to be filed by the announce receiver. The row
    /// comes with whether this call sent that path request, which makes the link that
    /// follows a first contact; a row the table already held is returned unasked.
    pub(crate) async fn peer_asking_if_unheard(
        &self,
        destination_hex: &str,
    ) -> Result<(PeerRecord, bool), FirstContactMiss> {
        let destination = canonical_hash(destination_hex).ok_or(FirstContactMiss::NoAnswer)?;
        let peers = self.peers();
        if let Some(peer) = peers.get(&destination) {
            return Ok((peer, false));
        }
        let address_hash = AddressHash::new_from_hex_string(&destination)
            .map_err(|_| FirstContactMiss::NoAnswer)?;
        let transport = self
            .transport_handle()
            .await
            .ok_or(FirstContactMiss::NoAnswer)?;
        let mut announces = transport.recv_announces().await;
        // A held path makes the transport drop an answer that replays the announce it
        // already has, or one emitted in the same second, so that answer would file no row.
        transport.expire_path(&address_hash).await;
        transport.request_path(&address_hash, None, None).await;
        let deadline = tokio::time::Instant::now() + PATH_REQUEST_TIMEOUT;
        let mut answered_at = None;
        let mut listening = true;
        loop {
            if let Some(peer) = peers.get(&destination) {
                return Ok((peer, true));
            }
            let now = tokio::time::Instant::now();
            let gave_up = match answered_at {
                Some(at) => now >= at + PATH_RESPONSE_FILING_GRACE,
                None => now >= deadline,
            };
            if gave_up {
                break;
            }
            tokio::select! {
                event = announces.recv(), if listening => match event {
                    Ok(event) => {
                        let heard = event.destination.lock().await.desc.address_hash.to_hex_string();
                        if same_hash(&heard, &destination) {
                            answered_at.get_or_insert_with(tokio::time::Instant::now);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => listening = false,
                },
                () = tokio::time::sleep(PATH_RESPONSE_FILING_POLL) => {}
            }
        }
        if answered_at.is_some() {
            debug!(
                "Mesh heard an announce from {} but filed no peer row for it",
                short(&destination)
            );
            Err(FirstContactMiss::NotCoyote)
        } else {
            debug!(
                "Mesh got no answer to its path request for {}",
                short(&destination)
            );
            Err(FirstContactMiss::NoAnswer)
        }
    }
}
