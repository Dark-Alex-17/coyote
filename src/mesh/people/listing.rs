//! The rows `.mesh people list` shows, built from the peer table and the trust list
//! without printing anything; the REPL renders them.

use crate::mesh::trust::{
    IdentityStanding, KeyChange, Tier, TrustRecord, TrustStore, decode_name_hash, parse_hash,
    trust_label,
};
use crate::mesh::{MeshRuntime, PeerFacts, PeerRecord, destination_address};

use rns_transport::hash::AddressHash;
use std::collections::HashMap;
use std::time::SystemTime;

/// One `.mesh people list` line: a node heard on the mesh with its trust label and the key-change
/// mark on its trust record; a denied destination nothing has announced from yet, listed
/// so the deny (and any mark it carries) is visible; or a marked record whose destination
/// has aged out of the peer table, listed so the mark outlives the row it was first shown on.
/// A session whose invite you replied to, with the reply code not yet accepted, and that
/// no other row lists is `AwaitingOnly`, so the wait shows before the session is seen.
pub(crate) enum PeerRow {
    Heard(PeerRecord, &'static str, Option<KeyChangeMark>, HeardFacts),
    DenyOnly(TrustRecord, Option<KeyChangeMark>),
    MarkedOnly(TrustRecord, &'static str, KeyChangeMark),
    AwaitingOnly {
        destination: String,
        identity: Option<String>,
        trust: &'static str,
    },
}

/// A `.mesh people list` row and, when you replied to that session's invite and it has
/// not answered since, when you did.
pub(crate) struct PeopleRow {
    pub(crate) row: PeerRow,
    pub(crate) awaiting_reply: Option<SystemTime>,
}

/// What you know about a heard row beyond its record: whether it has no route, as a row
/// the transport holds no path to (from the cached path table alone), one that said it
/// left (rendered as left instead) or one of your sessions that has ended reads; whether
/// it is one of your own sessions that the instance registry keeps as ended; and the hop
/// count of the path held to it, `None` when none is. Its user and session names come
/// from the `Namer` the table is rendered with, under the row's identity only when the
/// destination re-derives from it: `claimed_only` marks a row whose identity column is
/// the peer's word alone, which then names no user.
#[derive(Debug, Default, Clone)]
pub(crate) struct HeardFacts {
    pub(crate) no_route: bool,
    pub(crate) own_gone: bool,
    pub(crate) claimed_only: bool,
    pub(crate) hops: Option<u8>,
}

/// A trust record's key-change mark with, when the peer table has heard it, the destination
/// the same instance announces under the new identity, so the marker can name what to trust,
/// whether the marked record is denied, so it says what stays with the old key, and whether
/// the bound identity is granted every destination, so it names the verb that can take the
/// old key away.
pub(crate) struct KeyChangeMark {
    pub(crate) change: KeyChange,
    pub(crate) new_destination: Option<String>,
    pub(crate) denied: bool,
    pub(crate) identity_grants_all: bool,
}

/// Every row of `.mesh people list`: the heard peers in `records`' order, then the trust
/// records no heard peer announces from, then the sessions awaiting your reply code that
/// neither lists. `routed` is the listing's one `MeshRuntime::routed` read over every
/// heard row.
pub(crate) fn listing(
    runtime: &MeshRuntime,
    records: Vec<PeerRecord>,
    routed: &HashMap<AddressHash, u8>,
) -> Vec<PeopleRow> {
    let sessions = runtime.registered_sessions();
    let trust = runtime.trust();
    let facts: Vec<PeerFacts> = records
        .iter()
        .map(|peer| PeerFacts::of(runtime, peer, &sessions, &trust, routed))
        .collect();
    let heard: Vec<String> = records
        .iter()
        .map(|peer| peer.destination_hash.clone())
        .collect();
    let trust_records = trust.records();
    let mut rows: Vec<PeerRow> = records
        .iter()
        .zip(facts)
        .map(|(peer, facts)| {
            let standing = trust.identity_standing(&peer.identity_hash);
            let mark = key_change_mark(peer, &trust_records, standing_grants_all(standing));
            let heard = HeardFacts {
                no_route: !facts.reachable,
                own_gone: facts.own_gone,
                claimed_only: facts.claimed_only,
                hops: facts.hops,
            };
            PeerRow::Heard(peer.clone(), facts.trust_label, mark, heard)
        })
        .collect();
    let successors: Vec<(String, &PeerRecord)> = records
        .iter()
        .filter_map(|peer| {
            let name_hash = decode_name_hash(&peer.name_hash)?;
            Some(
                trust
                    .binding_conflicts(&peer.identity_hash, &name_hash)
                    .into_iter()
                    .map(move |conflict| (conflict.destination_hash, peer)),
            )
        })
        .flatten()
        .collect();
    rows.extend(unheard_rows(
        trust_records,
        &heard,
        &successors,
        |record| unheard_label(&trust, record),
        |identity| grants_all(&trust, identity),
    ));
    let mut pending = runtime.pending_connects();
    let mut rows: Vec<PeopleRow> = rows
        .into_iter()
        .map(|row| {
            let destination = match &row {
                PeerRow::Heard(peer, ..) => &peer.destination_hash,
                PeerRow::DenyOnly(record, _) | PeerRow::MarkedOnly(record, ..) => &record.hash,
                PeerRow::AwaitingOnly { destination, .. } => destination,
            };
            let awaiting_reply = pending
                .remove(destination)
                .and_then(|record| record.created.time());
            PeopleRow {
                row,
                awaiting_reply,
            }
        })
        .collect();
    let mut unlisted: Vec<_> = pending.into_values().collect();
    unlisted.sort_by(|a, b| a.destination.cmp(&b.destination));
    rows.extend(unlisted.into_iter().map(|record| {
        let identity = record.identity.as_deref().unwrap_or_default();
        PeopleRow {
            row: PeerRow::AwaitingOnly {
                trust: standing_label(&trust, identity, &record.destination),
                destination: record.destination,
                identity: record.identity,
            },
            awaiting_reply: record.created.time(),
        }
    }));
    rows
}

/// The trust column for a record no heard peer announces from: the store's verdict for the
/// identity it is bound to, so a stale record of a since-blocked identity reads
/// `blocked (user)`.
pub(crate) fn unheard_label(trust: &TrustStore, record: &TrustRecord) -> &'static str {
    standing_label(
        trust,
        record.identity.as_deref().unwrap_or_default(),
        &record.hash,
    )
}

fn standing_label(trust: &TrustStore, identity: &str, destination: &str) -> &'static str {
    trust_label(
        trust.authorize(identity, destination),
        trust.identity_standing(identity),
    )
}

