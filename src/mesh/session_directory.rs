use crate::mesh::instances::Sessions;
use crate::mesh::node::{AddressName, MeshRuntime, NameTarget};
use crate::mesh::people::{Namer, People, YOU};
use crate::mesh::trust::{Tier, TrustStore, row_derives};

use std::collections::HashSet;

/// Your sessions on this config dir as one read of the instance registry found them, so
/// every name a lookup builds judges the same sessions running or gone. The trust list
/// and the peer table are still read when a method needs them.
pub(super) struct SessionDirectory<'a> {
    runtime: &'a MeshRuntime,
    sessions: Sessions,
}

impl<'a> SessionDirectory<'a> {
    pub(super) fn of(runtime: &'a MeshRuntime) -> Self {
        Self {
            runtime,
            sessions: runtime.registered_sessions(),
        }
    }

    /// What every human-facing line names peers from: the people section judged against
    /// your running sessions' names, your identity and your sessions on this config dir
    /// (the running ones over the gone ones the registry still keeps).
    pub(super) fn namer(&self) -> Namer {
        self.namer_with(|trust, running| trust.people(running))
    }

    /// `namer` without the names peers advertised: for a sentence that reaches a model
    /// outside a fence, such as a peer's refusal, which may only name a peer by your own
    /// aliases or its hashes.
    pub(super) fn owner_namer(&self) -> Namer {
        self.namer_with(|trust, running| trust.owner_people(running))
    }

    fn namer_with(&self, people_of: impl FnOnce(&TrustStore, &[&str]) -> People) -> Namer {
        let people = people_of(&self.runtime.trust(), &self.sessions.running_names());
        Namer::new(
            people,
            Some(self.runtime.fingerprint()),
            self.sessions.names(),
        )
    }

    /// Every session whose user is proven, as (identity, destination): your own sessions
    /// on this config dir, the peer rows whose destination re-derives from the identity,
    /// and the destination records the trust list bound to an identity when it trusted
    /// them. What `<user>/<session>` picks a session from.
    pub(super) fn known_sessions(&self) -> Vec<(String, String)> {
        let mut sessions: Vec<(String, String)> = self
            .sessions
            .running
            .keys()
            .cloned()
            .map(|destination| (self.runtime.fingerprint().to_string(), destination))
            .collect();
        sessions.extend(
            self.runtime
                .listed_peers()
                .into_iter()
                .filter(row_derives)
                .map(|peer| (peer.identity_hash, peer.destination_hash)),
        );
        sessions.extend(
            self.runtime
                .trust()
                .records()
                .into_iter()
                .filter_map(|record| {
                    (record.tier == Tier::Destination)
                        .then_some(record.identity.map(|identity| (identity, record.hash)))
                        .flatten()
                }),
        );
        sessions.sort_unstable();
        sessions.dedup();
        sessions
    }

    /// Every name the human verbs resolve: your running sessions in destination order,
    /// then the ended ones the registry keeps whose name nothing else on this list goes
    /// by, `you`, then each user's and session's addressable name in hash order, the labels
    /// you gave your own sessions among them. An unnamed session names nothing. A user's
    /// sessions are the ones `known_sessions` proves, the same set `<user>/<session>` picks
    /// from, never a row's identity column on its word.
    pub(super) fn address_names(&self) -> Vec<AddressName> {
        let fingerprint = self.runtime.fingerprint();
        let mut sessions: Vec<(String, String)> = self
            .sessions
            .running
            .iter()
            .map(|(destination, row)| (destination.clone(), row.session.clone()))
            .filter(|(_, session)| !session.trim().is_empty())
            .collect();
        sessions.sort_unstable();
        let mut ended: Vec<(String, String)> = self
            .sessions
            .gone
            .iter()
            .map(|(destination, row)| (destination.clone(), row.session.clone()))
            .filter(|(destination, session)| {
                !session.trim().is_empty()
                    && !sessions.iter().any(|(running, _)| running == destination)
            })
            .collect();
        ended.sort_unstable();
        let known = self.known_sessions();
        // `you` stands for the same sessions `you/<session>` picks from: the ones running
        // here and every proven session of this identity heard elsewhere.
        let mut own_destinations: Vec<String> = self.sessions.running.keys().cloned().collect();
        own_destinations.extend(
            known
                .iter()
                .filter(|(identity, _)| identity.eq_ignore_ascii_case(fingerprint))
                .map(|(_, destination)| destination.clone()),
        );
        own_destinations.sort_unstable();
        own_destinations.dedup();
        let mut names: Vec<AddressName> = sessions
            .into_iter()
            .map(|(destination, session)| AddressName {
                name: session,
                target: NameTarget::Session {
                    destination,
                    identity: fingerprint.to_string(),
                },
            })
            .collect();
        names.push(AddressName {
            name: YOU.to_string(),
            target: NameTarget::User {
                identity: fingerprint.to_string(),
                sessions: own_destinations,
            },
        });
        let namer = self.namer();
        let mut people: Vec<(&str, Option<&str>, &str)> = namer
            .people()
            .addressable()
            .filter(|(identity, destination, _)| destination.is_some() || !namer.is_you(identity))
            .collect();
        people.sort_unstable_by_key(|(identity, destination, _)| (*identity, *destination));
        for (identity, destination, name) in people {
            let target = match destination {
                Some(destination) if namer.is_you(identity) => NameTarget::Session {
                    destination: destination.to_string(),
                    identity: identity.to_string(),
                },
                Some(destination) => NameTarget::UserSession {
                    destination: destination.to_string(),
                    identity: identity.to_string(),
                },
                None => {
                    let mut sessions: Vec<String> = known
                        .iter()
                        .filter(|(at, _)| at.eq_ignore_ascii_case(identity))
                        .map(|(_, destination)| destination.clone())
                        .collect();
                    sessions.sort_unstable();
                    sessions.dedup();
                    NameTarget::User {
                        identity: identity.to_string(),
                        sessions,
                    }
                }
            };
            names.push(AddressName {
                name: name.to_string(),
                target,
            });
        }
        // An ended session's name stands for it only while no live name reads the same, so
        // a tombstone never makes a name ambiguous.
        let live: HashSet<String> = names.iter().map(|name| name.name.to_lowercase()).collect();
        names.extend(
            ended
                .into_iter()
                .filter(|(_, session)| !live.contains(&session.to_lowercase()))
                .map(|(destination, session)| AddressName {
                    name: session,
                    target: NameTarget::Session {
                        destination,
                        identity: fingerprint.to_string(),
                    },
                }),
        );
        names
    }
}