fn key_change_mark(
    peer: &PeerRecord,
    trust_records: &[TrustRecord],
    identity_grants_all: bool,
) -> Option<KeyChangeMark> {
    let record = trust_records
        .iter()
        .find(|record| record.hash == peer.destination_hash)?;
    let change = record.key_changed.clone()?;
    let new_destination = decode_name_hash(&peer.name_hash)
        .zip(parse_hash(&change.seen_identity))
        .map(|(name_hash, seen)| destination_address(&name_hash, &seen).to_hex_string());
    Some(KeyChangeMark {
        change,
        new_destination,
        denied: record.denied,
        identity_grants_all,
    })
}

/// The rows for trust records no heard peer announces from, at most one per record: a
/// denied destination, with its mark when it carries one, else a marked record labelled by
/// `label_of`. `successors` pairs a superseded trusted destination with the peer now
/// announcing the same instance under another identity; `grants_all` is the standing of
/// the identity a marked record is bound to.
pub(crate) fn unheard_rows(
    records: Vec<TrustRecord>,
    heard: &[String],
    successors: &[(String, &PeerRecord)],
    label_of: impl Fn(&TrustRecord) -> &'static str,
    grants_all: impl Fn(&str) -> bool,
) -> Vec<PeerRow> {
    records
        .into_iter()
        .filter(|record| !heard.contains(&record.hash))
        .filter_map(|record| {
            let mark = record.key_changed.clone().map(|change| {
                let new_destination = successors
                    .iter()
                    .find(|(superseded, peer)| {
                        *superseded == record.hash && peer.identity_hash == change.seen_identity
                    })
                    .map(|(_, peer)| peer.destination_hash.clone());
                KeyChangeMark {
                    change,
                    new_destination,
                    denied: record.denied,
                    identity_grants_all: record.identity.as_deref().is_some_and(&grants_all),
                }
            });
            if record.denied && record.tier == Tier::Destination {
                return Some(PeerRow::DenyOnly(record, mark));
            }
            let mark = mark?;
            let label = label_of(&record);
            Some(PeerRow::MarkedOnly(record, label, mark))
        })
        .collect()
}

/// Whether the list grants `identity` every destination, which makes `.mesh access revoke
/// <destination>` of one of its instances a refusal; the lines that name what to do with
/// an old key name `access block` instead then.
pub(crate) fn grants_all(store: &TrustStore, identity: &str) -> bool {
    standing_grants_all(store.identity_standing(identity))
}

fn standing_grants_all(standing: IdentityStanding) -> bool {
    matches!(
        standing,
        IdentityStanding::Trusted {
            all_destinations: true
        }
    )
}
