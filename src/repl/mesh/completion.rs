use crate::config::rns_block::{self, RnsConfig};
use crate::config::{RequestContext, map_completion_values, paths};
use crate::mesh::card::DISPLAY_NAME_MAX_CHARS;
use crate::mesh::envoy_sessions::EnvoySessions;
use crate::mesh::idle::plural;
use crate::mesh::knocks::KnockRecord;
use crate::mesh::pending::{InboundKind, InboundRecord};
use crate::mesh::people::UNNAMED;
use crate::mesh::shares::GLOB_METACHARACTERS;
use crate::mesh::trust::{
    Decision, IdentityStanding, OverlayRecord, Rule, Tier, TrustRecord, Verdict, row_derives,
    same_hash, trust_label,
};
use crate::mesh::wire_path::WIRE_PATH_MAX_BYTES;
use crate::mesh::{
    AddressName, MeshPaths, MeshRuntime, NameTarget, PeerRecord, Rfc3339, RnsdLocator, age_text,
    canonical_hash, capped_peer_text, display_text, peer_session_name, redact_hashes, rfc3339_utc,
    short,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::time::SystemTime;

fn push_missing(values: &mut Vec<(String, Option<String>)>, extra: Vec<(String, Option<String>)>) {
    for (value, description) in extra {
        if values.iter().any(|(present, _)| *present == value) {
            continue;
        }
        values.push((value, description));
    }
}

/// The `.mesh` paths whose arguments complete. `mesh_completion` matches on these names
/// rather than on literals, so a test can hold each one against the command table and a
/// renamed row cannot silently lose its completion.
mod mesh_path {
    use super::super::steering_command::{AUTONOMOUS, EXCLUDE, GRANT, GROUP, INCLUDE, REVOKE};

    pub(super) const ON: (&str, &str) = ("", "on");
    pub(super) const OFF: (&str, &str) = ("", "off");
    pub(super) const CONNECT: (&str, &str) = ("", "connect");
    pub(super) const STATUS: (&str, &str) = ("", "status");
    pub(super) const SESSION: (&str, &str) = ("", "session");
    pub(super) const DOCTOR: (&str, &str) = ("", "doctor");
    pub(super) const PEOPLE_NAME: (&str, &str) = ("people", "name");
    pub(super) const PEOPLE_INFO: (&str, &str) = ("people", "info");
    pub(super) const PEOPLE_STATUS: (&str, &str) = ("people", "status");
    pub(super) const ACCESS_TRUST: (&str, &str) = ("access", "trust");
    pub(super) const ACCESS_REVOKE: (&str, &str) = ("access", "revoke");
    pub(super) const ACCESS_BLOCK: (&str, &str) = ("access", "block");
    pub(super) const ACCESS_UNBLOCK: (&str, &str) = ("access", "unblock");
    pub(super) const ACCESS_FORGET: (&str, &str) = ("access", "forget");
    pub(super) const ACCESS_ASK: (&str, &str) = ("access", "ask");
    pub(super) const INVITE_CREATE: (&str, &str) = ("invite", "create");
    pub(super) const NETWORK_FIND: (&str, &str) = ("network", "find");
    pub(super) const NETWORK_REMOVE: (&str, &str) = ("network", "remove");
    pub(super) const STEERING_GRANT: (&str, &str) = (GROUP, GRANT);
    pub(super) const STEERING_REVOKE: (&str, &str) = (GROUP, REVOKE);
    pub(super) const STEERING_EXCLUDE: (&str, &str) = (GROUP, EXCLUDE);
    pub(super) const STEERING_INCLUDE: (&str, &str) = (GROUP, INCLUDE);
    pub(super) const STEERING_AUTONOMOUS: (&str, &str) = (GROUP, AUTONOMOUS);
    pub(super) const MESSAGING_SEND: (&str, &str) = ("messaging", "send");
    pub(super) const MESSAGING_BROADCAST: (&str, &str) = ("messaging", "broadcast");
    pub(super) const MESSAGING_INBOX: (&str, &str) = ("messaging", "inbox");
    pub(super) const MESSAGING_FOLLOW_UP: (&str, &str) = ("messaging", "follow-up");
    pub(super) const ENVOY_BRIEF: (&str, &str) = ("envoy", "brief");
    pub(super) const ENVOY_MEMORY: (&str, &str) = ("envoy", "memory");
    pub(super) const ENVOY_ANSWER: (&str, &str) = ("envoy", "answer");
    pub(super) const ENVOY_DISMISS: (&str, &str) = ("envoy", "dismiss");
    pub(super) const FILES_LIST: (&str, &str) = ("files", "list");
    pub(super) const FILES_ALLOW: (&str, &str) = ("files", "allow");
    pub(super) const FILES_DENY: (&str, &str) = ("files", "deny");
    pub(super) const FILES_UNSHARE: (&str, &str) = ("files", "unshare");
    pub(super) const FILES_GRANT: (&str, &str) = ("files", "grant");
    pub(super) const FILES_REFUSE: (&str, &str) = ("files", "refuse");
    pub(super) const FILES_REQUEST: (&str, &str) = ("files", "request");
    pub(super) const FILES_FETCH: (&str, &str) = ("files", "fetch");
    pub(super) const WORK_GRANT: (&str, &str) = ("work", "grant");
    pub(super) const WORK_REVOKE: (&str, &str) = ("work", "revoke");
    pub(super) const WORK_GRANTS: (&str, &str) = ("work", "grants");
    pub(super) const WORK_QUEUE: (&str, &str) = ("work", "queue");
    pub(super) const WORK_CANCEL: (&str, &str) = ("work", "cancel");
    pub(super) const TASK_SEND: (&str, &str) = ("task", "send");
    pub(super) const TASK_CANCEL: (&str, &str) = ("task", "cancel");
    pub(super) const CONFIG_ROTATE_IDENTITY: (&str, &str) = ("config", "rotate-identity");

    #[cfg(test)]
    pub(super) const ALL: &[(&str, &str)] = &[
        ON,
        OFF,
        CONNECT,
        STATUS,
        SESSION,
        DOCTOR,
        PEOPLE_NAME,
        PEOPLE_INFO,
        PEOPLE_STATUS,
        ACCESS_TRUST,
        ACCESS_REVOKE,
        ACCESS_BLOCK,
        ACCESS_UNBLOCK,
        ACCESS_FORGET,
        ACCESS_ASK,
        INVITE_CREATE,
        NETWORK_FIND,
        NETWORK_REMOVE,
        STEERING_GRANT,
        STEERING_REVOKE,
        STEERING_EXCLUDE,
        STEERING_INCLUDE,
        STEERING_AUTONOMOUS,
        MESSAGING_SEND,
        MESSAGING_BROADCAST,
        MESSAGING_INBOX,
        MESSAGING_FOLLOW_UP,
        ENVOY_BRIEF,
        ENVOY_MEMORY,
        ENVOY_ANSWER,
        ENVOY_DISMISS,
        FILES_LIST,
        FILES_ALLOW,
        FILES_DENY,
        FILES_UNSHARE,
        FILES_GRANT,
        FILES_REFUSE,
        FILES_REQUEST,
        FILES_FETCH,
        WORK_GRANT,
        WORK_REVOKE,
        WORK_GRANTS,
        WORK_QUEUE,
        WORK_CANCEL,
        TASK_SEND,
        TASK_CANCEL,
        CONFIG_ROTATE_IDENTITY,
    ];
}

/// The word an access verb takes first: `user` for every session of a user, now and
/// later, `session` for one; `forget` takes a user only, and `revoke` also `--stale`.
fn access_reach_values(verb: &str) -> Vec<(String, Option<String>)> {
    let user = (
        "user ".to_string(),
        Some("every session of a user, now and later".to_string()),
    );
    let session = ("session ".to_string(), Some("one session".to_string()));
    match verb {
        "forget" => vec![user],
        "revoke" => vec![
            user,
            session,
            (
                "--stale".to_string(),
                Some("trusted sessions not seen lately".to_string()),
            ),
        ],
        _ => vec![user, session],
    }
}

/// The flags an access verb takes once `reach` and who are given, `after` being the words
/// since then with the token being typed last: each offered once, nothing while a value is
/// being typed, and `--yes`, `--dry-run` and `--confirm`, which are alternatives, all
/// dropping once one is present.
fn access_flag_values(verb: &str, reach: &str, after: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = after.split_last() else {
        return Vec::new();
    };
    if matches!(prior.last(), Some(&("--note" | "--confirm"))) {
        return Vec::new();
    }
    let flags: &[&str] = match (verb, reach) {
        ("trust" | "unblock", _) => &["--yes"],
        ("block", _) => &["--yes", "--note "],
        ("revoke", "session") => &["--yes", "--dry-run"],
        ("revoke" | "forget", "user") => &["--dry-run", "--confirm "],
        _ => &[],
    };
    let alternatives = ["--yes", "--dry-run", "--confirm"];
    let decided = prior.iter().any(|word| alternatives.contains(word));
    flags
        .iter()
        .map(|flag| (*flag, flag.trim_end()))
        .filter(|(_, flag)| !(prior.contains(flag) || decided && alternatives.contains(flag)))
        .map(|(flag, _)| (flag.to_string(), None))
        .collect()
}

/// `--user` and `--session` for `.mesh connect` once a word of the code is typed, `rest`
/// being everything after the verb; neither once one is given, since they are
/// alternatives.
fn mesh_completion_connect(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    let has_code = prior.iter().any(|word| !word.starts_with("--"));
    if !has_code || prior.contains(&"--user") || prior.contains(&"--session") {
        return Vec::new();
    }
    map_completion_values(vec!["--user", "--session"])
}

/// Words for `.mesh invite create`, `rest` being everything after the verb: the flags not
/// yet given, `--user` and `--session` both dropping once either is present, and after
/// `--expires` a few lifetimes. `--uses` and `--label` take a value nothing suggests.
fn mesh_completion_invite_create(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    match prior.last() {
        Some(&"--expires") => return map_completion_values(vec!["1h", "24h", "7d"]),
        Some(&("--uses" | "--label")) => return Vec::new(),
        _ => {}
    }
    let scoped = prior.contains(&"--user") || prior.contains(&"--session");
    ["--user", "--session", "--expires ", "--uses ", "--label "]
        .into_iter()
        .filter(|flag| match *flag {
            "--user" | "--session" => !scoped,
            flag => !prior.contains(&flag.trim_end()),
        })
        .map(|flag| (flag.to_string(), None))
        .collect()
}

/// The flags of `.mesh network find` not given yet, `rest` being everything after the verb.
fn mesh_completion_network_find(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    ["--keep", "--yes"]
        .into_iter()
        .filter(|flag| !prior.contains(flag))
        .map(|flag| (flag.to_string(), None))
        .collect()
}

/// The entries Coyote added to `rns`, by name, then `--yes`.
fn network_remove_values(rns: Option<&RnsConfig>) -> Vec<(String, Option<String>)> {
    let mut values: Vec<(String, Option<String>)> = rns
        .map(|rns| rns.added().map(|name| (name.to_string(), None)).collect())
        .unwrap_or_default();
    values.push(("--yes".to_string(), None));
    values
}

/// The flags of `.mesh work grant` not given yet once the user is named, `rest` being
/// everything after the verb; nothing after a flag that takes a value, and neither
/// `--profiles` nor `--all-profiles` once either is present, since they are alternatives.
fn mesh_completion_work_grant(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    let valued = [
        "--profiles ",
        "--concurrency ",
        "--max-queued ",
        "--max-tokens-per-day ",
        "--max-cost-usd-per-day ",
        "--run-timeout-secs ",
        "--label ",
        "--note ",
    ];
    if prior
        .last()
        .is_some_and(|last| valued.iter().any(|flag| flag.trim_end() == *last))
    {
        return Vec::new();
    }
    let scoped = prior.contains(&"--profiles") || prior.contains(&"--all-profiles");
    valued
        .into_iter()
        .chain(["--all-profiles", "--yes"])
        .filter(|flag| match *flag {
            "--profiles " | "--all-profiles" => !scoped,
            flag => !prior.contains(&flag.trim_end()),
        })
        .map(|flag| (flag.to_string(), None))
        .collect()
}

/// The flags of `.mesh task send` once the session is named, `rest` being everything
/// after the verb: nothing after a flag that takes a value, `--param` and `--file` every
/// time since they repeat, and each other flag until it is given.
fn mesh_completion_task_send(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    let valued = [
        "--profile ",
        "--param ",
        "--file ",
        "--expires-in ",
        "--thread ",
    ];
    if prior
        .last()
        .is_some_and(|last| valued.iter().any(|flag| flag.trim_end() == *last))
    {
        return Vec::new();
    }
    valued
        .into_iter()
        .chain(["--yes"])
        .filter(|flag| match *flag {
            "--param " | "--file " => true,
            flag => !prior.contains(&flag.trim_end()),
        })
        .map(|flag| (flag.to_string(), None))
        .collect()
}

/// Words for `.mesh messaging inbox`, `rest` being everything after the verb: `clear` and
/// `--purge-files` until one is given; after `clear`, `--yes`; after `--purge-files`,
/// `--yes` and `--dry-run`, each dropping once its partner is present.
fn mesh_completion_inbox(rest: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((_, prior)) = rest.split_last() else {
        return Vec::new();
    };
    let flags: &[&str] = if prior.contains(&"clear") {
        &["--yes"]
    } else if prior.contains(&"--purge-files") {
        &["--yes", "--dry-run"]
    } else {
        &["clear", "--purge-files"]
    };
    let excluded = |flag: &str| match flag {
        "--yes" => prior.contains(&"--dry-run"),
        "--dry-run" => prior.contains(&"--yes"),
        _ => false,
    };
    let mut values = Vec::new();
    for flag in flags {
        if prior.contains(flag) || excluded(flag) {
            continue;
        }
        values.push(((*flag).to_string(), None));
    }
    values
}

fn heard_peers(runtime: &MeshRuntime) -> Vec<PeerRecord> {
    let mut peers = runtime.listed_peers();
    peers.sort_by_key(|peer| std::cmp::Reverse(peer.last_seen));
    peers
}

/// The knock cache as `.mesh access requests` would list it; an unreadable cache completes to
/// nothing rather than failing the key press.
fn cached_knocks(runtime: &MeshRuntime, now: SystemTime) -> Vec<KnockRecord> {
    runtime.pending_knocks(now).unwrap_or_else(|err| {
        debug!(
            "knock cache unreadable while completing `.mesh`: {}",
            redact_hashes(&format!("{err:#}"))
        );
        Vec::new()
    })
}

fn blocked_identities(runtime: &MeshRuntime) -> HashSet<String> {
    runtime
        .trust()
        .blocked()
        .into_iter()
        .map(|record| record.hash)
        .collect()
}

/// The block list, identities or destinations, each as `blocked . {since}`.
fn blocked_rows(records: Vec<OverlayRecord>) -> Vec<(String, Option<String>)> {
    let now = SystemTime::now();
    records
        .into_iter()
        .map(|record| {
            (
                record.hash,
                Some(format!("blocked . {}", age_text(now, record.added_at))),
            )
        })
        .collect()
}

/// Which cache a destination completion row came from, the peer table taking precedence
/// over the knock cache, and both over the trust list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestinationSource {
    Peer,
    Knock,
    Record,
}

/// One destination as the caches know it, what a verb's filter decides on and what
/// `destination_row` renders.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DestinationCandidate {
    source: DestinationSource,
    destination: String,
    /// Empty for a deny the list holds without knowing the identity.
    identity: String,
    /// The record's label, else the announced name, cut to the display cap.
    name: Option<String>,
    /// The age of the sighting; `None` for a record no cache has heard from.
    heard: Option<String>,
    /// A knocker's intro, cut to the display cap; a peer-table row carries none even
    /// when the destination also knocked.
    extra: Option<String>,
    /// Whether the sighting shown kept the name hash, which is what `trust` needs to
    /// prove the binding. The verb reads the same sighting: the peer-table row when
    /// there is one, else the newest knock, so an older knock proves nothing here.
    provable: bool,
    /// Whether a destination record that is not denied stands for it.
    trusted_record: bool,
    verdict: Verdict,
    standing: IdentityStanding,
    /// The standing of the record's own identity when the sighting shown is held under
    /// another key; `None` when there is no record or the two agree.
    record_standing: Option<IdentityStanding>,
    /// What the row offers to type in place of the hash, when the verbs resolve it back
    /// to this destination and nothing else.
    typed: Option<TypedName>,
}

/// A name of yours a completion row offers as its value: a session running here, or the
/// trust label on the row's grant or on its identity's.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TypedName {
    Session(String),
    Label(String),
}

impl DestinationCandidate {
    /// Where the row sorts: your sessions, then the names you can type, then rows whose
    /// user or session has a name, then the rest.
    fn group(&self) -> u8 {
        match &self.typed {
            Some(TypedName::Session(_)) => 0,
            Some(TypedName::Label(_)) => 1,
            None if self.named() => 2,
            None => 3,
        }
    }

    /// Whether the row's `<user> / <session>` carries a name rather than two short hashes.
    fn named(&self) -> bool {
        // A row nothing names reads `unnamed / <dest8>` with no identity, else
        // `<id8> / <dest8>`, whether its identity is proven or only claimed.
        let session = short(&self.destination).to_ascii_lowercase();
        let unnamed = format!("{UNNAMED} / {session}");
        let hashed = match self.identity.as_str() {
            "" => unnamed.clone(),
            identity => format!("{} / {session}", short(identity).to_ascii_lowercase()),
        };
        self.name
            .as_deref()
            .is_some_and(|name| name != unnamed && name != hashed)
    }
}

/// What a `.mesh` verb accepts as its destination argument; the only thing that differs
/// between the verbs' completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestinationFilter {
    /// `knock`: the peer table less what the verb refuses, a blocked destination and a
    /// blocked identity's instances.
    Heard,
    /// `info`: the peer table and the knock cache.
    HeardOrKnocked,
    /// `status`, `message`, `fetch`, `request`: heard peers the list allows, which is what the
    /// sender checks before anything leaves the node.
    TrustedAndHeard,
    /// `trust`: heard peers whose row kept the name hash and knockers whose newest knock
    /// did, the two sightings the verb proves the binding from, less a blocked identity's,
    /// which `trust` refuses until `.mesh access unblock`, a refused destination included, since
    /// `trust` lifts the deny.
    Trustable,
    /// `block`: heard peers and knockers not already blocked, an identity-covered
    /// instance included, less a blocked identity's, which the block already silences.
    Blockable,
    /// `revoke session`: the destination records, heard or not, less one whose identity
    /// is trusted for all destinations, which the verb refuses and points at `revoke user`.
    TrustedRecord,
    /// `allow --peer`, `shares --peer`: the destination records, heard or not, denied ones
    /// left out; the share verbs refuse nothing on trust grounds.
    DestinationRecord,
    /// `unblock`: the blocked destinations, heard or not.
    Denied,
}

impl DestinationFilter {
    /// Whether a knock-cache row can pass `keep`; when none can, the cache is not read.
    fn reads_knocks(self) -> bool {
        !matches!(self, Self::Heard | Self::TrustedAndHeard)
    }

    /// Whether a row may offer an identity label as its value; the `--peer` verbs read
    /// one as the identity, not the destination the row stands for.
    fn offers_identity_labels(self) -> bool {
        !matches!(self, Self::DestinationRecord)
    }

    fn keep(self, candidate: &DestinationCandidate) -> bool {
        let heard = candidate.source == DestinationSource::Peer;
        let heard_or_knocked = candidate.source != DestinationSource::Record;
        let blocked = candidate.verdict.rule == Rule::DestinationDenied
            || candidate.standing == IdentityStanding::Blocked;
        match self {
            Self::Heard => heard && !blocked,
            Self::HeardOrKnocked => heard_or_knocked,
            Self::TrustedAndHeard => heard && candidate.verdict.decision == Decision::Allow,
            Self::Trustable => {
                heard_or_knocked
                    && candidate.provable
                    && candidate.standing != IdentityStanding::Blocked
            }
            Self::Blockable => heard_or_knocked && !blocked,
            // The trust word follows the heard holder's verdict, so a record whose
            // destination the peer table now holds under another key reads `untrusted`
            // while still being offered. The exclusion reads the record's identity, the
            // one `untrust` resolves first, so it refuses exactly what is left out.
            Self::TrustedRecord => {
                candidate.trusted_record
                    && candidate.record_standing.unwrap_or(candidate.standing)
                        != IdentityStanding::Trusted {
                            all_destinations: true,
                        }
            }
            Self::DestinationRecord => candidate.trusted_record,
            Self::Denied => candidate.verdict.rule == Rule::DestinationDenied,
        }
    }
}

/// `{user} / {session} . {dest8} . {trust} . heard {age}`, a knocker's row ending
/// ` . {intro}`; a record no cache has heard from reads `heard never`. A row without a
/// name falls back to the short hash of its identity, else of its destination. A row with
/// a name to type offers that name as its value.
fn destination_row(candidate: &DestinationCandidate) -> (String, Option<String>) {
    let who = candidate.name.clone().unwrap_or_else(|| {
        let hash = if candidate.identity.is_empty() {
            &candidate.destination
        } else {
            &candidate.identity
        };
        short(hash).to_string()
    });
    let heard = match &candidate.heard {
        Some(age) => format!("heard {age}"),
        None => "heard never".to_string(),
    };
    let mut description = format!(
        "{who} . {} . {} . {heard}",
        short(&candidate.destination),
        trust_label(candidate.verdict, candidate.standing)
    );
    if let Some(extra) = &candidate.extra {
        description.push_str(" . ");
        description.push_str(extra);
    }
    let value = match &candidate.typed {
        Some(TypedName::Session(name) | TypedName::Label(name)) => name.clone(),
        None => candidate.destination.clone(),
    };
    (value, Some(description))
}

/// The name a row for `destination`, heard under `identity`, offers in place of its hash:
/// your session running there when the row is under that session's identity, else the
/// session's own name; a user's name is never offered for one of their sessions. A name is
/// offered only when it is one word that displays as spelled, is not itself a whole hash
/// (which the verbs would take as given), is not a reserved word or flag the verbs would
/// read as such (`clear`, anything starting `--`), and every name spelled the same stands
/// for this destination, which is when the verbs resolve it here. Without
/// `identity_labels` no name a user's name shares is offered: the `--peer` verbs read a
/// user's name as the user, wider than the session row it was picked from.
fn typed_name(
    names: &[AddressName],
    destination: &str,
    identity: &str,
    identity_labels: bool,
) -> Option<TypedName> {
    let resolves_here = |name: &str| {
        let spelled = name.to_lowercase();
        !name.contains(char::is_whitespace)
            && spelled != "clear"
            && !name.starts_with("--")
            && display_text(name, DISPLAY_NAME_MAX_CHARS).as_deref() == Some(name)
            && canonical_hash(name).is_none()
            && names
                .iter()
                .filter(|other| other.name.to_lowercase() == spelled)
                .all(|other| {
                    other.target.destination() == Some(destination)
                        && (identity_labels || !matches!(other.target, NameTarget::User { .. }))
                })
    };
    let session = names.iter().find(|name| {
        matches!(
            &name.target,
            NameTarget::Session { destination: at, identity: own }
                if at == destination && same_hash(own, identity)
        ) && resolves_here(&name.name)
    });
    match session {
        Some(session) => Some(TypedName::Session(session.name.clone())),
        None => peer_session_name(names, destination)
            .filter(|label| resolves_here(&label.name))
            .map(|label| TypedName::Label(label.name.clone())),
    }
}

/// The destination `token` stands for in the completions that follow it, read the way
/// the verbs read it: a whole hash as given, else the one destination every name spelled
/// `token` (case aside) stands for, else the token as typed.
fn typed_destination(names: &[AddressName], token: &str) -> String {
    if let Some(hash) = canonical_hash(token) {
        return hash;
    }
    let spelled = token.to_lowercase();
    let mut destinations = names
        .iter()
        .filter(|name| name.name.to_lowercase() == spelled)
        .map(|name| name.target.destination());
    match destinations.next() {
        Some(Some(first)) if destinations.all(|other| other == Some(first)) => first.to_string(),
        _ => token.to_string(),
    }
}

enum Sighting<'a> {
    Peer(&'a PeerRecord),
    Knock(KnockRecord),
    Record(&'a TrustRecord),
}

impl Sighting<'_> {
    fn destination(&self) -> &str {
        match self {
            Self::Peer(peer) => &peer.destination_hash,
            Self::Knock(knock) => &knock.destination_hash,
            Self::Record(record) => &record.hash,
        }
    }

    fn identity(&self) -> &str {
        match self {
            Self::Peer(peer) => &peer.identity_hash,
            Self::Knock(knock) => &knock.identity_hash,
            Self::Record(record) => record.identity.as_deref().unwrap_or_default(),
        }
    }

    /// The identity that names the row: a peer row's only when its destination
    /// re-derives from it, a record's bound one (bound when it was trusted), and none for
    /// a knock, so no row borrows the name of a user it only claims to be.
    fn proven_identity(&self) -> Option<&str> {
        match self {
            Self::Peer(peer) => row_derives(peer).then_some(peer.identity_hash.as_str()),
            Self::Knock(_) => None,
            Self::Record(record) => record.identity.as_deref(),
        }
        .filter(|identity| !identity.is_empty())
    }

    fn provable(&self) -> bool {
        match self {
            Self::Peer(peer) => !peer.name_hash.is_empty(),
            Self::Knock(knock) => !knock.name_hash.is_empty(),
            Self::Record(_) => false,
        }
    }

    fn candidate(
        self,
        record: Option<&TrustRecord>,
        verdict: Verdict,
        standing: IdentityStanding,
        record_standing: Option<IdentityStanding>,
        now: SystemTime,
    ) -> DestinationCandidate {
        let cut =
            |text: Option<&str>| text.and_then(|text| display_text(text, DISPLAY_NAME_MAX_CHARS));
        let label = cut(record.and_then(|record| record.label.as_deref()));
        let provable = self.provable();
        let (source, name, heard, extra) = match &self {
            Self::Peer(peer) => (
                DestinationSource::Peer,
                label.or_else(|| cut(peer.display_name.as_deref())),
                Some(age_text(now, peer.last_seen)),
                None,
            ),
            Self::Knock(knock) => (
                DestinationSource::Knock,
                label.or_else(|| cut(knock.display_name.as_deref())),
                Some(
                    knock
                        .received_at
                        .time()
                        .map(|then| age_text(now, then))
                        .unwrap_or_else(|| "unknown".to_string()),
                ),
                cut(knock.intro.as_deref()),
            ),
            Self::Record(_) => (DestinationSource::Record, label, None, None),
        };
        DestinationCandidate {
            source,
            destination: self.destination().to_string(),
            identity: self.identity().to_string(),
            name,
            heard,
            extra,
            provable,
            trusted_record: record.is_some_and(|record| !record.denied),
            verdict,
            standing,
            record_standing,
            typed: None,
        }
    }
}

/// Every destination the caches know, one row each: the peer table newest first, then
/// the knock cache newest first with one row per destination (its newest knock), then
/// the destination records nothing above covers, in the list's order; that order holds
/// within each group of `DestinationCandidate::group`, the groups in turn. A destination's
/// first sighting is the one shown and the one judged, which is the sighting `trust`
/// resolves it from. The trust list is read twice, once for the records and once for
/// every verdict at a go, the record's own identity judged in the same batch where the
/// sighting is held under another key; the knock cache only when the filter can keep a
/// knocker; nothing here reaches the network.
fn collect_destination_rows(
    runtime: &MeshRuntime,
    now: SystemTime,
    filter: DestinationFilter,
) -> Vec<(String, Option<String>)> {
    let trust = runtime.trust();
    let records: Vec<TrustRecord> = trust
        .records()
        .into_iter()
        .filter(|record| record.tier == Tier::Destination)
        .collect();
    let by_hash: HashMap<&str, &TrustRecord> = records
        .iter()
        .map(|record| (record.hash.as_str(), record))
        .collect();
    let peers = heard_peers(runtime);
    let knocks = if filter.reads_knocks() {
        cached_knocks(runtime, now)
    } else {
        Vec::new()
    };
    let mut seen: HashSet<String> = HashSet::new();
    let sightings: Vec<Sighting<'_>> = peers
        .iter()
        .map(Sighting::Peer)
        .chain(knocks.into_iter().map(Sighting::Knock))
        .chain(records.iter().map(Sighting::Record))
        .filter(|sighting| seen.insert(sighting.destination().to_string()))
        .collect();
    // A record held under another key than the sighting shown gets a second pair, its
    // own identity against the destination, appended after the sightings' pairs.
    let sighted: Vec<(Option<&TrustRecord>, Option<&str>)> = sightings
        .iter()
        .map(|sighting| {
            let record = by_hash.get(sighting.destination()).copied();
            let rekeyed = record
                .and_then(|record| record.identity.as_deref())
                .filter(|identity| *identity != sighting.identity());
            (record, rekeyed)
        })
        .collect();
    let verdicts = trust.verdicts(
        sightings
            .iter()
            .map(|sighting| (sighting.identity(), sighting.destination()))
            .chain(
                sightings
                    .iter()
                    .zip(&sighted)
                    .filter_map(|(sighting, (_, rekeyed))| {
                        rekeyed.map(|identity| (identity, sighting.destination()))
                    }),
            ),
    );
    let (judged, rekeyed_verdicts) = verdicts.split_at(sightings.len());
    let mut rekeyed_verdicts = rekeyed_verdicts.iter();
    let names = runtime.address_names();
    let namer = runtime.namer();
    let candidates: Vec<DestinationCandidate> = sightings
        .into_iter()
        .zip(sighted)
        .zip(judged)
        .map(|((sighting, (record, rekeyed)), (verdict, standing))| {
            let record_standing = rekeyed.map(|_| {
                rekeyed_verdicts
                    .next()
                    .expect("one extra verdict per record held under another key")
                    .1
            });
            let proven = sighting.proven_identity().is_some();
            let mut candidate =
                sighting.candidate(record, *verdict, *standing, record_standing, now);
            candidate.typed = typed_name(
                &names,
                &candidate.destination,
                &candidate.identity,
                filter.offers_identity_labels(),
            );
            let claimed = (!candidate.identity.is_empty()).then_some(candidate.identity.as_str());
            let who = if proven {
                namer.who(claimed, &candidate.destination)
            } else {
                namer.who_claimed(claimed, &candidate.destination)
            };
            candidate.name = Some(who.to_string());
            candidate
        })
        .filter(|candidate| filter.keep(candidate))
        .collect();
    ordered_rows(candidates)
}

/// The completion rows for `candidates`, grouped by `DestinationCandidate::group` and
/// in the given order within a group.
fn ordered_rows(mut candidates: Vec<DestinationCandidate>) -> Vec<(String, Option<String>)> {
    candidates.sort_by_key(DestinationCandidate::group);
    candidates.iter().map(destination_row).collect()
}

fn trust_record_label(record: &TrustRecord) -> String {
    record
        .label
        .as_deref()
        .and_then(|label| display_text(label, DISPLAY_NAME_MAX_CHARS))
        .or_else(|| record.identity.as_deref().map(|id| short(id).to_string()))
        .unwrap_or_else(|| short(&record.hash).to_string())
}

/// The completion rows for the trust records `keep` selects, denied ones left out, each
/// shown as `{label} . {short hash} . trusted {since}`.
fn trusted_rows(
    records: Vec<TrustRecord>,
    now: SystemTime,
    keep: impl Fn(&TrustRecord) -> bool,
) -> Vec<(String, Option<String>)> {
    records
        .into_iter()
        .filter(|record| !record.denied && keep(record))
        .map(|record| {
            let description = format!(
                "{} . {} . trusted {}",
                trust_record_label(&record),
                short(&record.hash),
                age_text(now, record.added_at)
            );
            (record.hash, Some(description))
        })
        .collect()
}

/// Where a `.mesh envoy answer <TAB>` row cuts the question it describes.
const ANSWER_COMPLETION_QUESTION_CHARS: usize = 60;

impl RequestContext {
    /// Destinations for `.mesh <verb> <TAB>`, every row in the one shape
    /// `collect_destination_rows` renders and `filter` deciding which the verb takes; read
    /// from the peer table, the knock cache and the trust list alone, so nothing here
    /// reaches the network. Empty while the mesh is off.
    fn mesh_completion_destinations(
        &self,
        filter: DestinationFilter,
    ) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        collect_destination_rows(&runtime, SystemTime::now(), filter)
    }

    /// Users for `.mesh access trust user <TAB>` and `.mesh people name <TAB>` (the peer
    /// table alone) and, with `include_knocks`, `.mesh access block user <TAB>` (those
    /// asking to be trusted first, then peers):
    /// each distinct identity described as its user reads in the people view, less the identities
    /// already blocked, which `trust` refuses and `block` has nothing left to do for. Empty
    /// while the mesh is off.
    fn mesh_completion_identities(&self, include_knocks: bool) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        let blocked = blocked_identities(&runtime);
        let namer = runtime.namer();
        let mut values: Vec<(String, Option<String>)> = Vec::new();
        let knocks = if include_knocks {
            cached_knocks(&runtime, SystemTime::now())
        } else {
            Vec::new()
        };
        let rows = knocks.into_iter().map(|knock| knock.identity_hash).chain(
            heard_peers(&runtime)
                .into_iter()
                .map(|peer| peer.identity_hash),
        );
        for identity in rows {
            if blocked.contains(&identity) {
                continue;
            }
            let who = namer.user(Some(&identity));
            push_missing(&mut values, vec![(identity, Some(who))]);
        }
        values
    }

    /// Identity-tier records for `.mesh access forget user <TAB>` and the `--peer` of the
    /// share verbs, each shown as `{label} . {short hash} . trusted {since}`. Empty while
    /// the mesh is off.
    fn mesh_completion_trusted_identities(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        trusted_rows(runtime.trust().records(), SystemTime::now(), |record| {
            record.tier == Tier::Identity
        })
    }

    /// Sessions for `.mesh session name <TAB>`: your sessions running here that no peer
    /// row lists, this one included, by session name and described as `you / <session> .
    /// <dest8>`, then every heard session `.mesh access ask` offers, yours heard over the
    /// mesh among them. Never a user. Empty while the mesh is off.
    fn mesh_completion_sessions(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        let namer = runtime.namer();
        let mut own: Vec<(String, String)> = runtime
            .own_sessions()
            .into_iter()
            .filter(|(destination, session)| {
                runtime.peer_row(destination).is_none() && !session.trim().is_empty()
            })
            .collect();
        own.sort_unstable();
        let mut values: Vec<(String, Option<String>)> = own
            .into_iter()
            .map(|(destination, session)| {
                let who = namer.who(None, &destination);
                (session, Some(format!("{who} . {}", short(&destination))))
            })
            .collect();
        values.extend(collect_destination_rows(
            &runtime,
            SystemTime::now(),
            DestinationFilter::Heard,
        ));
        values
    }

    /// Identity records for `.mesh access revoke user <TAB>`: those the verb takes, which is
    /// a record granting every session, or one with a session of theirs trusted. A record
    /// that grants nothing and has no trusted session is a user known but not trusted
    /// already, which `revoke` refuses. Empty while the mesh is off.
    fn mesh_completion_untrustable_identities(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        let records = runtime.trust().records();
        let bound: HashSet<String> = records
            .iter()
            .filter(|record| record.tier == Tier::Destination && !record.denied)
            .filter_map(|record| record.identity.clone())
            .collect();
        trusted_rows(records, SystemTime::now(), |record| {
            record.tier == Tier::Identity
                && (record.all_destinations || bound.contains(&record.hash))
        })
    }

    fn mesh_completion_blocked(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        blocked_rows(runtime.trust().blocked())
    }

    /// The users `.mesh steering revoke user <TAB>` can take a grant back from, each
    /// described by name. Empty while the mesh is off.
    fn mesh_completion_steering_grantees(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        let namer = runtime.namer();
        runtime
            .trust()
            .steering_records()
            .grants
            .into_keys()
            .map(|identity| {
                let who = namer.user(Some(&identity));
                (identity, Some(who))
            })
            .collect()
    }

    /// The session addresses `.mesh steering include session <TAB>` can lift: those kept
    /// out in every session of yours, then those kept out in this one only. Empty while
    /// the mesh is off.
    fn mesh_completion_exclusions(&self) -> Vec<(String, Option<String>)> {
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        let namer = runtime.namer();
        let store = runtime.trust();
        let mut values: Vec<(String, Option<String>)> = store
            .steering_records()
            .exclusions
            .into_iter()
            .flat_map(|(identity, excluded)| {
                let namer = &namer;
                excluded.into_iter().map(move |destination| {
                    let who = namer.who(Some(&identity), &destination).to_string();
                    (destination, Some(format!("{who} . every session of yours")))
                })
            })
            .collect();
        let here = self
            .session_exclusions()
            .into_iter()
            .map(|destination| {
                let who = super::access::session_who(&self.app, &store, &destination).to_string();
                (destination, Some(format!("{who} . this session")))
            })
            .collect();
        push_missing(&mut values, here);
        values
    }

    /// What the envoy remembers, every instance's store merged, under the running node's
    /// cache directory or, with the mesh off, the configured one: the records outlive
    /// the node and `mesh.envoy_memory.enabled` alike. An unreadable store completes to
    /// nothing rather than failing the key press.
    fn remembered_everywhere(&self) -> BTreeMap<String, Vec<String>> {
        let cache_dir = self
            .app
            .mesh
            .get()
            .map(|runtime| runtime.cache_dir().to_path_buf())
            .unwrap_or_else(|| MeshPaths::from_env().cache_dir);
        EnvoySessions::remembered_everywhere(&cache_dir, &self.app.config.mesh.envoy_memory)
            .map(|remembered| remembered.by_identity)
            .unwrap_or_else(|err| {
                debug!(
                    "envoy memory unreadable while completing `.mesh envoy memory`: {}",
                    redact_hashes(&err.to_string())
                );
                BTreeMap::new()
            })
    }

    /// `.mesh envoy memory forget <TAB>` and what follows, `rest` being everything after
    /// `forget`. The first position is every identity the envoy remembers, each as
    /// `{peer name or short hash} . {n} conversations`, then with the mesh on the trust
    /// list's identities it remembers nothing of, less the blocked, and `all` last. The
    /// second position, for an identity, is its remembered threads. `--yes` and
    /// `--dry-run` go anywhere, each dropping once its partner is present, and do not
    /// take up a position. Unlike the other `.mesh` completions this one is not empty
    /// while the mesh is off: the verb works off, on what is on disk.
    fn mesh_completion_memory_forget(&self, rest: &[&str]) -> Vec<(String, Option<String>)> {
        let Some((_, prior)) = rest.split_last() else {
            return Vec::new();
        };
        let positional: Vec<&str> = prior
            .iter()
            .copied()
            .filter(|token| !matches!(*token, "--yes" | "--dry-run"))
            .collect();
        let Some(target) = positional.first() else {
            return self.mesh_completion_remembered_identities();
        };
        let mut values = Vec::new();
        if positional.len() == 1 && *target != "all" {
            let threads = self
                .remembered_everywhere()
                .remove(&target.to_ascii_lowercase())
                .unwrap_or_default();
            values.extend(threads.into_iter().map(|thread| (thread, None)));
        }
        for (flag, partner) in [("--yes", "--dry-run"), ("--dry-run", "--yes")] {
            if prior.contains(&flag) || prior.contains(&partner) {
                continue;
            }
            values.push((flag.to_string(), None));
        }
        values
    }

    fn mesh_completion_remembered_identities(&self) -> Vec<(String, Option<String>)> {
        // Each user reads as the people view names them, never by the name a session
        // announces; with the mesh off, by the short hash.
        let runtime = self.app.mesh.get();
        let namer = runtime.as_ref().map(|runtime| runtime.namer());
        let mut values: Vec<(String, Option<String>)> = self
            .remembered_everywhere()
            .into_iter()
            .map(|(identity, threads)| {
                let who = namer
                    .as_ref()
                    .map(|namer| namer.user(Some(&identity)))
                    .unwrap_or_else(|| short(&identity).to_string());
                let description = format!(
                    "{who} . {}",
                    plural(threads.len(), "conversation", "conversations")
                );
                (identity, Some(description))
            })
            .collect();
        if let Some(runtime) = &runtime {
            let blocked = blocked_identities(runtime);
            let known = runtime
                .trust()
                .records()
                .into_iter()
                .filter_map(|record| {
                    let identity = match record.tier {
                        Tier::Identity => record.hash.clone(),
                        Tier::Destination => record.identity.clone()?,
                    };
                    (!blocked.contains(&identity)).then(|| {
                        let label = trust_record_label(&record);
                        (identity, Some(format!("{label} . nothing remembered")))
                    })
                })
                .collect();
            push_missing(&mut values, known);
        }
        values.push((
            "all".to_string(),
            Some("every remembered conversation".to_string()),
        ));
        values
    }

    /// Completions after `.mesh`, `args` ending with the token being typed: a group's
    /// verbs right after the group, with its default command's flags when it has one, then
    /// the arguments of the command its path names. A flag right after such a group is
    /// read as the default command's.
    pub(crate) fn mesh_completion(&self, args: &[&str]) -> Vec<(String, Option<String>)> {
        let ((group, verb), rest) = match args {
            [group, _] if crate::repl::mesh::is_group(group) => {
                let mut values: Vec<(String, Option<String>)> = crate::repl::mesh::COMMANDS
                    .iter()
                    .filter(|spec| spec.group == *group)
                    .map(|spec| (format!("{} ", spec.verb), Some(spec.summary.to_string())))
                    .collect();
                if let Some(default) = crate::repl::mesh::group_default(group) {
                    values.extend(self.mesh_completion(&[*group, default, ""]));
                }
                return values;
            }
            [group, verb, rest @ ..] if crate::repl::mesh::is_group(group) => {
                match crate::repl::mesh::group_default(group) {
                    Some(default) if verb.starts_with("--") => ((*group, default), &args[1..]),
                    _ => ((*group, *verb), rest),
                }
            }
            [verb, rest @ ..] => (("", *verb), rest),
            [] => return Vec::new(),
        };
        match ((group, verb), rest) {
            (
                mesh_path::FILES_ALLOW
                | mesh_path::FILES_DENY
                | mesh_path::FILES_UNSHARE
                | mesh_path::FILES_LIST,
                [_, ..],
            ) => self.mesh_completion_share_verb(verb, rest),
            (mesh_path::PEOPLE_INFO | mesh_path::DOCTOR, [_]) => {
                self.mesh_completion_destinations(DestinationFilter::HeardOrKnocked)
            }
            (mesh_path::PEOPLE_NAME, [_]) => {
                let mut values = self.mesh_completion_identities(false);
                push_missing(&mut values, self.mesh_completion_trusted_identities());
                values
            }
            (mesh_path::PEOPLE_NAME, [_, _]) => map_completion_values(vec!["--clear"]),
            (mesh_path::SESSION, [_]) => map_completion_values(vec!["name "]),
            (mesh_path::SESSION, ["name", _]) => self.mesh_completion_sessions(),
            (mesh_path::SESSION, ["name", _, _]) => map_completion_values(vec!["--clear"]),
            (mesh_path::PEOPLE_STATUS | mesh_path::TASK_SEND, [_])
            | (mesh_path::MESSAGING_SEND, ["--yes", _]) => {
                self.mesh_completion_destinations(DestinationFilter::TrustedAndHeard)
            }
            (mesh_path::TASK_CANCEL, [_]) => self.mesh_completion_open_tasks(),
            (mesh_path::MESSAGING_SEND, [_]) => {
                let mut values =
                    self.mesh_completion_destinations(DestinationFilter::TrustedAndHeard);
                values.push(("--yes".to_string(), None));
                values
            }
            (mesh_path::ACCESS_ASK, [_]) => {
                let mut values = self.mesh_completion_destinations(DestinationFilter::Heard);
                values.push(("--yes".to_string(), None));
                values.push(("--intro ".to_string(), None));
                values
            }
            (
                mesh_path::ENVOY_ANSWER
                | mesh_path::MESSAGING_FOLLOW_UP
                | mesh_path::MESSAGING_SEND,
                [_, _, ..],
            ) => self.mesh_completion_message_verb(verb, rest),
            (mesh_path::FILES_GRANT | mesh_path::FILES_REFUSE, [_, ..]) => {
                self.mesh_completion_decision_verb(verb, rest)
            }
            (mesh_path::FILES_FETCH, [_, ..]) => self.mesh_completion_fetch(rest),
            (mesh_path::FILES_REQUEST, [_, ..]) => self.mesh_completion_request(rest),
            (
                mesh_path::WORK_GRANT
                | mesh_path::WORK_REVOKE
                | mesh_path::WORK_GRANTS
                | mesh_path::WORK_QUEUE,
                [_],
            ) => self.mesh_completion_trusted_identities(),
            (mesh_path::WORK_GRANT, [_, _, ..]) => mesh_completion_work_grant(rest),
            (mesh_path::TASK_SEND, [_, _, ..]) => mesh_completion_task_send(rest),
            (mesh_path::WORK_REVOKE | mesh_path::WORK_CANCEL | mesh_path::TASK_CANCEL, [_, _]) => {
                map_completion_values(vec!["--yes"])
            }
            (mesh_path::MESSAGING_INBOX, [_, ..]) => mesh_completion_inbox(rest),
            (mesh_path::INVITE_CREATE, [_, ..]) => mesh_completion_invite_create(rest),
            (mesh_path::NETWORK_FIND, [_, ..]) => mesh_completion_network_find(rest),
            (mesh_path::NETWORK_REMOVE, [_]) => network_remove_values(
                rns_block::locate(&RnsdLocator::default(), &self.app.config.mesh.rnsd)
                    .ok()
                    .as_ref(),
            ),
            (mesh_path::ENVOY_MEMORY, [_]) => map_completion_values(vec!["forget "]),
            (mesh_path::ENVOY_MEMORY, ["forget", forget @ ..]) if !forget.is_empty() => {
                self.mesh_completion_memory_forget(forget)
            }
            (
                mesh_path::ACCESS_TRUST
                | mesh_path::ACCESS_REVOKE
                | mesh_path::ACCESS_BLOCK
                | mesh_path::ACCESS_UNBLOCK
                | mesh_path::ACCESS_FORGET,
                [_],
            ) => access_reach_values(verb),
            (mesh_path::ACCESS_TRUST, ["user", _]) => self.mesh_completion_identities(false),
            (mesh_path::ACCESS_TRUST, ["session", _]) => {
                self.mesh_completion_destinations(DestinationFilter::Trustable)
            }
            (mesh_path::ACCESS_REVOKE, ["--stale", _]) => {
                map_completion_values(vec!["--older-than ", "--dry-run", "--confirm "])
            }
            (mesh_path::CONFIG_ROTATE_IDENTITY, [_]) => {
                map_completion_values(vec!["--dry-run", "--confirm "])
            }
            (mesh_path::ACCESS_REVOKE, ["user", _]) => {
                self.mesh_completion_untrustable_identities()
            }
            (mesh_path::ACCESS_REVOKE, ["session", _]) => {
                self.mesh_completion_destinations(DestinationFilter::TrustedRecord)
            }
            (mesh_path::ACCESS_FORGET, ["user", _]) => {
                let mut values = self.mesh_completion_trusted_identities();
                push_missing(&mut values, self.mesh_completion_blocked());
                values
            }
            (mesh_path::ACCESS_BLOCK, ["session", _]) => {
                self.mesh_completion_destinations(DestinationFilter::Blockable)
            }
            (mesh_path::ACCESS_BLOCK, ["user", _]) => self.mesh_completion_identities(true),
            (mesh_path::ACCESS_UNBLOCK, ["session", _]) => {
                self.mesh_completion_destinations(DestinationFilter::Denied)
            }
            (mesh_path::ACCESS_UNBLOCK, ["user", _]) => self.mesh_completion_blocked(),
            (
                mesh_path::ACCESS_TRUST
                | mesh_path::ACCESS_REVOKE
                | mesh_path::ACCESS_BLOCK
                | mesh_path::ACCESS_UNBLOCK
                | mesh_path::ACCESS_FORGET,
                [reach @ ("user" | "session"), _, after @ ..],
            ) => access_flag_values(verb, reach, after),
            (mesh_path::CONNECT, [_, ..]) => mesh_completion_connect(rest),
            (mesh_path::STEERING_GRANT | mesh_path::STEERING_REVOKE, [_]) => {
                map_completion_values(vec!["user "])
            }
            (mesh_path::STEERING_EXCLUDE | mesh_path::STEERING_INCLUDE, [_]) => {
                map_completion_values(vec!["session "])
            }
            (mesh_path::STEERING_GRANT, ["user", _]) => self.mesh_completion_trusted_identities(),
            (mesh_path::STEERING_GRANT, ["user", _, _]) => {
                map_completion_values(vec!["--max-per-hour "])
            }
            (mesh_path::STEERING_REVOKE, ["user", _]) => self.mesh_completion_steering_grantees(),
            (mesh_path::STEERING_EXCLUDE, ["session", _]) => {
                self.mesh_completion_destinations(DestinationFilter::HeardOrKnocked)
            }
            (mesh_path::STEERING_EXCLUDE, ["session", _, _]) => {
                map_completion_values(vec!["--this-session"])
            }
            (mesh_path::STEERING_INCLUDE, ["session", _]) => self.mesh_completion_exclusions(),
            (mesh_path::STEERING_AUTONOMOUS, [_]) => map_completion_values(vec!["on", "off"]),
            (mesh_path::ENVOY_ANSWER, [_]) => {
                self.mesh_completion_escalated_questions("envoy answer", SystemTime::now())
            }
            (mesh_path::MESSAGING_FOLLOW_UP, [_]) => self.mesh_completion_asked_questions(),
            (mesh_path::ENVOY_DISMISS, [_, ..]) => self.mesh_completion_dismiss(rest),
            (mesh_path::ENVOY_BRIEF, [_]) => {
                map_completion_values(vec!["note ", "auto", "manual", "off"])
            }
            (mesh_path::ENVOY_BRIEF, ["note", _]) => map_completion_values(vec!["clear"]),
            (mesh_path::ON, [_]) => map_completion_values(vec!["--yes", "--fresh"]),
            (mesh_path::OFF | mesh_path::MESSAGING_BROADCAST, [_]) => {
                map_completion_values(vec!["--yes"])
            }
            (mesh_path::STATUS, [_]) => map_completion_values(vec!["clear"]),
            _ => Vec::new(),
        }
    }

    /// The `.mesh` completion lists a line reaches by whole words, keyed by the arguments
    /// before the token being typed: each group's verbs, each command's first argument, and
    /// the argument after a first-position row that takes one (`session name `, `access
    /// revoke --stale `). Each list is what `mesh_completion` gives for an empty token; the
    /// empty ones are left out.
    pub(crate) fn mesh_completion_table(
        &self,
    ) -> HashMap<Vec<String>, Vec<(String, Option<String>)>> {
        let after = |words: &[String]| {
            let mut args: Vec<&str> = words.iter().map(String::as_str).collect();
            args.push("");
            self.mesh_completion(&args)
        };
        let mut table = HashMap::new();
        let mut keep = |words: Vec<String>, rows: Vec<(String, Option<String>)>| {
            if !rows.is_empty() {
                table.insert(words, rows);
            }
        };
        for group in crate::repl::mesh::GROUPS {
            let words = vec![group.name.to_string()];
            keep(words.clone(), after(&words));
        }
        for spec in crate::repl::mesh::COMMANDS {
            let path: Vec<String> = [spec.group, spec.verb]
                .into_iter()
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect();
            let first = after(&path);
            for (value, _) in &first {
                if value.ends_with(' ') || value.starts_with("--") {
                    let mut words = path.clone();
                    words.push(value.trim_end().to_string());
                    keep(words.clone(), after(&words));
                }
            }
            keep(path, first);
        }
        table
    }

    /// What peers escalated and this node has not yet decided; empty, with a debug line,
    /// naming the `path` being completed, when the store cannot be read, since completion
    /// never fails the prompt.
    fn mesh_completion_inbound(&self, path: &str, now: SystemTime) -> Vec<InboundRecord> {
        match self.app.mesh.inbound_store() {
            Some(store) => match store.list(now) {
                Ok(records) => records,
                Err(err) => {
                    debug!(
                        "inbound store unreadable while completing `.mesh {path}`: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    Vec::new()
                }
            },
            None => Vec::new(),
        }
    }

    /// One question's completion row: `{short id} . {name} ({short peer}) . {age} .
    /// "{question}"`, the peer named as `.mesh envoy questions` names it, the question cut
    /// on a word past `ANSWER_COMPLETION_QUESTION_CHARS`.
    fn describe_question(
        &self,
        now: SystemTime,
        id: &str,
        destination: &str,
        identity: &str,
        stamp: &Rfc3339,
        question: &str,
    ) -> String {
        let name = self.app.mesh.who(identity, destination);
        let age = stamp
            .time()
            .map(|then| age_text(now, then))
            .unwrap_or_default();
        let question = capped_peer_text(question, ANSWER_COMPLETION_QUESTION_CHARS)
            .map(|capped| capped.text)
            .unwrap_or_default();
        format!(
            "{} . {name} ({}) . {age} . \"{question}\"",
            short(id),
            short(destination)
        )
    }

    /// Ids for `.mesh envoy dismiss <TAB>`, and the first half of `.mesh envoy answer`'s:
    /// the questions peers escalated, never their access requests, each a
    /// `describe_question` row. `path` names the completed command in the
    /// unreadable-store debug line.
    fn mesh_completion_escalated_questions(
        &self,
        path: &str,
        now: SystemTime,
    ) -> Vec<(String, Option<String>)> {
        self.mesh_completion_inbound(path, now)
            .into_iter()
            .filter(|record| record.kind != InboundKind::Access)
            .map(|record| {
                let description = self.describe_question(
                    now,
                    &record.id,
                    &record.peer_destination,
                    &record.peer_identity,
                    &record.received_at,
                    &record.question,
                );
                (record.id, Some(description))
            })
            .collect()
    }

    /// Words for `.mesh envoy dismiss`, `rest` being everything after the verb: the
    /// escalated questions and `--all` until one is given; after an id, `--silent`; after
    /// `--all`, `--silent`, `--yes` and `--dry-run`, the last two dropping once either is
    /// present.
    fn mesh_completion_dismiss(&self, rest: &[&str]) -> Vec<(String, Option<String>)> {
        let Some((_, prior)) = rest.split_last() else {
            return Vec::new();
        };
        let all = prior.contains(&"--all");
        let has_id = prior.iter().any(|word| !word.starts_with("--"));
        let (mut values, flags): (_, &[&str]) = if all {
            (Vec::new(), &["--silent", "--yes", "--dry-run"])
        } else if has_id {
            (Vec::new(), &["--silent"])
        } else {
            let mut ids =
                self.mesh_completion_escalated_questions("envoy dismiss", SystemTime::now());
            ids.push(("--all".to_string(), None));
            (ids, &[])
        };
        let decided = prior.contains(&"--yes") || prior.contains(&"--dry-run");
        for flag in flags {
            if prior.contains(flag) || (decided && matches!(*flag, "--yes" | "--dry-run")) {
                continue;
            }
            values.push(((*flag).to_string(), None));
        }
        values
    }

    /// Ids for `.mesh messaging follow-up <TAB>`: the questions this node asked, each a
    /// `describe_question` row.
    fn mesh_completion_asked_questions(&self) -> Vec<(String, Option<String>)> {
        let now = SystemTime::now();
        self.app
            .mesh
            .correlations()
            .list()
            .into_iter()
            .map(|correlation| {
                let record = correlation.record;
                let description = self.describe_question(
                    now,
                    &record.id,
                    &record.peer_destination,
                    &record.peer_identity,
                    &record.sent_at,
                    &record.question,
                );
                (record.id, Some(description))
            })
            .collect()
    }

    /// Ids for `.mesh task cancel <TAB>`: the tasks this session sent that are still
    /// sent or accepted, each a `describe_question` row.
    fn mesh_completion_open_tasks(&self) -> Vec<(String, Option<String>)> {
        let now = SystemTime::now();
        self.app
            .mesh
            .correlations()
            .list()
            .into_iter()
            .filter(|correlation| correlation.record.is_open_task())
            .map(|correlation| {
                let record = correlation.record;
                let description = self.describe_question(
                    now,
                    &record.id,
                    &record.peer_destination,
                    &record.peer_identity,
                    &record.sent_at,
                    &record.question,
                );
                (record.id, Some(description))
            })
            .collect()
    }

    /// Ids for `.mesh files grant <TAB>` and `.mesh files refuse <TAB>`: the access
    /// requests peers escalated, each described as `{short peer} . {n paths} . {age}`.
    /// Never the paths or the reason, which a completion popup would show to whoever is
    /// at the screen. `verb` names the completed `files` verb in the unreadable-store
    /// debug line.
    fn mesh_completion_access_requests(&self, verb: &str) -> Vec<(String, Option<String>)> {
        let now = SystemTime::now();
        self.mesh_completion_inbound(&format!("files {verb}"), now)
            .into_iter()
            .filter(|record| record.kind == InboundKind::Access)
            .map(|record| {
                let age = record
                    .received_at
                    .time()
                    .map(|then| age_text(now, then))
                    .unwrap_or_default();
                let description = format!(
                    "{} . {} . {}",
                    short(&record.peer_destination),
                    plural(record.paths.len(), "path", "paths"),
                    age
                );
                (record.id, Some(description))
            })
            .collect()
    }

    /// Completions for `.mesh files grant` and `.mesh files refuse`, `rest` being everything
    /// after the verb: the pending access requests until the id is given, since the first
    /// word is read as the id, then for `grant` the flags not yet used, `--standing` and
    /// `--for` each dropping once the other is present, and `--global`/`--workspace`,
    /// which name the share file a standing grant writes to, offered only after
    /// `--standing` and each dropping once its partner is present. `refuse` takes no
    /// flags.
    fn mesh_completion_decision_verb(
        &self,
        verb: &str,
        rest: &[&str],
    ) -> Vec<(String, Option<String>)> {
        let Some((_, prior)) = rest.split_last() else {
            return Vec::new();
        };
        if prior.is_empty() {
            return self.mesh_completion_access_requests(verb);
        }
        if verb != "grant" {
            return Vec::new();
        }
        let mut values = Vec::new();
        let standing = prior.contains(&"--standing");
        let excluded = |flag: &str| match flag {
            "--standing" => prior.contains(&"--for"),
            "--for " => standing,
            "--global" => !standing || prior.contains(&"--workspace"),
            "--workspace" => !standing || prior.contains(&"--global"),
            _ => false,
        };
        for flag in ["--standing", "--for ", "--global", "--workspace"] {
            if prior.contains(&flag.trim_end()) || excluded(flag) {
                continue;
            }
            values.push((flag.to_string(), None));
        }
        values
    }

    /// Completions for `.mesh files fetch`, `rest` being everything after the verb, from the
    /// node's caches alone. Until the peer is given, the trusted heard peers, those whose
    /// last card advertises `fetch` tagged `. fetch` and none hidden for a card not heard
    /// yet; after it, the paths that peer has told this node it may read, each once with
    /// the first word on it: reference attachments not yet fetched, then grants not yet
    /// expired, both under the identity the peer table holds for the destination, then
    /// the last listing page; then `--if-sha256 `, offered once. A path that would not
    /// display as the peer spelled it is left out, since no `.mesh files fetch` could type it.
    /// A session name or label typed for the peer reads that destination's caches.
    fn mesh_completion_fetch(&self, rest: &[&str]) -> Vec<(String, Option<String>)> {
        let Some((_, prior)) = rest.split_last() else {
            return Vec::new();
        };
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        if prior.last() == Some(&"--if-sha256") {
            return Vec::new();
        }
        let names = runtime.address_names();
        match prior {
            [] => self
                .mesh_completion_destinations(DestinationFilter::TrustedAndHeard)
                .into_iter()
                .map(|(value, description)| {
                    let fetches = runtime
                        .last_card(&typed_destination(&names, &value))
                        .is_some_and(|card| card.caps.iter().any(|cap| cap == "fetch"));
                    let description = description.map(|description| {
                        if fetches {
                            format!("{description} . fetch")
                        } else {
                            description
                        }
                    });
                    (value, description)
                })
                .collect(),
            [peer] => {
                let now = SystemTime::now();
                let peer = typed_destination(&names, peer);
                let claims = runtime
                    .peer_row(&peer)
                    .and_then(|record| runtime.memory().claims_of(&peer, &record.identity_hash))
                    .unwrap_or_default();
                let listing = runtime.last_listing(&peer);
                let references = claims
                    .references()
                    .filter(|claim| claim.staged.is_none())
                    .map(|claim| {
                        let description =
                            format!("attachment from {}, not fetched", short(&claim.message_id));
                        (claim.path.as_str(), description)
                    });
                let grants = claims
                    .grants()
                    .filter(|claim| !claim.expired_at(now))
                    .map(|claim| {
                        let description = match claim.expires {
                            Some(expires) => format!("granted until {}", rfc3339_utc(expires)),
                            None => "granted, standing".to_string(),
                        };
                        (claim.path.as_str(), description)
                    });
                let listed = listing.iter().flat_map(|listing| {
                    let heard = age_text(now, listing.heard_at);
                    listing.entries.iter().map(move |entry| {
                        let description = format!("{} B . listed {heard}", entry.size);
                        (entry.path.as_str(), description)
                    })
                });
                let mut offered = HashSet::new();
                let mut values: Vec<(String, Option<String>)> = references
                    .chain(grants)
                    .chain(listed)
                    .filter(|(path, _)| {
                        display_text(path, WIRE_PATH_MAX_BYTES).as_deref() == Some(*path)
                    })
                    .filter(|(path, _)| offered.insert(*path))
                    .map(|(path, description)| (path.to_string(), Some(description)))
                    .collect();
                values.push(("--if-sha256 ".to_string(), None));
                values
            }
            _ if prior.contains(&"--if-sha256") => Vec::new(),
            _ => vec![("--if-sha256 ".to_string(), None)],
        }
    }

    /// Completions for `.mesh files request`, `rest` being everything after the verb, from the
    /// node's caches alone. Until the destination is given, the trusted heard peers; after
    /// it, at every position, the paths of that peer's last listing not typed yet, then
    /// `--reason ` and `--yes`, each offered once. Nothing follows `--reason`, whose value
    /// is free text and never counts as the destination or a path. A path that would not
    /// display as the peer spelled it is left out, since no `.mesh files request` could type
    /// it.
    /// A session name or label typed for the destination reads that destination's listing.
    fn mesh_completion_request(&self, rest: &[&str]) -> Vec<(String, Option<String>)> {
        let Some((_, prior)) = rest.split_last() else {
            return Vec::new();
        };
        let Some(runtime) = self.app.mesh.get() else {
            return Vec::new();
        };
        if prior.last() == Some(&"--reason") {
            return Vec::new();
        }
        let mut positionals = Vec::new();
        let mut words = prior.iter();
        while let Some(word) = words.next() {
            match *word {
                "--yes" => {}
                "--reason" => {
                    words.next();
                }
                _ => positionals.push(*word),
            }
        }
        let Some((destination, typed)) = positionals.split_first() else {
            return self.mesh_completion_destinations(DestinationFilter::TrustedAndHeard);
        };
        let now = SystemTime::now();
        let listing =
            runtime.last_listing(&typed_destination(&runtime.address_names(), destination));
        let listed = listing.iter().flat_map(|listing| {
            let heard = age_text(now, listing.heard_at);
            listing.entries.iter().map(move |entry| {
                let description = format!("{} B . listed {heard}", entry.size);
                (entry.path.as_str(), description)
            })
        });
        let mut offered = HashSet::new();
        let mut values: Vec<(String, Option<String>)> = listed
            .filter(|(path, _)| display_text(path, WIRE_PATH_MAX_BYTES).as_deref() == Some(*path))
            .filter(|(path, _)| !typed.contains(path))
            .filter(|(path, _)| offered.insert(*path))
            .map(|(path, description)| (path.to_string(), Some(description)))
            .collect();
        if !prior.contains(&"--reason") {
            values.push(("--reason ".to_string(), None));
        }
        if !prior.contains(&"--yes") {
            values.push(("--yes".to_string(), None));
        }
        values
    }

    /// Completions for `.mesh envoy answer`, `.mesh messaging follow-up` and `.mesh
    /// messaging send` once the id or destination is given, `rest` being everything after
    /// the verb: the share-root paths after `--attach`; otherwise `--attach ` until a file
    /// is attached and `--force` once one is, plus `--yes` for `send`, each offered once.
    /// Empty while the mesh is off.
    fn mesh_completion_message_verb(
        &self,
        verb: &str,
        rest: &[&str],
    ) -> Vec<(String, Option<String>)> {
        let Some((typed, prior)) = rest.split_last() else {
            return Vec::new();
        };
        if self.app.mesh.get().is_none() {
            return Vec::new();
        }
        if prior.last() == Some(&"--attach") {
            return self.mesh_completion_share_paths(typed);
        }
        let mut flags = vec![if prior.contains(&"--attach") {
            "--force"
        } else {
            "--attach "
        }];
        if verb == "send" {
            flags.push("--yes");
        }
        flags
            .into_iter()
            .filter(|flag| !prior.contains(&flag.trim_end()))
            .map(|flag| (flag.to_string(), None))
            .collect()
    }

    /// Completions for the share verbs, `rest` being everything after the verb with the
    /// token being typed last. After `--peer` the destination records and the trusted
    /// identities, which is what the verbs resolve a peer from;
    /// otherwise the data rows the verb takes, once, before its positional is given (for
    /// `list`, the sessions it can ask, until a flag that reads your own rules is typed),
    /// then the flags not yet used, each of `--global`/`--workspace`, `--yes`/`--dry-run` and
    /// `--peer`/`--force` dropping once its partner is present, and `--force` once the
    /// positional is a glob, since an override names one exact file. `list` offers
    /// `--prefix` and `--next` only once its session is given, and nothing while the value
    /// of either is typed.
    fn mesh_completion_share_verb(
        &self,
        verb: &str,
        rest: &[&str],
    ) -> Vec<(String, Option<String>)> {
        let Some((typed, prior)) = rest.split_last() else {
            return Vec::new();
        };
        if prior.last() == Some(&"--peer") {
            let takes_peer = match verb {
                "allow" => !prior.contains(&"--force"),
                "list" => true,
                _ => false,
            };
            if !takes_peer {
                return Vec::new();
            }
            let mut values =
                self.mesh_completion_destinations(DestinationFilter::DestinationRecord);
            push_missing(&mut values, self.mesh_completion_trusted_identities());
            return values;
        }
        if matches!(prior.last(), Some(&("--prefix" | "--next"))) {
            return Vec::new();
        }
        let positional = prior.iter().enumerate().find_map(|(index, token)| {
            let is_flag_value =
                index > 0 && matches!(prior[index - 1], "--peer" | "--prefix" | "--next");
            (!token.starts_with("--") && !is_flag_value).then_some(*token)
        });
        let mut values = match verb {
            "allow" | "deny" if positional.is_none() && self.app.mesh.get().is_some() => {
                self.mesh_completion_share_paths(typed)
            }
            "unshare" if positional.is_none() => self.mesh_completion_share_patterns(),
            "list"
                if positional.is_none()
                    && !["--peer", "--effective", "--all"]
                        .iter()
                        .any(|flag| prior.contains(flag)) =>
            {
                self.mesh_completion_destinations(DestinationFilter::TrustedAndHeard)
            }
            _ => Vec::new(),
        };
        let flags: &[&str] = match verb {
            "allow" => &[
                "--peer ",
                "--force",
                "--global",
                "--workspace",
                "--yes",
                "--dry-run",
            ],
            "deny" | "unshare" => &["--global", "--workspace", "--yes", "--dry-run"],
            _ => &["--peer ", "--effective", "--all", "--prefix ", "--next "],
        };
        let excluded = |flag: &str| match flag {
            "--global" => prior.contains(&"--workspace"),
            "--workspace" => prior.contains(&"--global"),
            "--yes" => prior.contains(&"--dry-run"),
            "--dry-run" => prior.contains(&"--yes"),
            "--peer " => prior.contains(&"--force"),
            "--all" => !prior.contains(&"--effective"),
            "--prefix " | "--next " => positional.is_none(),
            "--force" => {
                prior.contains(&"--peer")
                    || positional.is_some_and(|token| token.contains(GLOB_METACHARACTERS))
            }
            _ => false,
        };
        for flag in flags {
            if prior.contains(&flag.trim_end()) || excluded(flag) {
                continue;
            }
            values.push(((*flag).to_string(), None));
        }
        values
    }

    /// Root-relative paths for `.mesh files allow <TAB>` and `.mesh files deny <TAB>`: the
    /// entries of the share-root directory `typed` names, directories with a trailing `/`, less
    /// `.git`, the workspace config directory, anything the built-in deny names, every
    /// directory the walk skips and every symlink, since the walk judges files by their
    /// real path and a rule naming the link would serve none. Local filesystem and the
    /// published snapshot only; nothing reaches the wire or the trust store, and nothing
    /// is written under the root: case is judged by the node's memoised probe when it
    /// has one, by the read-only hint otherwise, and case-insensitively when neither can
    /// tell, the direction that hides more. Empty for a directory prefix the verbs would
    /// refuse as a pattern or that passes through a symlink, and for a root whose probe
    /// failed, since the node serves nothing from it. The root, the typed directory and
    /// each candidate resolve through the mesh canonicaliser so they and the protected
    /// directories share one spelling past MAX_PATH on Windows; a candidate that does not
    /// resolve is left off.
    fn mesh_completion_share_paths(&self, typed: &str) -> Vec<(String, Option<String>)> {
        use crate::mesh::shares::{CompletionFilter, case_folding_hint, validate_pattern};

        let Some((root, locations)) = self.share_locations() else {
            return Vec::new();
        };
        let case_insensitive = match self
            .app
            .mesh
            .get()
            .and_then(|runtime| runtime.serving().probed_case_for(&root))
        {
            Some(Some(folds)) => folds,
            Some(None) => return Vec::new(),
            // When the hint cannot tell, judge across case: the direction that hides more.
            None => case_folding_hint(&root).unwrap_or(true),
        };
        if typed.starts_with('/')
            || typed.contains('\\')
            || typed.split('/').any(|segment| segment == "..")
        {
            return Vec::new();
        }
        let (dir_part, tail) = match typed.rfind('/') {
            Some(slash) => typed.split_at(slash + 1),
            None => ("", typed),
        };
        if let Some(dir) = dir_part.strip_suffix('/')
            && validate_pattern(dir).is_err()
        {
            return Vec::new();
        }
        let mut walked = root.clone();
        for segment in dir_part.split('/').filter(|segment| !segment.is_empty()) {
            walked.push(segment);
            if fs::symlink_metadata(&walked).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Vec::new();
            }
        }
        let Ok(canonical_root) = crate::mesh::canonicalize(&root) else {
            return Vec::new();
        };
        let Ok(dir) = crate::mesh::canonicalize(&root.join(dir_part)) else {
            return Vec::new();
        };
        if !dir.starts_with(&canonical_root) {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let filter = CompletionFilter::new(&paths::workspace_config_dirs(), case_insensitive);
        let protected = locations.protected_dirs();
        let mut values: Vec<(String, Option<String>)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with(tail) {
                    return None;
                }
                let relative = format!("{dir_part}{name}");
                if filter.is_hidden(&relative) || filter.is_hidden(&name) {
                    return None;
                }
                let file_type = entry.file_type().ok()?;
                if file_type.is_symlink() {
                    return None;
                }
                let path = crate::mesh::canonicalize(&dir.join(&name)).ok()?;
                if protected.iter().any(|skipped| path.starts_with(skipped)) {
                    return None;
                }
                let value = if file_type.is_dir() {
                    format!("{relative}/")
                } else {
                    relative
                };
                Some((display_text(&value, WIRE_PATH_MAX_BYTES)?, None))
            })
            .collect();
        values.sort();
        values.truncate(200);
        values
    }

    /// Patterns for `.mesh files unshare <TAB>`: every entry of both share files as they are on
    /// disk, described as `{allow|deny|override} . {global|workspace}`; a pattern both
    /// files hold keeps its first description, and one that is nothing but escapes is not
    /// offered. Works while the mesh is off.
    fn mesh_completion_share_patterns(&self) -> Vec<(String, Option<String>)> {
        use crate::mesh::shares::{Layer, RawKind, ShareSet};

        let Some((_, locations)) = self.share_locations() else {
            return Vec::new();
        };
        let mut values = Vec::new();
        for entry in ShareSet::load_quietly(locations).0.entries() {
            let (kind, text) = match entry.kind {
                RawKind::Allow { pattern, .. } => ("allow", pattern),
                RawKind::Deny { pattern } => ("deny", pattern),
                RawKind::Override { path } => ("override", path),
            };
            let Some(text) = display_text(&text, WIRE_PATH_MAX_BYTES) else {
                continue;
            };
            let layer = match entry.layer {
                Layer::Global => "global",
                Layer::Workspace => "workspace",
            };
            push_missing(&mut values, vec![(text, Some(format!("{kind} . {layer}")))]);
        }
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::config::mesh_config::MeshConfig;
    use crate::config::{HelperConfigDirGuard, create_test_ctx};
    use crate::testing::EnvVarGuard;
    #[cfg(unix)]
    use crate::testing::debug_snapshot;
    #[cfg(unix)]
    use crate::testing::{install_log_collector, warn_snapshot};
    use crate::utils::get_env_name;
    use serial_test::serial;
    use std::path::Path;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn destination_row_reads_name_dest8_trust_and_heard_age_in_that_order() {
        use crate::mesh::hex_lower;

        let destination = hex_lower(&[0xd1; 16]);
        let identity = hex_lower(&[0xa1; 16]);
        let heard = DestinationCandidate {
            source: DestinationSource::Peer,
            destination: destination.clone(),
            identity: identity.clone(),
            name: Some("Bea Lab".to_string()),
            heard: Some("3m ago".to_string()),
            extra: None,
            provable: true,
            trusted_record: true,
            verdict: Verdict {
                decision: Decision::Allow,
                rule: Rule::DestinationTrusted,
            },
            standing: IdentityStanding::Trusted {
                all_destinations: false,
            },
            record_standing: None,
            typed: None,
        };
        assert_eq!(
            destination_row(&heard),
            (
                destination.clone(),
                Some(format!(
                    "Bea Lab . {} . trusted . heard 3m ago",
                    short(&destination)
                ))
            )
        );

        let knocker = DestinationCandidate {
            source: DestinationSource::Knock,
            name: Some("Kim".to_string()),
            heard: Some("5m ago".to_string()),
            extra: Some("let me in".to_string()),
            trusted_record: false,
            verdict: Verdict {
                decision: Decision::Refuse,
                rule: Rule::DefaultClosed,
            },
            standing: IdentityStanding::Unknown,
            ..heard.clone()
        };
        assert_eq!(
            destination_row(&knocker).1.unwrap(),
            format!(
                "Kim . {} . untrusted . heard 5m ago . let me in",
                short(&destination)
            ),
            "a knocker's intro trails the row"
        );

        let unnamed = DestinationCandidate {
            name: None,
            verdict: Verdict {
                decision: Decision::Refuse,
                rule: Rule::DefaultClosed,
            },
            standing: IdentityStanding::Unknown,
            ..heard.clone()
        };
        assert_eq!(
            destination_row(&unnamed).1.unwrap(),
            format!(
                "{} . {} . untrusted . heard 3m ago",
                short(&identity),
                short(&destination)
            ),
            "no label and no name: the identity's short hash leads"
        );

        let never_heard = DestinationCandidate {
            source: DestinationSource::Record,
            heard: None,
            ..heard.clone()
        };
        assert_eq!(
            destination_row(&never_heard).1.unwrap(),
            format!("Bea Lab . {} . trusted . heard never", short(&destination)),
            "a record no cache has heard from reads `heard never`"
        );

        let record_less_deny = DestinationCandidate {
            source: DestinationSource::Record,
            identity: String::new(),
            name: None,
            heard: None,
            trusted_record: false,
            verdict: Verdict {
                decision: Decision::Refuse,
                rule: Rule::DestinationDenied,
            },
            standing: IdentityStanding::Unknown,
            ..heard
        };
        assert_eq!(
            destination_row(&record_less_deny).1.unwrap(),
            format!(
                "{} . {} . blocked (session) . heard never",
                short(&destination),
                short(&destination)
            ),
            "a deny without an identity falls back to the destination's own short hash"
        );
    }

    mod name_addressing_tests {
        use super::*;

        fn hash(byte: u8) -> String {
            crate::mesh::hex_lower(&[byte; 16])
        }

        /// The identity every session of this node, and every test candidate, is heard under.
        fn me() -> String {
            hash(0xa1)
        }

        fn session(name: &str, destination: &str) -> AddressName {
            AddressName {
                name: name.to_string(),
                target: NameTarget::Session {
                    destination: destination.to_string(),
                    identity: me(),
                },
            }
        }

        fn label(name: &str, destination: &str) -> AddressName {
            AddressName {
                name: name.to_string(),
                target: NameTarget::UserSession {
                    destination: destination.to_string(),
                    identity: hash(0x33),
                },
            }
        }

        fn candidate(
            destination: &str,
            name: Option<&str>,
            names: &[AddressName],
        ) -> DestinationCandidate {
            DestinationCandidate {
                source: DestinationSource::Peer,
                destination: destination.to_string(),
                identity: me(),
                name: name.map(str::to_string),
                heard: Some("3m ago".to_string()),
                extra: None,
                provable: true,
                trusted_record: true,
                verdict: Verdict {
                    decision: Decision::Allow,
                    rule: Rule::DestinationTrusted,
                },
                standing: IdentityStanding::Trusted {
                    all_destinations: false,
                },
                record_standing: None,
                typed: typed_name(names, destination, &me(), true),
            }
        }

        /// Your sessions come first with their name as the value, then the names you can
        /// type, then rows whose user or session has a name, then the nameless, each group
        /// in the caches' order; every row reads `<user> / <session>`.
        #[test]
        fn completion_rows_offer_sessions_then_labels_then_named_then_nameless() {
            let (temp, laptop, bea, bare) = (hash(0x11), hash(0x22), hash(0x33), hash(0x44));
            let names = vec![session("temp", &temp), label("maki-laptop", &laptop)];
            let unnamed_bea = format!("{} / {}", short(&me()), short(&bea));
            let rows = ordered_rows(vec![
                candidate(&bare, None, &names),
                candidate(&bea, Some(&unnamed_bea), &names),
                candidate(&bea, Some("Bea / 33333333"), &names),
                candidate(&laptop, Some("maki / maki-laptop"), &names),
                candidate(&temp, Some("you / temp"), &names),
            ]);
            let described: Vec<String> = rows
                .into_iter()
                .map(|(value, description)| format!("{value} | {}", description.unwrap()))
                .collect();
            assert_eq!(
                described,
                [
                    "temp | you / temp . 11111111 . trusted . heard 3m ago".to_string(),
                    "maki-laptop | maki / maki-laptop . 22222222 . trusted . heard 3m ago"
                        .to_string(),
                    format!("{bea} | Bea / 33333333 . 33333333 . trusted . heard 3m ago"),
                    format!("{bare} | a1a1a1a1 . 44444444 . trusted . heard 3m ago"),
                    format!("{bea} | {unnamed_bea} . 33333333 . trusted . heard 3m ago"),
                ]
            );
        }

        /// A name is offered as the value only when the verbs would resolve it back to the
        /// row: not when another name is spelled the same, nor when it is a whole hash or
        /// two words.
        #[test]
        fn a_name_that_would_not_resolve_here_is_not_offered() {
            let (a, b) = (hash(0x11), hash(0x22));
            let me = me();
            let shared = vec![session("maki", &a), label("Maki", &b)];
            assert_eq!(typed_name(&shared, &a, &me, true), None);
            assert_eq!(typed_name(&shared, &b, &me, true), None);
            assert_eq!(typed_name(&[label("two words", &a)], &a, &me, true), None);
            assert_eq!(typed_name(&[label(&b, &a)], &a, &me, true), None);
            assert_eq!(
                typed_name(&[session("temp", &a), label("mine", &a)], &a, &me, true),
                Some(TypedName::Session("temp".to_string())),
                "a session beats a label on the same destination"
            );
            let long = "l".repeat(DISPLAY_NAME_MAX_CHARS + 1);
            assert_eq!(
                typed_name(&[label(&long, &a)], &a, &me, true),
                None,
                "a label the row would show cut is not offered"
            );
        }

        /// A row forged at one of your sessions' destinations under another identity is
        /// not your session, so completion does not offer the session's name for it.
        #[test]
        fn a_forged_row_at_your_sessions_destination_is_not_offered_its_name() {
            let temp = hash(0x11);
            let names = vec![session("temp", &temp)];
            assert_eq!(
                typed_name(&names, &temp, &me(), true),
                Some(TypedName::Session("temp".to_string()))
            );
            assert_eq!(typed_name(&names, &temp, &hash(0xbb), true), None);
        }

        /// A session offers its own name; a user's name is never a session row's value,
        /// even for a user with one session, and where a verb reads a user's name as the
        /// user a session name that user's name shares is not offered either.
        #[test]
        fn the_session_name_beats_the_user_name_on_one_session() {
            let (laptop, maki) = (hash(0x22), hash(0x33));
            let user = |name: &str| AddressName {
                name: name.to_string(),
                target: NameTarget::User {
                    identity: maki.clone(),
                    sessions: vec![laptop.clone()],
                },
            };
            let both = vec![user("maki"), label("maki-laptop", &laptop)];
            for identity_labels in [true, false] {
                assert_eq!(
                    typed_name(&both, &laptop, &maki, identity_labels),
                    Some(TypedName::Label("maki-laptop".to_string())),
                    "{identity_labels}"
                );
            }
            let only_user = vec![user("maki")];
            assert_eq!(
                typed_name(&only_user, &laptop, &maki, true),
                None,
                "a user's name is never a session row's value, even with one session"
            );
            assert_eq!(typed_name(&only_user, &laptop, &maki, false), None);
            assert_eq!(
                typed_name(
                    &[user("maki-laptop"), label("maki-laptop", &laptop)],
                    &laptop,
                    &maki,
                    false
                ),
                None,
                "a session name a user's name shares is read as the user"
            );
        }

        /// After a session name or a label, `fetch` and `request` read the caches of the
        /// destination it names, and the peer row a label offers keeps its ` . fetch` tag.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn fetch_and_request_complete_the_destination_a_name_stands_for() {
            use crate::mesh::card::build_card;
            use crate::mesh::file_share::ListedFile;
            use crate::mesh::trust::TrustOptions;

            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-names").await;
            let runtime = fixture.ctx.app.mesh.get().unwrap();
            let own = runtime.current_destination_hash();
            let trusted = fixture.trusted_destination.clone();
            runtime.rename_session("temp");
            runtime
                .trust()
                .trust_destination(
                    fixture.ctx.app.mesh.as_ref(),
                    &trusted,
                    TrustOptions {
                        label: Some("bea-lab".to_string()),
                        note: None,
                    },
                    SystemTime::now(),
                )
                .unwrap();
            for destination in [&own, &trusted] {
                runtime.memory().remember_listing_for_tests(
                    destination,
                    vec![ListedFile {
                        path: format!("{}.md", short(destination)),
                        size: 0,
                    }],
                    SystemTime::now(),
                );
            }
            runtime.card_memory().remember_card(
                &trusted,
                build_card(
                    None,
                    None,
                    None,
                    None,
                    None,
                    &["fetch".to_string()],
                    SystemTime::now(),
                ),
            );

            let rows = fixture.complete(&["files", "fetch", ""]);
            assert_eq!(completion_values(&rows), ["bea-lab"]);
            assert!(
                completion_description(&rows, "bea-lab").ends_with(" . fetch"),
                "{rows:?}"
            );
            for (name, destination) in
                [("temp", &own), ("bea-lab", &trusted), ("BEA-LAB", &trusted)]
            {
                let listed = format!("{}.md", short(destination));
                assert_eq!(
                    completion_values(&fixture.complete(&["files", "fetch", name, ""])),
                    [listed.as_str(), "--if-sha256 "],
                    "{name}"
                );
                assert_eq!(
                    completion_values(&fixture.complete(&["files", "request", name, ""])),
                    [listed.as_str(), "--reason ", "--yes"],
                    "{name}"
                );
            }

            fixture.stop().await;
        }
    }

    mod reserved_name_completion_tests {
        use super::*;

        fn hash(byte: u8) -> String {
            crate::mesh::hex_lower(&[byte; 16])
        }

        fn label(name: &str, destination: &str) -> AddressName {
            AddressName {
                name: name.to_string(),
                target: NameTarget::UserSession {
                    destination: destination.to_string(),
                    identity: hash(0x33),
                },
            }
        }

        fn session(name: &str, destination: &str, identity: &str) -> AddressName {
            AddressName {
                name: name.to_string(),
                target: NameTarget::Session {
                    destination: destination.to_string(),
                    identity: identity.to_string(),
                },
            }
        }

        /// A name the verbs would read as their reserved word or as a flag is never
        /// offered, as a label or as a session name; the row falls back to its hash.
        #[test]
        fn reserved_words_and_flags_are_not_offered_as_names() {
            let me = hash(0xa1);
            let at = hash(0x0b);
            for name in ["clear", "CLEAR", "--attach", "--all"] {
                assert_eq!(
                    typed_name(&[label(name, &at)], &at, &me, true),
                    None,
                    "{name}"
                );
                assert_eq!(
                    typed_name(&[session(name, &at, &me)], &at, &me, true),
                    None,
                    "{name}"
                );
            }
            assert_eq!(
                typed_name(&[label("clearing", &at)], &at, &me, true),
                Some(TypedName::Label("clearing".to_string()))
            );
            assert_eq!(
                typed_name(&[label("bea-lab", &at)], &at, &me, true),
                Some(TypedName::Label("bea-lab".to_string()))
            );
        }
    }

    /// Each verb's filter against eleven candidates that differ in source, proof,
    /// verdict, identity standing or the record's own identity's standing; no filter
    /// reads anything else.
    #[test]
    fn destination_filters_pick_by_source_proof_verdict_and_standing() {
        let candidate =
            |source, provable, trusted_record, decision, rule, standing| DestinationCandidate {
                source,
                destination: "d".to_string(),
                identity: "i".to_string(),
                name: None,
                heard: None,
                extra: None,
                provable,
                trusted_record,
                verdict: Verdict { decision, rule },
                standing,
                record_standing: None,
                typed: None,
            };
        let known = IdentityStanding::Trusted {
            all_destinations: false,
        };
        let covering = IdentityStanding::Trusted {
            all_destinations: true,
        };
        let trusted_peer = candidate(
            DestinationSource::Peer,
            true,
            true,
            Decision::Allow,
            Rule::DestinationTrusted,
            known,
        );
        let covered_peer = candidate(
            DestinationSource::Peer,
            true,
            false,
            Decision::Allow,
            Rule::IdentityTrusted,
            IdentityStanding::Trusted {
                all_destinations: true,
            },
        );
        let covered_record = candidate(
            DestinationSource::Peer,
            true,
            true,
            Decision::Allow,
            Rule::DestinationTrusted,
            IdentityStanding::Trusted {
                all_destinations: true,
            },
        );
        let legacy_peer = candidate(
            DestinationSource::Peer,
            false,
            false,
            Decision::Refuse,
            Rule::DefaultClosed,
            IdentityStanding::Unknown,
        );
        let denied_peer = candidate(
            DestinationSource::Peer,
            true,
            false,
            Decision::Refuse,
            Rule::DestinationDenied,
            known,
        );
        let blocked_knock = candidate(
            DestinationSource::Knock,
            true,
            false,
            Decision::Refuse,
            Rule::IdentityBlocked,
            IdentityStanding::Blocked,
        );
        let knock = candidate(
            DestinationSource::Knock,
            true,
            false,
            Decision::Refuse,
            Rule::DefaultClosed,
            IdentityStanding::Unknown,
        );
        let unheard_record = candidate(
            DestinationSource::Record,
            false,
            true,
            Decision::Allow,
            Rule::DestinationTrusted,
            known,
        );
        let unheard_deny = candidate(
            DestinationSource::Record,
            false,
            false,
            Decision::Refuse,
            Rule::DestinationDenied,
            IdentityStanding::Unknown,
        );
        // The peer table holds the destination under a key the record does not name.
        let rekeyed_under_covering = DestinationCandidate {
            record_standing: Some(covering),
            ..candidate(
                DestinationSource::Peer,
                true,
                true,
                Decision::Refuse,
                Rule::DefaultClosed,
                IdentityStanding::Unknown,
            )
        };
        let rekeyed_under_known = DestinationCandidate {
            record_standing: Some(known),
            ..candidate(
                DestinationSource::Peer,
                true,
                true,
                Decision::Allow,
                Rule::IdentityTrusted,
                covering,
            )
        };
        let all = [
            &trusted_peer,
            &covered_peer,
            &covered_record,
            &legacy_peer,
            &denied_peer,
            &blocked_knock,
            &knock,
            &unheard_record,
            &unheard_deny,
            &rekeyed_under_covering,
            &rekeyed_under_known,
        ];
        let kept = |filter: DestinationFilter| -> Vec<bool> {
            all.iter().map(|candidate| filter.keep(candidate)).collect()
        };
        let t = true;
        let f = false;
        assert_eq!(
            kept(DestinationFilter::Heard),
            [t, t, t, t, f, f, f, f, f, t, t]
        );
        assert_eq!(
            kept(DestinationFilter::HeardOrKnocked),
            [t, t, t, t, t, t, t, f, f, t, t]
        );
        assert_eq!(
            kept(DestinationFilter::TrustedAndHeard),
            [t, t, t, f, f, f, f, f, f, f, t]
        );
        assert_eq!(
            kept(DestinationFilter::Trustable),
            [t, t, t, f, t, f, t, f, f, t, t]
        );
        assert_eq!(
            kept(DestinationFilter::Blockable),
            [t, t, t, t, f, f, t, f, f, t, t]
        );
        assert_eq!(
            kept(DestinationFilter::TrustedRecord),
            [t, f, f, f, f, f, f, t, f, f, t],
            "a record whose own identity holds an all-destinations grant is left out, whatever key the peer table holds it under: `untrust` refuses it"
        );
        assert_eq!(
            kept(DestinationFilter::DestinationRecord),
            [t, f, t, f, f, f, f, t, f, t, t],
            "the share verbs take every record that is not denied"
        );
        assert_eq!(
            kept(DestinationFilter::Denied),
            [f, f, f, f, t, f, f, f, t, f, f]
        );
    }

    #[test]
    fn repl_complete_mesh_offers_words_but_no_peers_while_the_mesh_is_off() {
        let ctx = create_test_ctx();

        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["people", "info", ""],
                ""
            ))
            .is_empty()
        );
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["envoy", "answer", ""],
                ""
            ))
            .is_empty()
        );
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", &["reply", ""], ""))
                .is_empty()
        );
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["envoy", "brief", "set", ""],
                ""
            ))
            .is_empty()
        );
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["envoy", "brief", "clear", ""],
                ""
            ))
            .is_empty()
        );
        let brief: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "brief", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(brief, ["note ", "auto", "manual", "off"]);
        let note: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "brief", "note", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(note, ["clear"]);
        let status: Vec<String> =
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", &["status", ""], ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect();
        assert_eq!(status, ["clear"]);
        let on: Vec<String> =
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", &["on", ""], ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect();
        assert_eq!(on, ["--yes", "--fresh"]);
        for path in [&["off"][..], &["messaging", "broadcast"]] {
            let verb = path.join(" ");
            let flags: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &[path, &[""]].concat(),
                "",
            ))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
            assert_eq!(flags, ["--yes"], "{verb}");
            assert!(
                crate::testing::completion_pairs(ctx.repl_complete(
                    ".mesh",
                    &[path, &["words", ""]].concat(),
                    ""
                ))
                .is_empty(),
                "{verb}: the flag is only honoured as the leading word"
            );
        }
        let message: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["messaging", "send", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(message, ["--yes"], "no peers heard, so the flag alone");
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["messaging", "send", "--yes", ""],
                ""
            ))
            .is_empty(),
            "after the flag come peers, of which there are none, never the flag again"
        );
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["messaging", "send", "words", ""],
                ""
            ))
            .is_empty()
        );
        let knock: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "ask", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(
            knock,
            ["--yes", "--intro "],
            "no peers heard, so the flags alone"
        );
        let trust: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "trust", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(
            trust,
            ["user ", "session "],
            "the reach words, whatever was heard"
        );
        let untrust: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "revoke", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(
            untrust,
            ["user ", "session ", "--stale"],
            "the reach words and the stale sweep, with no trust store to read"
        );
        let forget: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "forget", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(forget, ["user "], "`forget` takes no session");
        for (group, verb) in [("access", "block"), ("access", "unblock")] {
            let flags: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &[group, verb, ""],
                "",
            ))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
            assert_eq!(
                flags,
                ["user ", "session "],
                "{verb}: the reach words, whatever was heard"
            );
        }
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["messaging", "sync", ""],
                ""
            ))
            .is_empty(),
            "`sync` takes no arguments"
        );
        for verb in ["trust", "revoke", "block", "unblock", "forget"] {
            for reach in ["user", "session"] {
                assert!(
                    crate::testing::completion_pairs(ctx.repl_complete(
                        ".mesh",
                        &["access", verb, reach, ""],
                        ""
                    ))
                    .is_empty(),
                    "{verb} {reach}: no peers to offer while the mesh is off"
                );
            }
        }
        let prune: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "revoke", "--stale", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(prune, ["--older-than ", "--dry-run", "--confirm "]);
        let rotate: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["config", "rotate-identity", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(rotate, ["--dry-run", "--confirm "]);
    }

    #[test]
    fn every_path_mesh_completion_matches_is_a_command_row() {
        for &(group, verb) in mesh_path::ALL {
            assert!(
                crate::repl::mesh::COMMANDS
                    .iter()
                    .any(|spec| spec.group == group && spec.verb == verb),
                "`{group} {verb}` completes but is no row of the command table"
            );
        }
    }

    /// The words typed after a command before one of the flags it declares is offered,
    /// one list per place a flag can come; a command not listed offers its flags straight
    /// after the verb.
    #[cfg(unix)]
    fn words_before_flags(group: &str, verb: &str) -> &'static [&'static [&'static str]] {
        match (group, verb) {
            ("", "connect") => &[&["mesh-ab12"]],
            ("", "session") => &[&["name", "ann/laptop"]],
            ("people", "name") => &[&["ann"]],
            ("access", "trust" | "block" | "unblock") => &[&["user", "ann"]],
            ("access", "revoke") => &[&["session", "ann"], &["user", "ann"], &[], &["--stale"]],
            ("access", "forget") => &[&["user", "ann"]],
            ("messaging", "send") => &[&[], &["ann", "hi"], &["ann", "hi", "--attach", "a.md"]],
            ("messaging", "follow-up") | ("envoy", "answer") => {
                &[&["p1", "hi"], &["p1", "hi", "--attach", "a.md"]]
            }
            ("messaging", "inbox") => &[&[], &["clear"], &["--purge-files"]],
            ("envoy", "memory") => &[&["forget", "all"]],
            ("envoy", "dismiss") => &[&[], &["--all"]],
            ("files", "list") => &[&[], &["--effective"], &["ann"]],
            ("files", "grant") => &[&["r1"], &["r1", "--standing"]],
            ("files", "request" | "fetch") => &[&["ann"]],
            ("work", "grant" | "revoke") => &[&["ann"]],
            ("work" | "task", "cancel") => &[&["t1"]],
            ("task", "send") => &[&["ann", "hi"]],
            _ => &[&[]],
        }
    }

    /// Completion offers every flag a command row declares, so a flag added to the table
    /// cannot go without it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn every_flag_a_command_declares_completes() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-declared-flags").await;
        for spec in crate::repl::mesh::COMMANDS {
            let path: Vec<&str> = [spec.group, spec.verb]
                .into_iter()
                .filter(|word| !word.is_empty())
                .collect();
            for flag in spec.flags {
                let offered = words_before_flags(spec.group, spec.verb)
                    .iter()
                    .any(|words| {
                        fixture
                            .complete(&[&path[..], words, &[""]].concat())
                            .iter()
                            .any(|(value, _)| value.trim_end() == *flag)
                    });
                assert!(offered, "`.mesh {}` never offers {flag}", path.join(" "));
            }
        }
        fixture.stop().await;
    }

    #[test]
    fn repl_complete_mesh_invite_offers_its_commands_then_the_create_flags() {
        let ctx = create_test_ctx();
        let values = |args: &[&str]| -> Vec<String> {
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        let flags = ["--user", "--session", "--expires ", "--uses ", "--label "];

        let mut bare = vec!["create ", "list ", "cancel ", "accept "];
        bare.extend(flags);
        assert_eq!(values(&["invite", ""]), bare);
        assert_eq!(values(&["invite", "create", ""]), flags);
        assert_eq!(
            values(&["invite", "--user", ""]),
            ["--expires ", "--uses ", "--label "],
            "a flag first reads as `create`'s, and one scope drops both"
        );
        assert_eq!(
            values(&["invite", "create", "--session", "--uses", "2", ""]),
            ["--expires ", "--label "]
        );
        assert_eq!(values(&["invite", "--expires", ""]), ["1h", "24h", "7d"]);
        assert!(values(&["invite", "--uses", ""]).is_empty());
        assert!(values(&["invite", "create", "--label", ""]).is_empty());
        assert!(values(&["invite", "cancel", ""]).is_empty());
        assert!(values(&["invite", "accept", ""]).is_empty());
        assert!(values(&["invite", "list", ""]).is_empty());
        assert!(
            values(&["people", "--yes", ""]).is_empty(),
            "a group without a default command reads no flag first"
        );
    }

    #[test]
    fn repl_complete_mesh_task_send_offers_its_flags_after_the_session_and_text() {
        let ctx = create_test_ctx();
        let values = |args: &[&str]| -> Vec<String> {
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        let flags = [
            "--profile ",
            "--param ",
            "--file ",
            "--expires-in ",
            "--thread ",
            "--yes",
        ];

        assert_eq!(values(&["task", "send", "ann", "hi", ""]), flags);
        assert_eq!(
            values(&[
                "task",
                "send",
                "ann",
                "hi",
                "--param",
                "repo=coyote",
                "--profile",
                "review",
                "--yes",
                ""
            ]),
            ["--param ", "--file ", "--expires-in ", "--thread "],
            "--param repeats; --profile and --yes are taken once"
        );
        for valued in ["--profile", "--param", "--file", "--expires-in", "--thread"] {
            assert!(
                values(&["task", "send", "ann", "hi", valued, ""]).is_empty(),
                "{valued} takes a value nothing suggests"
            );
        }
    }

    #[test]
    fn repl_complete_mesh_connect_offers_one_scope_after_the_code() {
        let ctx = create_test_ctx();
        let values = |args: &[&str]| -> Vec<String> {
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        assert!(values(&["connect", ""]).is_empty(), "the code comes first");
        assert_eq!(
            values(&["connect", "mesh-ab12", ""]),
            ["--user", "--session"]
        );
        assert!(
            values(&["connect", "mesh-ab12", "--user", ""]).is_empty(),
            "one scope drops both"
        );
        assert!(values(&["connect", "mesh-ab12", "--session", ""]).is_empty());
    }

    #[test]
    fn repl_complete_mesh_network_offers_find_then_its_flags_once_each() {
        let ctx = create_test_ctx();
        let values = |args: &[&str]| -> Vec<String> {
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        assert_eq!(
            values(&["network", ""]),
            ["find ", "list ", "remove ", "--keep", "--yes"]
        );
        assert_eq!(values(&["network", "find", ""]), ["--keep", "--yes"]);
        assert_eq!(values(&["network", "--yes", ""]), ["--keep"]);
        assert!(values(&["network", "find", "--keep", "--yes", ""]).is_empty());
        assert!(values(&["network", "list", ""]).is_empty());
        assert_eq!(
            values(&["network", "remove", ""]),
            ["--yes"],
            "a test names no mesh service config, so no entry name completes"
        );
    }

    #[test]
    fn network_remove_completes_the_names_coyote_added_then_yes() {
        let dir = crate::mesh::test_support::TempDir::new("completion-network-remove");
        fs::write(
            dir.path.join("config"),
            "[interfaces]\n  # Added by Coyote (managed entry)\n  [[Coyote: Hub One]]\n    \
             type = TCPClientInterface\n  [[Other]]\n    type = AutoInterface\n",
        )
        .unwrap();
        let locator = RnsdLocator {
            dir_override: Some(dir.path.clone()),
        };
        let rns = rns_block::locate(&locator, &Default::default()).unwrap();
        let names: Vec<String> = network_remove_values(Some(&rns))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
        assert_eq!(names, ["Hub One", "--yes"]);
        assert_eq!(network_remove_values(None), [("--yes".to_string(), None)]);
    }

    /// The flat verbs the grouped paths replaced, each of which used to complete flags or
    /// destinations.
    const RETIRED_MESH_VERBS: [&str; 16] = [
        "trust",
        "untrust",
        "forget",
        "block",
        "unblock",
        "rotate",
        "brief",
        "broadcast",
        "message",
        "knock",
        "peers",
        "info",
        "pending",
        "answer",
        "shares",
        "allow",
    ];

    #[test]
    fn repl_complete_mesh_offers_nothing_after_a_retired_verb_while_the_mesh_is_off() {
        let ctx = create_test_ctx();
        for verb in RETIRED_MESH_VERBS {
            let offered =
                crate::testing::completion_pairs(ctx.repl_complete(".mesh", &[verb, ""], ""));
            assert!(offered.is_empty(), "{verb}: {offered:?}");
        }
    }

    #[test]
    fn mesh_completion_table_holds_each_list_a_line_reaches_by_whole_words() {
        let ctx = create_test_ctx();
        let table = ctx.mesh_completion_table();
        for words in [
            &["people"][..],
            &["session"],
            &["session", "name"],
            &["status"],
            &["access", "revoke"],
            &["access", "revoke", "--stale"],
            &["envoy", "brief"],
            &["envoy", "brief", "note"],
        ] {
            let key: Vec<String> = words.iter().map(|word| word.to_string()).collect();
            let mut args = words.to_vec();
            args.push("");
            let expected = ctx.mesh_completion(&args);
            assert_eq!(
                table.get(&key),
                (!expected.is_empty()).then_some(&expected),
                "{words:?}"
            );
        }
        assert_eq!(
            table[&vec!["session".to_string()]],
            [("name ".to_string(), None)]
        );
        assert!(
            !table.contains_key(&vec!["people".to_string(), "info".to_string()]),
            "a list with nothing in it while the mesh is off is left out"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn mesh_completion_table_holds_the_peers_a_verb_argument_reaches_while_the_mesh_is_on() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-table").await;
        let table = fixture.ctx.mesh_completion_table();
        for words in [&["access", "trust"][..], &["access", "trust", "user"]] {
            let key: Vec<String> = words.iter().map(|word| word.to_string()).collect();
            let mut args = words.to_vec();
            args.push("");
            let expected = fixture.ctx.mesh_completion(&args);
            assert!(!expected.is_empty(), "{words:?} has rows to offer");
            assert_eq!(table.get(&key), Some(&expected), "{words:?}");
        }
        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_offers_nothing_after_a_retired_verb_while_the_mesh_is_on() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-retired-verbs").await;
        assert!(
            !fixture.complete(&["people", "info", ""]).is_empty(),
            "the fixture has peers to offer"
        );
        for verb in RETIRED_MESH_VERBS {
            let offered = fixture.complete(&[verb, ""]);
            assert!(offered.is_empty(), "{verb}: {offered:?}");
        }
        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_doctor_offers_the_sessions_people_info_does() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-doctor").await;
        let info = fixture.complete(&["people", "info", ""]);
        assert!(!info.is_empty(), "the fixture has sessions to offer");
        assert_eq!(fixture.complete(&["doctor", ""]), info);
        assert!(fixture.complete(&["doctor", "x", ""]).is_empty());
        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_info_reads_the_peer_table_and_the_knock_cache_in_one_row_shape() {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::knocks::{KNOCK_RECORD_VERSION, KnockRecord};
        use crate::mesh::test_support::{PeerSighting, derived_sighting};
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let started = crate::mesh::test_support::started_runtime("rc-mesh-complete").await;
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| app.mesh.enabled = true);
        ctx.app.mesh.install(started.runtime.clone()).unwrap();

        let brief = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "brief", ""],
            "",
        ));
        assert_eq!(brief.len(), 4, "{brief:?}");
        assert!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["people", "info", ""],
                ""
            ))
            .is_empty(),
            "an empty peer table and knock cache offer nothing"
        );

        // Three peers heard on the mesh, each seen minutes ago so the age component reads
        // the same however long the assertions take: one named and provable, so it can be
        // trusted under a label past the display cap; one whose announced name is past the
        // cap; and one without a name whose destination a knock record below shares, so
        // the peer row must win.
        let now = SystemTime::now();
        let provable = derived_sighting("rc-mesh-complete-tam", Some("Tam"));
        let trusted = provable.destination_hash.clone();
        let tam_identity = provable.identity_hash.clone();
        let long_label = format!("Tam's desk {}", "l".repeat(DISPLAY_NAME_MAX_CHARS));
        let long_name = format!("Ann {}", "n".repeat(DISPLAY_NAME_MAX_CHARS));
        let named_peer = hex_lower(&[0xa1; 16]);
        let named_peer_identity = hex_lower(&[0xa2; 16]);
        let named = hex_lower(&[0xd1; 16]);
        let named_identity = hex_lower(&[0xd2; 16]);
        started
            .runtime
            .peers()
            .observe(provable, now - Duration::from_secs(60));
        started.runtime.peers().observe(
            PeerSighting {
                destination_hash: named_peer.clone(),
                identity_hash: named_peer_identity.clone(),
                name_hash: String::new(),
                public_key: None,
                display_name: Some(long_name.clone()),
                protocol_version: 1,
            },
            now - Duration::from_secs(10 * 60),
        );
        started.runtime.peers().observe(
            PeerSighting {
                destination_hash: named.clone(),
                identity_hash: named_identity.clone(),
                name_hash: String::new(),
                public_key: None,
                display_name: None,
                protocol_version: 1,
            },
            now - Duration::from_secs(2 * 60),
        );
        started
            .runtime
            .trust()
            .trust_destination(
                ctx.app.mesh.as_ref(),
                &trusted,
                TrustOptions {
                    label: Some(long_label.clone()),
                    note: None,
                },
                now,
            )
            .unwrap();
        let peer_description = format!(
            "{} / {1} . {1} . untrusted . heard 2m ago",
            short(&named_identity),
            short(&named)
        );
        let before = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["people", "info", ""],
            "",
        ));
        assert_eq!(
            before,
            [
                (
                    trusted.clone(),
                    Some(format!(
                        "{} / {} . {} . trusted . heard 1m ago",
                        short(&tam_identity),
                        &long_label[..DISPLAY_NAME_MAX_CHARS],
                        short(&trusted)
                    ))
                ),
                (named.clone(), Some(peer_description.clone())),
                (
                    named_peer.clone(),
                    Some(format!(
                        "{} / {1} . {1} . untrusted . heard 10m ago",
                        short(&named_peer_identity),
                        short(&named_peer)
                    ))
                ),
            ],
            "peer rows read `{{user}} / {{session}} . {{dest8}} . {{trust}} . heard {{age}}`, the named most recently seen first, then the nameless, a name cut to the display cap; an announced name is not a name"
        );
        let knock = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["access", "ask", ""],
            "",
        ));
        assert_eq!(
            &knock[..before.len()],
            &before[..],
            "`knock` offers the peer table alone, then its flags"
        );

        // Three knockers: one named, with the longest intro the cache accepts; one that
        // shares a heard destination; one bare; each knocked five minutes ago so the age
        // reads the same however long the assertions take. The bare one knocked four
        // times over the minutes before, newest appended last, so its one row must carry
        // the newest knock's age.
        let knocked_at = |minutes: u64| Rfc3339::at(now - Duration::from_secs(minutes * 60));
        let received_at = knocked_at(5);
        let long_intro = "x".repeat(crate::mesh::knocks::KNOCK_INTRO_MAX_CHARS);
        let kim = hex_lower(&[0xdd; 16]);
        let bare = hex_lower(&[0xd3; 16]);
        let bare_identity = hex_lower(&[0xd4; 16]);
        let mut records = vec![
            (
                bare.clone(),
                bare_identity.clone(),
                None,
                None,
                knocked_at(20),
            ),
            (
                bare.clone(),
                bare_identity.clone(),
                None,
                None,
                knocked_at(15),
            ),
            (
                bare.clone(),
                bare_identity.clone(),
                None,
                None,
                knocked_at(10),
            ),
            (
                kim.clone(),
                hex_lower(&[0xde; 16]),
                Some("Kim".to_string()),
                Some(long_intro.clone()),
                received_at.clone(),
            ),
            (
                named.clone(),
                named_identity.clone(),
                Some("Wanderer Two".to_string()),
                Some("let me in".to_string()),
                received_at.clone(),
            ),
        ];
        records.push((
            bare.clone(),
            bare_identity.clone(),
            None,
            Some("let me in".to_string()),
            received_at,
        ));
        for (destination_hash, identity_hash, display_name, intro, received_at) in records {
            started
                .runtime
                .knock_gate()
                .cache()
                .append(
                    KnockRecord {
                        version: KNOCK_RECORD_VERSION,
                        received_at,
                        identity_hash,
                        destination_hash,
                        name_hash: String::new(),
                        display_name,
                        intro,
                        hops: 1,
                    },
                    SystemTime::now(),
                )
                .unwrap();
        }

        let info = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["people", "info", ""],
            "",
        ));
        let kim_row = (
            kim.clone(),
            Some(format!(
                "{} / {1} . {1} . untrusted . heard 5m ago . {2}",
                short(&hex_lower(&[0xde; 16])),
                short(&kim),
                &long_intro[..DISPLAY_NAME_MAX_CHARS]
            )),
        );
        let bare_row = (
            bare.clone(),
            Some(format!(
                "{} / {} . {} . untrusted . heard 5m ago . let me in",
                short(&bare_identity),
                short(&bare),
                short(&bare)
            )),
        );
        assert_eq!(
            info,
            [
                before[0].clone(),
                before[1].clone(),
                before[2].clone(),
                bare_row,
                kim_row,
            ],
            "`info` offers the named rows before the nameless ones, the peer table before the knockers within each, in the same shape, a knocker's row ending with the intro cut to the display cap, a destination with four cached knocks once with its newest age, and the shared destination not again"
        );
        assert!(
            !info.iter().any(|(_, description)| description
                .as_deref()
                .is_some_and(|text| text.contains("Wanderer Two"))),
            "the peer row wins over the knock row for a shared destination: {info:?}"
        );
        assert_eq!(
            completion_description(&info, &named),
            peer_description,
            "the shared destination's row is the peer's, without the knock's intro"
        );
        assert_eq!(
            crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["access", "ask", ""],
                ""
            )),
            knock,
            "`knock` never offers a knocker"
        );
        for (group, verb, tail) in [
            ("messaging", "send", &["--yes"][..]),
            ("people", "status", &[]),
        ] {
            assert_eq!(
                completion_values(&crate::testing::completion_pairs(ctx.repl_complete(
                    ".mesh",
                    &[group, verb, ""],
                    ""
                ))),
                [&[trusted.as_str()][..], tail].concat(),
                "`{verb}` offers the heard peers the list allows, never a merely heard one or a knocker"
            );
        }
        assert_eq!(
            completion_values(&crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["messaging", "send", "--yes", ""],
                ""
            ))),
            [trusted.as_str()]
        );

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// One mesh for the trust-verb completion tests: five heard peers (Bea, trusted by
    /// destination under a label; Cal, merely heard; Dov, whose identity is blocked; Eve,
    /// an instance refused under her identity trusted for all; Fay, recorded before name
    /// hashes were kept), a knocker with a name hash and one from before name hashes were
    /// kept, an identity trusted for all its destinations that was never heard, and the
    /// node's own identity, which the start grants every destination as `this node`.
    #[cfg(unix)]
    struct MeshCompletionFixture {
        started: crate::mesh::test_support::StartedRuntime,
        ctx: RequestContext,
        trusted_destination: String,
        trusted_peer_identity: String,
        heard_destination: String,
        heard_identity: String,
        blocked_destination: String,
        blocked_identity: String,
        refused_destination: String,
        refused_peer_identity: String,
        legacy_destination: String,
        legacy_identity: String,
        provable_knock: KnockRecord,
        legacy_knock: KnockRecord,
        blocked_knock: KnockRecord,
        trusted_identity: String,
        own_identity: String,
    }

    #[cfg(unix)]
    impl MeshCompletionFixture {
        fn complete(&self, args: &[&str]) -> Vec<(String, Option<String>)> {
            crate::testing::completion_pairs(self.ctx.repl_complete(".mesh", args, ""))
        }

        async fn stop(self) {
            assert!(self.ctx.app.mesh.stop().await.unwrap());
            self.started.relay_handle.abort();
        }
    }

    #[cfg(unix)]
    async fn seed_mesh_completion_fixture(tag: &str) -> MeshCompletionFixture {
        seed_mesh_completion_fixture_with(tag, |_| {}).await
    }

    /// `seed_mesh_completion_fixture` with the node's config adjusted before it starts.
    #[cfg(unix)]
    async fn seed_mesh_completion_fixture_with(
        tag: &str,
        adjust: impl FnOnce(&mut MeshConfig),
    ) -> MeshCompletionFixture {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::knocks::KNOCK_RECORD_VERSION;
        use crate::mesh::test_support::{PeerSighting, derived_sighting, started_runtime_with};
        use crate::mesh::trust::TrustOptions;

        let started = started_runtime_with(tag, adjust).await;
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| app.mesh.enabled = true);
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let now = SystemTime::now();

        // Seen minutes apart so the newest-first order is fixed however long the test takes.
        let bea = derived_sighting(&format!("{tag}-bea"), Some("Bea"));
        let cal = derived_sighting(&format!("{tag}-cal"), Some("Cal"));
        let dov = derived_sighting(&format!("{tag}-dov"), Some("Dov"));
        let eve = derived_sighting(&format!("{tag}-eve"), Some("Eve"));
        let fay = PeerSighting {
            name_hash: String::new(),
            ..derived_sighting(&format!("{tag}-fay"), Some("Fay"))
        };
        let trusted_destination = bea.destination_hash.clone();
        let trusted_peer_identity = bea.identity_hash.clone();
        let heard_destination = cal.destination_hash.clone();
        let heard_identity = cal.identity_hash.clone();
        let blocked_destination = dov.destination_hash.clone();
        let blocked_identity = dov.identity_hash.clone();
        let refused_destination = eve.destination_hash.clone();
        let refused_peer_identity = eve.identity_hash.clone();
        let legacy_destination = fay.destination_hash.clone();
        let legacy_identity = fay.identity_hash.clone();
        for (minutes, peer) in [(1, bea), (2, cal), (3, dov), (4, eve), (5, fay)] {
            started
                .runtime
                .peers()
                .observe(peer, now - Duration::from_secs(minutes * 60));
        }

        // Knocked minutes apart, oldest appended first, so "newest first" is a real order.
        // Kim's knock derives like a real one, so `trust` can prove it as the completion
        // promises; the other two are refused for reasons the hashes do not reach.
        let knocked_at = |minutes: u64| Rfc3339::at(now - Duration::from_secs(minutes * 60));
        let kim = derived_sighting(&format!("{tag}-kim"), Some("Kim"));
        let provable_knock = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: knocked_at(5),
            identity_hash: kim.identity_hash,
            destination_hash: kim.destination_hash,
            name_hash: kim.name_hash,
            display_name: Some("Kim".to_string()),
            intro: Some("let me in".to_string()),
            hops: 1,
        };
        let legacy_knock = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: knocked_at(4),
            identity_hash: hex_lower(&[0xc6; 16]),
            destination_hash: hex_lower(&[0xc5; 16]),
            name_hash: String::new(),
            display_name: None,
            intro: None,
            hops: 1,
        };
        let blocked_knock = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: knocked_at(3),
            identity_hash: blocked_identity.clone(),
            destination_hash: hex_lower(&[0xc9; 16]),
            name_hash: hex_lower(&[0xca; 10]),
            display_name: Some("Dov".to_string()),
            intro: None,
            hops: 1,
        };
        for knock in [&provable_knock, &legacy_knock, &blocked_knock] {
            started
                .runtime
                .knock_gate()
                .cache()
                .append(knock.clone(), now)
                .unwrap();
        }

        let trust = started.runtime.trust();
        let mesh = ctx.app.mesh.as_ref();
        trust
            .trust_destination(
                mesh,
                &trusted_destination,
                TrustOptions {
                    label: Some("Bea Lab".to_string()),
                    note: None,
                },
                now,
            )
            .unwrap();
        let trusted_identity = hex_lower(&[0xc8; 16]);
        trust
            .trust_identity(mesh, &trusted_identity, TrustOptions::default(), now)
            .unwrap();
        trust
            .block_identity(mesh, &blocked_identity, None, now)
            .unwrap();
        trust
            .trust_identity(mesh, &refused_peer_identity, TrustOptions::default(), now)
            .unwrap();
        trust
            .trust_destination(mesh, &refused_destination, TrustOptions::default(), now)
            .unwrap();
        let refused = trust
            .deny_destination(mesh, &refused_destination, None, now, false)
            .unwrap();
        assert_eq!(
            refused.identity.as_deref(),
            Some(refused_peer_identity.as_str())
        );
        assert!(refused.record_removed);
        let own_identity = started.runtime.fingerprint().to_string();

        MeshCompletionFixture {
            started,
            ctx,
            trusted_destination,
            trusted_peer_identity,
            heard_destination,
            heard_identity,
            blocked_destination,
            blocked_identity,
            refused_destination,
            refused_peer_identity,
            legacy_destination,
            legacy_identity,
            provable_knock,
            legacy_knock,
            blocked_knock,
            trusted_identity,
            own_identity,
        }
    }

    fn completion_values(rows: &[(String, Option<String>)]) -> Vec<&str> {
        rows.iter().map(|(value, _)| value.as_str()).collect()
    }

    #[cfg(unix)]
    fn completion_description(rows: &[(String, Option<String>)], value: &str) -> String {
        rows.iter()
            .find(|(candidate, _)| candidate == value)
            .unwrap_or_else(|| panic!("{value} is offered, got {rows:?}"))
            .1
            .clone()
            .expect("every row carries a description")
    }

    /// Gus: a peer-table row recorded before name hashes were kept, and a later knock of
    /// the same instance that carries one. Returns his destination.
    #[cfg(unix)]
    fn seed_peer_proven_only_by_a_later_knock(
        fixture: &MeshCompletionFixture,
        tag: &str,
    ) -> String {
        use crate::mesh::Rfc3339;
        use crate::mesh::knocks::{KNOCK_RECORD_VERSION, KnockRecord};
        use crate::mesh::test_support::derived_sighting;

        let now = SystemTime::now();
        let mut gus = derived_sighting(&format!("{tag}-gus"), Some("Gus"));
        let gus_name_hash = std::mem::take(&mut gus.name_hash);
        let destination = gus.destination_hash.clone();
        let identity = gus.identity_hash.clone();
        fixture
            .started
            .runtime
            .peers()
            .observe(gus, now - Duration::from_secs(6 * 60));
        fixture
            .started
            .runtime
            .knock_gate()
            .cache()
            .append(
                KnockRecord {
                    version: KNOCK_RECORD_VERSION,
                    received_at: Rfc3339::at(now - Duration::from_secs(2 * 60)),
                    identity_hash: identity,
                    destination_hash: destination.clone(),
                    name_hash: gus_name_hash,
                    display_name: Some("Gus".to_string()),
                    intro: Some("it is me".to_string()),
                    hops: 1,
                },
                now,
            )
            .unwrap();
        destination
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_trust_offers_provable_peers_and_knockers_but_not_a_blocked_identity()
     {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-trust").await;
        // The verb resolves Gus from his peer-table row and refuses it until his next
        // announce; the knock that could prove him is never read while the row stands.
        let unproven_destination =
            seed_peer_proven_only_by_a_later_knock(&fixture, "rc-mesh-complete-trust");

        let trust = fixture.complete(&["access", "trust", "session", ""]);
        assert_eq!(
            completion_values(&trust),
            [
                fixture.trusted_destination.as_str(),
                fixture.heard_destination.as_str(),
                fixture.refused_destination.as_str(),
                fixture.provable_knock.destination_hash.as_str(),
            ],
            "provable heard peers newest first, then provable knockers"
        );
        assert_eq!(
            completion_description(&trust, &fixture.trusted_destination),
            format!(
                "{} / Bea Lab . {} . trusted . heard 1m ago",
                short(&fixture.trusted_peer_identity),
                short(&fixture.trusted_destination)
            ),
            "the session's name leads, under its user; the announced name is not a name"
        );
        assert_eq!(
            completion_description(&trust, &fixture.heard_destination),
            format!(
                "{} / {1} . {1} . untrusted . heard 2m ago",
                short(&fixture.heard_identity),
                short(&fixture.heard_destination)
            )
        );
        assert_eq!(
            completion_description(&trust, &fixture.refused_destination),
            format!(
                "{} / {1} . {1} . blocked (session) . heard 4m ago",
                short(&fixture.refused_peer_identity),
                short(&fixture.refused_destination)
            ),
            "a blocked instance is offered, since `trust` lifts the block, and says so"
        );
        assert_eq!(
            completion_description(&trust, &fixture.provable_knock.destination_hash),
            format!(
                "{} / {1} . {1} . untrusted . heard 5m ago . let me in",
                short(&fixture.provable_knock.identity_hash),
                short(&fixture.provable_knock.destination_hash)
            ),
            "a knocker is described in the same shape, its intro trailing"
        );
        assert!(
            !trust
                .iter()
                .any(|(value, _)| *value == unproven_destination),
            "a peer row without its name hash is what `trust` reads, whatever a later knock carries: {trust:?}"
        );
        for path in [
            &["access", "block", "session", ""][..],
            &["people", "info", ""],
        ] {
            assert_eq!(
                completion_description(&fixture.complete(path), &unproven_destination),
                format!(
                    "{} / {1} . {1} . untrusted . heard 6m ago",
                    short(
                        &fixture
                            .started
                            .runtime
                            .peers()
                            .get(&unproven_destination)
                            .unwrap()
                            .identity_hash
                    ),
                    short(&unproven_destination)
                ),
                "`{}` needs no proof and shows the peer row, without the knock's intro",
                path[1]
            );
        }
        assert!(
            !trust
                .iter()
                .any(|(value, _)| *value == fixture.legacy_knock.destination_hash),
            "a knock without a name hash cannot be proven, so `trust` would refuse it"
        );
        assert!(
            !trust
                .iter()
                .any(|(value, _)| *value == fixture.legacy_destination),
            "a peer recorded without its name hash cannot be proven either"
        );
        assert!(
            !trust
                .iter()
                .any(|(value, _)| *value == fixture.blocked_destination),
            "a blocked identity's destination is refused until `.mesh access unblock`"
        );
        assert!(
            !trust
                .iter()
                .any(|(value, _)| *value == fixture.blocked_knock.destination_hash),
            "a knock from a blocked identity is refused the same way"
        );
        assert!(
            fixture
                .complete(&["people", "info", ""])
                .iter()
                .any(|(value, _)| *value == fixture.blocked_knock.destination_hash),
            "the knock is still cached; the `trust` filter keeps it out"
        );
        assert_eq!(
            completion_description(
                &fixture.complete(&["people", "info", ""]),
                &fixture.blocked_knock.destination_hash
            ),
            format!(
                "{} / {1} . {1} . blocked (user) . heard 3m ago",
                short(&fixture.blocked_knock.identity_hash),
                short(&fixture.blocked_knock.destination_hash)
            )
        );

        fixture.stop().await;
    }

    /// Every destination a trust verb's completion offers is one the verb takes: `trust`
    /// proves it, `untrust` and `block` do not refuse it in a dry run, and `unblock` finds
    /// its deny. Gus's row, proven by a knock the verb never reads, and Bea's record under
    /// an all-destinations grant are two a looser filter offers and the verb refuses; Hal's
    /// record, bound to an identity trusted for all while the peer table holds his
    /// destination under another key, is the third: `untrust` reads the record's identity
    /// first, so judging the row's would offer what the verb refuses.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_offered_destinations_are_accepted_by_their_verb() {
        use crate::mesh::hex_lower;
        use crate::mesh::test_support::{PeerSighting, derived_sighting};
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-sweep").await;
        seed_peer_proven_only_by_a_later_knock(&fixture, "rc-mesh-complete-sweep");
        let now = SystemTime::now();
        let trust = fixture.started.runtime.trust();
        let mesh = fixture.ctx.app.mesh.as_ref();
        let peers = fixture.started.runtime.peers();
        trust
            .trust_identity(
                mesh,
                &fixture.trusted_peer_identity,
                TrustOptions::default(),
                now,
            )
            .unwrap();
        // Cal's record is the one `untrust` has left to offer once Bea's is covered.
        trust
            .trust_destination(
                mesh,
                &fixture.heard_destination,
                TrustOptions::default(),
                now,
            )
            .unwrap();
        // Hal: recorded under his proven identity, then heard again as a row from before
        // name hashes were kept that names another key; his record's identity is then
        // trusted for all.
        let hal = derived_sighting("rc-mesh-complete-sweep-hal", Some("Hal"));
        let rekeyed_destination = hal.destination_hash.clone();
        let record_identity = hal.identity_hash.clone();
        let heard_at = now - Duration::from_secs(7 * 60);
        peers.observe(hal, heard_at);
        trust
            .trust_destination(mesh, &rekeyed_destination, TrustOptions::default(), now)
            .unwrap();
        peers.observe(
            PeerSighting {
                destination_hash: rekeyed_destination.clone(),
                identity_hash: hex_lower(&[0xcb; 16]),
                name_hash: String::new(),
                public_key: None,
                display_name: Some("Hal".to_string()),
                protocol_version: 1,
            },
            heard_at,
        );
        trust
            .trust_identity(mesh, &record_identity, TrustOptions::default(), now)
            .unwrap();

        let offered = |verb: &str| -> Vec<String> {
            fixture
                .complete(&["access", verb, "session", ""])
                .into_iter()
                .map(|(value, _)| value)
                .filter(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
                .collect()
        };
        let trustable = offered("trust");
        let untrustable = offered("revoke");
        let blockable = offered("block");
        let unblockable = offered("unblock");

        assert!(
            !untrustable.contains(&rekeyed_destination),
            "`untrust` offers Hal's record, whose own identity is trusted for all: {untrustable:?}"
        );
        assert!(
            blockable.contains(&rekeyed_destination),
            "`block` still takes Hal's heard row: {blockable:?}"
        );
        let denied: HashSet<String> = trust
            .denied()
            .into_iter()
            .map(|record| record.hash)
            .collect();
        for destination in &unblockable {
            assert!(
                denied.contains(destination),
                "`unblock` offers {destination}, which holds no deny: {denied:?}"
            );
        }
        for destination in &untrustable {
            let outcome = trust.untrust_destination(mesh, destination, true);
            assert!(
                outcome.is_ok(),
                "`untrust` offers {destination} and refuses it: {outcome:?}"
            );
        }
        for destination in &blockable {
            let outcome = trust.deny_destination(mesh, destination, None, now, true);
            assert!(
                outcome.is_ok(),
                "`block` offers {destination} and refuses it: {outcome:?}"
            );
        }
        // Last, since `trust` has no dry run and each grant it writes stands from then on.
        for destination in &trustable {
            let outcome = trust.trust_destination(mesh, destination, TrustOptions::default(), now);
            assert!(
                outcome.is_ok(),
                "`trust` offers {destination} and refuses it: {outcome:?}"
            );
        }

        // The sweep proved something: each list held what the fixture put there.
        assert_eq!(
            untrustable,
            std::slice::from_ref(&fixture.heard_destination)
        );
        assert_eq!(
            unblockable,
            std::slice::from_ref(&fixture.refused_destination)
        );
        assert!(trustable.len() >= 4, "{trustable:?}");
        assert!(blockable.len() > trustable.len(), "{blockable:?}");

        fixture.stop().await;
    }

    /// The rows run the peer table, then the knock cache, then the records no cache has
    /// heard from in the trust list's key order: `untrust` pins the peer-then-record seam
    /// with two aged-out records, `unblock` the knock-then-record one with a denied
    /// knocker and two denies on hashes never heard.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_rows_run_peers_then_knockers_then_unheard_records_in_list_order() {
        use crate::mesh::hex_lower;
        use crate::mesh::test_support::derived_sighting;
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-order").await;
        let now = SystemTime::now();
        let trust = fixture.started.runtime.trust();
        let mesh = fixture.ctx.app.mesh.as_ref();
        let peers = fixture.started.runtime.peers();

        let mut unheard: Vec<String> = ["ida", "jon"]
            .into_iter()
            .map(|who| {
                let peer = derived_sighting(&format!("rc-mesh-complete-order-{who}"), None);
                let destination = peer.destination_hash.clone();
                peers.observe(peer, now - crate::mesh::PEER_TTL - Duration::from_secs(60));
                trust
                    .trust_destination(mesh, &destination, TrustOptions::default(), now)
                    .unwrap();
                destination
            })
            .collect();
        let swept = peers.sweep(now);
        assert_eq!(swept.len(), 2, "only the two stale rows age out: {swept:?}");
        unheard.sort_unstable();
        assert_eq!(
            completion_values(&fixture.complete(&["access", "revoke", "session", ""])),
            [
                fixture.trusted_destination.as_str(),
                unheard[0].as_str(),
                unheard[1].as_str(),
            ],
            "the heard record first, then the records no cache holds in key order"
        );

        let knocker = fixture.provable_knock.destination_hash.as_str();
        let never_heard = [hex_lower(&[0xe1; 16]), hex_lower(&[0xe2; 16])];
        for destination in [knocker, &never_heard[0], &never_heard[1]] {
            trust
                .deny_destination(mesh, destination, None, now, false)
                .unwrap();
        }
        assert_eq!(
            completion_values(&fixture.complete(&["access", "unblock", "session", ""])),
            [
                fixture.refused_destination.as_str(),
                knocker,
                never_heard[0].as_str(),
                never_heard[1].as_str(),
            ],
            "the denied peer, then the denied knocker, then the denies on hashes never heard in key order"
        );

        fixture.stop().await;
    }

    /// A second heard instance of an identity trusted through one destination has no
    /// record and no all-destinations grant: its row reads `known`, the sending verbs
    /// drop it, and the verbs that take any heard peer keep it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_offers_a_known_instance_to_info_knock_block_and_trust_only() {
        use crate::mesh::test_support::{PeerSighting, derived_sighting};

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-known").await;
        let desk = PeerSighting {
            identity_hash: fixture.trusted_peer_identity.clone(),
            ..derived_sighting("rc-mesh-complete-known-desk", Some("Bea"))
        };
        let known = desk.destination_hash.clone();
        fixture
            .started
            .runtime
            .peers()
            .observe(desk, SystemTime::now() - Duration::from_secs(7 * 60));

        let info = fixture.complete(&["people", "info", ""]);
        assert_eq!(
            completion_description(&info, &known),
            format!(
                "{} / {1} . {1} . known . heard 7m ago",
                short(&fixture.trusted_peer_identity),
                short(&known)
            ),
            "a session with no name reads its short hash under its user"
        );
        for path in [
            &["access", "ask", ""][..],
            &["access", "block", "session", ""],
            &["access", "trust", "session", ""],
        ] {
            assert_eq!(
                completion_description(&fixture.complete(path), &known),
                completion_description(&info, &known),
                "`{}` keeps the known instance in the same row",
                path[1]
            );
        }
        for (group, verb) in [("people", "status"), ("messaging", "send")] {
            let rows = fixture.complete(&[group, verb, ""]);
            assert!(
                !rows.iter().any(|(value, _)| *value == known),
                "`{verb}` would not send to a known instance: {rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|(value, _)| *value == fixture.trusted_destination),
                "`{verb}` still offers the trusted instance of the same identity: {rows:?}"
            );
        }

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_trust_identity_offers_peer_table_identities_only_minus_blocked() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-trust-id").await;
        fixture
            .started
            .runtime
            .trust()
            .set_person_alias(&fixture.trusted_peer_identity, Some("Bea"), &[])
            .unwrap();

        let identities = fixture.complete(&["access", "trust", "user", ""]);
        let hash = |identity: &str| Some(short(identity).to_string());
        assert_eq!(
            identities,
            [
                (
                    fixture.trusted_peer_identity.clone(),
                    Some("Bea".to_string())
                ),
                (
                    fixture.heard_identity.clone(),
                    hash(&fixture.heard_identity)
                ),
                (
                    fixture.refused_peer_identity.clone(),
                    hash(&fixture.refused_peer_identity)
                ),
                (
                    fixture.legacy_identity.clone(),
                    hash(&fixture.legacy_identity)
                ),
            ],
            "heard identities newest first, each named as its user reads in the people view, never by an announced name"
        );
        assert!(
            !identities
                .iter()
                .any(|(value, _)| *value == fixture.provable_knock.identity_hash),
            "a knocker's identity is its own claim, not one the peer table has seen"
        );
        assert!(
            !identities
                .iter()
                .any(|(value, _)| *value == fixture.blocked_identity),
            "a blocked identity is refused until `.mesh access unblock`"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_people_name_offers_heard_then_trusted_users_then_clear() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-people-name").await;
        fixture
            .started
            .runtime
            .trust()
            .set_person_alias(&fixture.trusted_peer_identity, Some("Bea"), &[])
            .unwrap();

        let users = fixture.complete(&["people", "name", ""]);
        let heard = [
            fixture.trusted_peer_identity.as_str(),
            fixture.heard_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
            fixture.legacy_identity.as_str(),
        ];
        assert_eq!(
            completion_values(&users[..heard.len()]),
            heard,
            "heard users first, in the order `access trust user` offers them: {users:?}"
        );
        assert_eq!(
            users[0].1.as_deref(),
            Some("Bea"),
            "named as the people view names them"
        );
        let mut trusted_only = completion_values(&users[heard.len()..]);
        trusted_only.sort_unstable();
        let mut expected = [
            fixture.trusted_identity.as_str(),
            fixture.own_identity.as_str(),
        ];
        expected.sort_unstable();
        assert_eq!(
            trusted_only, expected,
            "then the trusted users no peer row names, each once: {users:?}"
        );
        assert!(
            !users
                .iter()
                .any(|(value, _)| *value == fixture.blocked_identity),
            "a blocked user is not offered: {users:?}"
        );

        assert_eq!(
            completion_values(&fixture.complete(&["people", "name", &fixture.heard_identity, ""])),
            ["--clear"],
            "after the user comes the flag that clears their name"
        );

        fixture.stop().await;
    }

    /// `.mesh session` offers its one command; `.mesh session name` offers sessions only:
    /// your own by name, then the heard sessions `access ask` offers, and never a user.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_session_name_offers_own_then_heard_sessions_then_clear() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-session-name").await;
        fixture.started.runtime.rename_session("probe");

        assert_eq!(
            completion_values(&fixture.complete(&["session", ""])),
            ["name "]
        );
        let sessions = fixture.complete(&["session", "name", ""]);
        let runtime = &fixture.started.runtime;
        let own = runtime.own_sessions();
        let own_dest = runtime.current_destination_hash();
        assert_eq!(own.len(), 1, "{own:?}");
        assert_eq!(own[&own_dest], "probe");
        assert_eq!(
            sessions[0],
            (
                "probe".to_string(),
                Some(format!("you / probe . {}", short(&own_dest)))
            ),
            "your own session first, by its name: {sessions:?}"
        );
        let heard: Vec<(String, Option<String>)> = fixture
            .complete(&["access", "ask", ""])
            .into_iter()
            .filter(|(value, _)| !value.starts_with("--"))
            .collect();
        assert!(!heard.is_empty());
        assert_eq!(sessions[1..], heard[..], "then the heard sessions");
        for identity in [&fixture.trusted_peer_identity, &fixture.heard_identity] {
            assert!(
                !sessions.iter().any(|(value, _)| value == identity),
                "no user is offered: {sessions:?}"
            );
        }

        assert_eq!(
            completion_values(&fixture.complete(&[
                "session",
                "name",
                &fixture.heard_destination,
                ""
            ])),
            ["--clear"]
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_untrust_offers_the_destination_records_heard_or_not() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-untrust").await;

        let untrust = fixture.complete(&["access", "revoke", "session", ""]);
        assert_eq!(
            completion_values(&fixture.complete(&["access", "forget", ""])),
            ["user "],
            "`forget` takes no session, so it offers the user word alone"
        );
        assert_eq!(
            completion_values(&untrust),
            [fixture.trusted_destination.as_str()],
            "the destination-tier records"
        );
        assert!(
            fixture
                .complete(&["access", "revoke", "--dry-run", ""])
                .is_empty(),
            "the reach word leads, so a leading `--dry-run` completes nothing"
        );
        let description = completion_description(&untrust, &fixture.trusted_destination);
        assert_eq!(
            description,
            format!(
                "{} / Bea Lab . {} . trusted . heard 1m ago",
                short(&fixture.trusted_peer_identity),
                short(&fixture.trusted_destination)
            ),
            "the same row `trust` and `info` show for the instance"
        );
        assert!(
            !untrust
                .iter()
                .any(|(value, _)| *value == fixture.heard_destination),
            "a heard peer without a trust record has nothing to untrust"
        );
        assert!(
            !untrust
                .iter()
                .any(|(value, _)| *value == fixture.refused_destination),
            "a blocked instance leaves `untrust` nothing to do; `unblock` lifts the block"
        );
        assert!(
            fixture
                .complete(&["access", "trust", "session", ""])
                .iter()
                .any(|(value, _)| *value == fixture.refused_destination),
            "the blocked instance is still heard, so `trust` offers it"
        );
        assert!(
            !untrust
                .iter()
                .any(|(value, _)| *value == fixture.trusted_identity),
            "identity-tier records belong behind `user`"
        );

        // Once the peer table has aged every row out, the record is still there to
        // untrust and the row says it has not been heard from.
        let swept = fixture
            .started
            .runtime
            .peers()
            .sweep(SystemTime::now() + crate::mesh::PEER_TTL + Duration::from_secs(60));
        assert_eq!(swept.len(), 5, "{swept:?}");
        let unheard = fixture.complete(&["access", "revoke", "session", ""]);
        assert_eq!(
            completion_values(&unheard),
            [fixture.trusted_destination.as_str()]
        );
        assert_eq!(
            completion_description(&unheard, &fixture.trusted_destination),
            format!(
                "{} / Bea Lab . {} . trusted . heard never",
                short(&fixture.trusted_peer_identity),
                short(&fixture.trusted_destination)
            ),
            "`heard never` for a record no cache has heard from"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_untrust_identity_offers_trusted_identities_only() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-untrust-id").await;

        let identities = fixture.complete(&["access", "revoke", "user", ""]);
        let forget = fixture.complete(&["access", "forget", "user", ""]);
        // `forget user` takes every identity-tier record: Bea's binding-only entry
        // (her destination's grant recorded her identity without all-destinations), the
        // identity trusted outright, Eve's, whose only instance the block took, and the
        // node's own.
        let identity_rows = forget.len() - 1;
        let mut every_identity = completion_values(&forget[..identity_rows]);
        every_identity.sort_unstable();
        let mut all_records = [
            fixture.trusted_peer_identity.as_str(),
            fixture.trusted_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
            fixture.own_identity.as_str(),
        ];
        all_records.sort_unstable();
        assert_eq!(
            every_identity, all_records,
            "`forget user` offers every identity-tier record first"
        );
        assert_eq!(
            completion_values(&forget[identity_rows..]),
            [fixture.blocked_identity.as_str()],
            "then the blocked identities, which `forget` erases too"
        );
        assert!(
            completion_description(&forget, &fixture.blocked_identity).starts_with("blocked . "),
            "{forget:?}"
        );
        // `revoke user` withdraws a grant and every trusted session of the user, so it
        // offers the records that hold either; Bea's binding-only entry is offered for
        // her trusted instance.
        let mut values = completion_values(&identities);
        values.sort_unstable();
        let unlabelled = [
            fixture.trusted_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
        ];
        let mut expected = [
            unlabelled.as_slice(),
            &[
                fixture.own_identity.as_str(),
                fixture.trusted_peer_identity.as_str(),
            ],
        ]
        .concat();
        expected.sort_unstable();
        assert_eq!(
            values, expected,
            "the granting identities and the one with a trusted session, nothing else"
        );
        let revoked = fixture
            .started
            .runtime
            .trust()
            .untrust_identity(
                fixture.ctx.app.mesh.as_ref(),
                &fixture.trusted_peer_identity,
                true,
            )
            .unwrap();
        assert_eq!(
            revoked.removed,
            std::slice::from_ref(&fixture.trusted_destination),
            "a binding-only identity whose instance stands has that session to take back"
        );
        for identity in unlabelled {
            let description = completion_description(&identities, identity);
            assert!(
                description.starts_with(&format!(
                    "{} . {} . trusted ",
                    short(identity),
                    short(identity)
                )),
                "an unlabelled identity record falls back to its short hash twice: {description}"
            );
        }
        let own = completion_description(&identities, &fixture.own_identity);
        assert!(
            own.starts_with(&format!(
                "this node . {} . trusted ",
                short(&fixture.own_identity)
            )),
            "the node's own grant carries the label its start gave it: {own}"
        );
        assert!(
            !identities
                .iter()
                .any(|(value, _)| *value == fixture.trusted_destination),
            "a destination hash is never an identity record"
        );
        assert!(
            !identities
                .iter()
                .any(|(value, _)| *value == fixture.heard_identity),
            "a heard identity without a trust record has nothing to untrust"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_block_offers_heard_destinations_minus_blocked_and_identities_behind_the_flag()
     {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-block").await;

        let destinations = fixture.complete(&["access", "block", "session", ""]);
        assert_eq!(
            completion_values(&destinations),
            [
                fixture.trusted_destination.as_str(),
                fixture.heard_destination.as_str(),
                fixture.legacy_destination.as_str(),
                fixture.legacy_knock.destination_hash.as_str(),
                fixture.provable_knock.destination_hash.as_str(),
            ],
            "named rows before nameless ones, each group in the caches' order, less the blocked instance and the blocked identity's; a knocker's announced name is not a name"
        );
        assert!(
            !destinations
                .iter()
                .any(|(value, _)| *value == fixture.refused_destination),
            "an instance already blocked leaves `block` nothing to do"
        );
        assert!(
            !destinations
                .iter()
                .any(|(value, _)| *value == fixture.blocked_destination),
            "a blocked identity's instance is already silenced, so `block` has nothing to do for it"
        );
        assert!(
            !destinations
                .iter()
                .any(|(value, _)| *value == fixture.blocked_knock.destination_hash),
            "a knock from a blocked identity is dropped the same way"
        );
        assert_eq!(
            completion_description(&destinations, &fixture.legacy_knock.destination_hash),
            format!(
                "{} / {} . {} . untrusted . heard 4m ago",
                short(&fixture.legacy_knock.identity_hash),
                short(&fixture.legacy_knock.destination_hash),
                short(&fixture.legacy_knock.destination_hash)
            ),
            "a knocker without a name is named by both short hashes, and one without an intro ends at the age"
        );

        fixture
            .started
            .runtime
            .trust()
            .set_person_alias(&fixture.trusted_peer_identity, Some("Bea"), &[])
            .unwrap();
        let block = fixture.complete(&["access", "block", "user", ""]);
        let hash = |identity: &str| Some(short(identity).to_string());
        assert_eq!(
            block,
            [
                (
                    fixture.legacy_knock.identity_hash.clone(),
                    Some(short(&fixture.legacy_knock.identity_hash).to_string())
                ),
                (
                    fixture.provable_knock.identity_hash.clone(),
                    hash(&fixture.provable_knock.identity_hash)
                ),
                (
                    fixture.trusted_peer_identity.clone(),
                    Some("Bea".to_string())
                ),
                (
                    fixture.heard_identity.clone(),
                    hash(&fixture.heard_identity)
                ),
                (
                    fixture.refused_peer_identity.clone(),
                    hash(&fixture.refused_peer_identity)
                ),
                (
                    fixture.legacy_identity.clone(),
                    hash(&fixture.legacy_identity)
                ),
            ],
            "knockers newest first, then heard peers newest first, each as the people view names its user, else by short hash; an announced name names nobody"
        );
        assert!(
            !block
                .iter()
                .any(|(value, _)| *value == fixture.blocked_identity),
            "an identity already blocked leaves `block` nothing to do"
        );
        let info = fixture.complete(&["people", "info", ""]);
        for value in [
            &fixture.blocked_destination,
            &fixture.blocked_knock.destination_hash,
        ] {
            assert!(
                info.iter().any(|(offered, _)| offered == value),
                "the blocked identity's instance and knock are still cached; the `block` filter keeps them out: {info:?}"
            );
        }

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_unblock_offers_blocked_destinations_and_identities_behind_the_flag()
    {
        use crate::mesh::hex_lower;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-unblock").await;
        // A deny on a hash no cache has seen: the list keeps it without an identity.
        let unheard = hex_lower(&[0xe1; 16]);
        fixture
            .started
            .runtime
            .trust()
            .deny_destination(
                fixture.ctx.app.mesh.as_ref(),
                &unheard,
                None,
                SystemTime::now(),
                false,
            )
            .unwrap();

        let destinations = fixture.complete(&["access", "unblock", "session", ""]);
        assert_eq!(
            completion_values(&destinations),
            [fixture.refused_destination.as_str(), unheard.as_str()],
            "the blocked destinations, heard ones first"
        );
        assert_eq!(
            completion_description(&destinations, &fixture.refused_destination),
            format!(
                "{} / {1} . {1} . blocked (session) . heard 4m ago",
                short(&fixture.refused_peer_identity),
                short(&fixture.refused_destination)
            )
        );
        assert_eq!(
            completion_description(&destinations, &unheard),
            format!(
                "unnamed / {} . {} . blocked (session) . heard never",
                short(&unheard),
                short(&unheard)
            ),
            "with no identity to name it by, the user reads `unnamed` and the session its short hash"
        );

        let unblock = fixture.complete(&["access", "unblock", "user", ""]);
        assert_eq!(
            completion_values(&unblock),
            [fixture.blocked_identity.as_str()],
            "the block list alone"
        );
        let description = completion_description(&unblock, &fixture.blocked_identity);
        assert!(
            description.starts_with("blocked . "),
            "described by its standing and since when: {description}"
        );
        assert!(
            !unblock
                .iter()
                .any(|(value, _)| *value == fixture.trusted_identity),
            "a trusted identity is not blocked"
        );

        fixture.stop().await;
    }

    /// The steering verbs complete their `user` or `session` word, then their flag; `revoke
    /// user` offers only the users holding a grant and `include session` only the session
    /// addresses kept out of steering.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_steering_offers_its_words_grantees_and_exclusions() {
        let _guard = HelperConfigDirGuard::new();
        let mut fixture = seed_mesh_completion_fixture("rc-mesh-complete-steering").await;
        let values = |args: &[&str]| -> Vec<String> {
            fixture
                .complete(args)
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        assert_eq!(
            values(&["steering", ""]),
            [
                "grant ",
                "revoke ",
                "exclude ",
                "include ",
                "list ",
                "log ",
                "on ",
                "off ",
                "autonomous "
            ]
        );
        assert_eq!(values(&["steering", "grant", ""]), ["user "]);
        assert_eq!(values(&["steering", "revoke", ""]), ["user "]);
        assert_eq!(values(&["steering", "exclude", ""]), ["session "]);
        assert_eq!(values(&["steering", "include", ""]), ["session "]);
        assert_eq!(values(&["steering", "autonomous", ""]), ["on", "off"]);
        assert!(values(&["steering", "on", ""]).is_empty());
        assert!(values(&["steering", "off", ""]).is_empty());
        assert_eq!(
            values(&["steering", "grant", "user", "x", ""]),
            ["--max-per-hour "]
        );
        assert_eq!(
            values(&["steering", "exclude", "session", "x", ""]),
            ["--this-session"]
        );
        assert!(values(&["steering", "grant", "user", ""]).contains(&fixture.trusted_identity));
        assert!(values(&["steering", "revoke", "user", ""]).is_empty());
        assert!(values(&["steering", "include", "session", ""]).is_empty());

        let trust = fixture.started.runtime.trust();
        trust
            .grant_steering(&fixture.trusted_peer_identity, None, SystemTime::now())
            .unwrap();
        assert!(
            trust
                .exclude_destination(&fixture.trusted_peer_identity, &fixture.trusted_destination)
                .unwrap()
        );

        assert_eq!(
            values(&["steering", "revoke", "user", ""]),
            std::slice::from_ref(&fixture.trusted_peer_identity)
        );
        assert_eq!(
            values(&["steering", "include", "session", ""]),
            std::slice::from_ref(&fixture.trusted_destination)
        );

        let heard = fixture.heard_destination.clone();
        fixture.ctx.session = Some(crate::config::Session::default());
        assert!(
            fixture
                .ctx
                .update_session_steering(|steering| {
                    steering.excluded.insert(heard.clone());
                })
                .unwrap()
        );
        let rows = fixture.complete(&["steering", "include", "session", ""]);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows.iter().any(|(value, description)| *value == heard
                && description
                    .as_deref()
                    .is_some_and(|text| text.ends_with(" . this session"))),
            "{rows:?}"
        );
        fixture.stop().await;
    }

    /// Across the verbs: once `block session <dest>` has refused an instance under a trusted-all
    /// identity, `untrust` stops offering that destination (its record went with the
    /// deny), `block` stops offering it too, `unblock` offers it, `trust` keeps offering
    /// it and `block user` keeps offering its identity (refused, not blocked).
    /// Lifting the deny with `trust` writes the record back, but under the trusted-all
    /// identity `untrust` would refuse it, so `block` is the verb that offers it again.
    /// All of it from the store snapshot alone.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_untrust_drops_a_blocked_instance_while_trust_and_unblock_offer_it()
    {
        use crate::mesh::trust::{Rule, TrustOptions};

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-refused").await;
        let now = SystemTime::now();
        let trust = fixture.started.runtime.trust();
        let mesh = fixture.ctx.app.mesh.as_ref();
        let dest = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();

        trust
            .trust_identity(mesh, &identity, TrustOptions::default(), now)
            .unwrap();
        trust
            .deny_destination(mesh, &dest, None, now, false)
            .unwrap();
        assert_eq!(
            trust.authorize(&identity, &dest).rule,
            Rule::DestinationDenied
        );
        assert!(trust.denied().iter().any(|record| record.hash == dest));

        let rows = fixture.complete(&["access", "revoke", "session", ""]);
        assert!(
            rows.is_empty(),
            "nothing once every destination record is blocked: {rows:?}"
        );
        let trust_rows = fixture.complete(&["access", "trust", "session", ""]);
        assert!(
            trust_rows.iter().any(|(value, _)| *value == dest),
            "`trust session <dest>` lifts the block, so the heard instance stays offered: {trust_rows:?}"
        );
        let block_rows = fixture.complete(&["access", "block", "session", ""]);
        assert!(
            !block_rows.iter().any(|(value, _)| *value == dest),
            "a blocked instance has nothing left for `block`: {block_rows:?}"
        );
        let block_identities = fixture.complete(&["access", "block", "user", ""]);
        assert!(
            block_identities.iter().any(|(value, _)| *value == identity),
            "a blocked instance's identity is not blocked, so `block user` still offers it: {block_identities:?}"
        );
        let unblock_rows = fixture.complete(&["access", "unblock", "session", ""]);
        assert!(
            unblock_rows.iter().any(|(value, _)| *value == dest),
            "the blocked instance is offered to `unblock`: {unblock_rows:?}"
        );
        assert_eq!(
            completion_description(&unblock_rows, &dest),
            format!(
                "{} / Bea Lab . {} . blocked (session) . heard 1m ago",
                short(&identity),
                short(&dest)
            ),
            "the block took the record, and the session keeps the name the people section holds for it"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["access", "unblock", "user", ""])),
            [fixture.blocked_identity.as_str()],
            "the deny is a destination rule, never an identity block"
        );
        let untrust_identities = fixture.complete(&["access", "revoke", "user", ""]);
        assert!(
            untrust_identities
                .iter()
                .any(|(value, _)| *value == identity),
            "the identity itself stays trusted and so stays untrustable: {untrust_identities:?}"
        );

        let lifted = trust
            .trust_destination(mesh, &dest, TrustOptions::default(), now)
            .unwrap();
        assert!(lifted.deny_lifted);
        assert!(!trust.denied().iter().any(|record| record.hash == dest));
        assert_eq!(
            trust.authorize(&identity, &dest).rule,
            Rule::DestinationTrusted
        );
        let rows = fixture.complete(&["access", "revoke", "session", ""]);
        assert!(
            rows.is_empty(),
            "the lifted record sits under a trusted-all identity, which `untrust` refuses: {rows:?}"
        );
        assert_eq!(
            completion_description(
                &fixture.complete(&["access", "block", "session", ""]),
                &dest
            ),
            format!(
                "{} / Bea Lab . {} . trusted . heard 1m ago",
                short(&identity),
                short(&dest)
            ),
            "`block` offers the lifted instance again, under the session name the block left in place"
        );
        assert!(
            !fixture
                .complete(&["access", "unblock", "session", ""])
                .iter()
                .any(|(value, _)| *value == dest),
            "nothing left to unblock"
        );

        fixture.stop().await;
    }

    /// Every destination row a verb offers splits on ` . ` into
    /// `[who, dest8, trust, "heard <age>"]`, a knocker's intro trailing, or
    /// `[who, dest8, trust, "heard never"]`; the verbs differ only in which of the
    /// fixture's destinations they keep. `allow --peer` and `shares --peer` follow their
    /// destination records with identity records, which have their own shape and are
    /// left out here.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_destination_rows_share_one_shape_per_verb() {
        use crate::mesh::trust::TRUST_LABELS;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-shape").await;
        let bea = fixture.trusted_destination.as_str();
        let cal = fixture.heard_destination.as_str();
        let dov = fixture.blocked_destination.as_str();
        let eve = fixture.refused_destination.as_str();
        let fay = fixture.legacy_destination.as_str();
        let kim = fixture.provable_knock.destination_hash.as_str();
        let bare = fixture.legacy_knock.destination_hash.as_str();
        let dov_knock = fixture.blocked_knock.destination_hash.as_str();
        let identities = [
            fixture.trusted_peer_identity.as_str(),
            fixture.trusted_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
            fixture.own_identity.as_str(),
        ];
        let is_hash =
            |value: &str| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit());

        for (args, kept, offers_identities) in [
            (
                &["people", "info", ""][..],
                vec![bea, cal, dov, eve, fay, dov_knock, bare, kim],
                false,
            ),
            (&["people", "status", ""], vec![bea], false),
            (&["messaging", "send", ""], vec![bea], false),
            (&["access", "ask", ""], vec![bea, cal, fay], false),
            (
                &["access", "trust", "session", ""],
                vec![bea, cal, eve, kim],
                false,
            ),
            (&["access", "revoke", "session", ""], vec![bea], false),
            (
                &["access", "block", "session", ""],
                vec![bea, cal, fay, bare, kim],
                false,
            ),
            (&["access", "unblock", "session", ""], vec![eve], false),
            (&["files", "fetch", ""], vec![bea], false),
            (&["files", "list", ""], vec![bea], false),
            (&["files", "allow", "x", "--peer", ""], vec![bea], true),
            (&["files", "list", "--peer", ""], vec![bea], true),
        ] {
            let verb = args.join(" ");
            let rows = fixture.complete(args);
            let (identity_rows, offered): (Vec<&str>, Vec<&str>) = rows
                .iter()
                .map(|(value, _)| value.as_str())
                .filter(|value| is_hash(value))
                .partition(|value| identities.contains(value));
            assert_eq!(
                !identity_rows.is_empty(),
                offers_identities,
                "`{verb}` identity records: {rows:?}"
            );
            assert_eq!(
                offered, kept,
                "`{verb}` keeps these fixture destinations, in this order: {rows:?}"
            );
            for value in offered {
                let description = completion_description(&rows, value);
                let parts: Vec<&str> = description.split(" . ").collect();
                assert!(
                    parts.len() >= 4 && !parts[0].is_empty(),
                    "`{verb}` row {description:?} does not open `who . dest8 . trust . `"
                );
                assert_eq!(parts[1], short(value), "`{verb}` row {description:?}");
                assert!(
                    TRUST_LABELS.contains(&parts[2]),
                    "`{verb}` row {description:?} has no trust label in the third slot"
                );
                match &parts[3..] {
                    ["heard never"] => {}
                    [heard] | [heard, _] => {
                        assert!(
                            heard.starts_with("heard ") && *heard != "heard never",
                            "`{verb}` row {description:?} has no `heard <age>` slot"
                        );
                    }
                    tail => panic!("`{verb}` row {description:?} ends in {tail:?}"),
                }
            }
        }

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_trust_offers_a_destination_with_four_cached_knocks_once() {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::knocks::KNOCK_RECORD_VERSION;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-four-knocks").await;
        let now = SystemTime::now();
        let destination = hex_lower(&[0xf1; 16]);
        let identity = hex_lower(&[0xf2; 16]);
        // The cache lists newest first, so appending oldest first puts the newest knock
        // at the front, where the one row takes it from.
        for (minutes, intro) in [(40, "first"), (30, "second"), (20, "third"), (10, "newest")] {
            fixture
                .started
                .runtime
                .knock_gate()
                .cache()
                .append(
                    KnockRecord {
                        version: KNOCK_RECORD_VERSION,
                        received_at: Rfc3339::at(now - Duration::from_secs(minutes * 60)),
                        identity_hash: identity.clone(),
                        destination_hash: destination.clone(),
                        name_hash: hex_lower(&[0xf3; 10]),
                        display_name: Some("Quin".to_string()),
                        intro: Some(intro.to_string()),
                        hops: 2,
                    },
                    now,
                )
                .unwrap();
        }

        let row = format!(
            "{} / {1} . {1} . untrusted . heard 10m ago . newest",
            short(&identity),
            short(&destination)
        );
        for path in [
            &["access", "trust", "session", ""][..],
            &["people", "info", ""],
            &["access", "block", "session", ""],
        ] {
            let verb = path[1];
            let rows = fixture.complete(path);
            assert_eq!(
                rows.iter()
                    .filter(|(value, _)| *value == destination)
                    .count(),
                1,
                "`{verb}` lists the destination once for its four knocks: {rows:?}"
            );
            assert_eq!(
                completion_description(&rows, &destination),
                row,
                "`{verb}` reads the newest knock's age and intro"
            );
        }

        fixture.stop().await;
    }

    /// A knock-only destination is proven from its newest knock alone, which is the one
    /// the verb reads: with that knock recorded without its name hash, `trust` refuses it
    /// however many older knocks carry one, so it is not offered; `info` and `block`
    /// still list it once.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_trust_drops_a_knocker_whose_newest_knock_lacks_its_name_hash() {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::knocks::KNOCK_RECORD_VERSION;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-newest-knock").await;
        let now = SystemTime::now();
        let destination = hex_lower(&[0xf4; 16]);
        let identity = hex_lower(&[0xf5; 16]);
        for (minutes, name_hash) in [
            (30, hex_lower(&[0xf6; 10])),
            (20, hex_lower(&[0xf6; 10])),
            (10, String::new()),
        ] {
            fixture
                .started
                .runtime
                .knock_gate()
                .cache()
                .append(
                    KnockRecord {
                        version: KNOCK_RECORD_VERSION,
                        received_at: Rfc3339::at(now - Duration::from_secs(minutes * 60)),
                        identity_hash: identity.clone(),
                        destination_hash: destination.clone(),
                        name_hash,
                        display_name: Some("Rae".to_string()),
                        intro: None,
                        hops: 2,
                    },
                    now,
                )
                .unwrap();
        }

        let trust = fixture.complete(&["access", "trust", "session", ""]);
        assert!(
            !trust.iter().any(|(value, _)| *value == destination),
            "the newest knock is the one `trust` reads, and it proves nothing: {trust:?}"
        );
        for path in [
            &["people", "info", ""][..],
            &["access", "block", "session", ""],
        ] {
            let verb = path[1];
            let rows = fixture.complete(path);
            assert_eq!(
                rows.iter()
                    .filter(|(value, _)| *value == destination)
                    .count(),
                1,
                "`{verb}` lists the destination once: {rows:?}"
            );
            assert_eq!(
                completion_description(&rows, &destination),
                format!(
                    "{} / {1} . {1} . untrusted . heard 10m ago",
                    short(&identity),
                    short(&destination)
                ),
                "`{verb}` reads the newest knock"
            );
        }

        fixture.stop().await;
    }

    /// `knock` and the sending verbs keep peer-table rows only, so they never open the
    /// knock cache: with the cache unreadable they still complete the peer table without
    /// the debug line `info` logs on reading it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_knock_and_message_never_read_the_knock_cache() {
        install_log_collector();
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-no-knock-read").await;
        let unreadable_reports = || {
            debug_snapshot()
                .iter()
                .filter(|line| line.starts_with("knock cache unreadable while completing `.mesh`"))
                .count()
        };
        let path = fixture
            .started
            .runtime
            .knock_gate()
            .cache()
            .path()
            .to_path_buf();
        fs::write(&path, "{this is not a knock record\n").unwrap();
        let reports_before = unreadable_reports();

        assert_eq!(
            completion_values(&fixture.complete(&["access", "ask", ""])),
            [
                fixture.trusted_destination.as_str(),
                fixture.heard_destination.as_str(),
                fixture.legacy_destination.as_str(),
                "--yes",
                "--intro ",
            ],
            "`knock` completes the peer table with the knock cache unreadable"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["messaging", "send", ""])),
            [fixture.trusted_destination.as_str(), "--yes"],
            "`message` completes the trusted peers with the knock cache unreadable"
        );
        assert_eq!(
            unreadable_reports(),
            reports_before,
            "neither verb opened the knock cache"
        );

        assert_eq!(
            completion_values(&fixture.complete(&["people", "info", ""])),
            [
                fixture.trusted_destination.as_str(),
                fixture.heard_destination.as_str(),
                fixture.blocked_destination.as_str(),
                fixture.refused_destination.as_str(),
                fixture.legacy_destination.as_str(),
            ],
            "`info` still completes the peer table, the knockers lost with the cache"
        );
        assert_eq!(
            unreadable_reports(),
            reports_before + 1,
            "`info` read the cache and reported it unreadable"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_block_offers_the_identity_covered_instance_untrust_does_not() {
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-covered").await;
        // Cal's identity is trusted for all its destinations, so his instance is covered
        // without a record of its own: `block` takes it and `untrust` has nothing to remove.
        fixture
            .started
            .runtime
            .trust()
            .trust_identity(
                fixture.ctx.app.mesh.as_ref(),
                &fixture.heard_identity,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();

        let block = fixture.complete(&["access", "block", "session", ""]);
        assert_eq!(
            completion_description(&block, &fixture.heard_destination),
            format!(
                "{} / {1} . {1} . trusted . heard 2m ago",
                short(&fixture.heard_identity),
                short(&fixture.heard_destination)
            ),
            "the identity-covered instance reads trusted"
        );
        let untrust = fixture.complete(&["access", "revoke", "session", ""]);
        assert!(
            !untrust
                .iter()
                .any(|(value, _)| *value == fixture.heard_destination),
            "an identity-covered instance has no record for `untrust` to remove: {untrust:?}"
        );
        assert!(
            fixture
                .complete(&["access", "revoke", "user", ""])
                .iter()
                .any(|(value, _)| *value == fixture.heard_identity),
            "the grant that covers it is the identity's, which `revoke user` takes"
        );

        fixture.stop().await;
    }

    /// Bea's instance holds a record of its own and then her identity is trusted for all
    /// destinations: `revoke session <destination>` refuses the record, since removing it would
    /// change nothing, so it is not offered; `block` still takes the instance and
    /// `revoke user` offers the grant.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_untrust_drops_a_record_under_an_all_destinations_grant() {
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-record-under-grant").await;
        fixture
            .started
            .runtime
            .trust()
            .trust_identity(
                fixture.ctx.app.mesh.as_ref(),
                &fixture.trusted_peer_identity,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();

        let untrust = fixture.complete(&["access", "revoke", "session", ""]);
        assert!(
            !untrust
                .iter()
                .any(|(value, _)| *value == fixture.trusted_destination),
            "`untrust` refuses a record whose identity is trusted fully: {untrust:?}"
        );
        assert_eq!(
            completion_description(
                &fixture.complete(&["access", "block", "session", ""]),
                &fixture.trusted_destination
            ),
            format!(
                "{} / Bea Lab . {} . trusted . heard 1m ago",
                short(&fixture.trusted_peer_identity),
                short(&fixture.trusted_destination)
            ),
            "`block` is the verb that stops serving the one instance, and shows the record"
        );
        assert!(
            fixture
                .complete(&["access", "revoke", "user", ""])
                .iter()
                .any(|(value, _)| *value == fixture.trusted_peer_identity),
            "the grant is the identity's, which `revoke user` withdraws"
        );

        fixture.stop().await;
    }

    /// Forgetting an identity forgets the blocks on its instances: block the instance,
    /// then forget the identity, and no deny row is left for `unblock` to offer or for
    /// `trust` to lift; the instance is merely heard, and `forget user` stops
    /// offering an identity the list holds nothing of.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_forget_identity_sweeps_the_denies_of_its_instances() {
        use crate::mesh::trust::{Rule, Tier, TrustOptions};

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-sweep-deny").await;
        let now = SystemTime::now();
        let trust = fixture.started.runtime.trust();
        let mesh = fixture.ctx.app.mesh.as_ref();
        let dest = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();

        trust
            .trust_identity(mesh, &identity, TrustOptions::default(), now)
            .unwrap();
        trust
            .deny_destination(mesh, &dest, None, now, false)
            .unwrap();
        let forget_identities = fixture.complete(&["access", "forget", "user", ""]);
        assert!(
            forget_identities
                .iter()
                .any(|(value, _)| *value == identity),
            "a trusted identity is offered to `forget user`: {forget_identities:?}"
        );
        assert!(
            forget_identities
                .iter()
                .any(|(value, _)| *value == fixture.blocked_identity),
            "so is a blocked one: {forget_identities:?}"
        );

        let forgotten = trust.forget_identity(mesh, &identity, false).unwrap();
        assert_eq!(forgotten.denies, std::slice::from_ref(&dest));
        assert!(
            !trust.denied().iter().any(|record| record.hash == dest),
            "the deny goes with the identity it was held against"
        );
        assert_eq!(trust.authorize(&identity, &dest).rule, Rule::DefaultClosed);
        assert!(
            !trust
                .records()
                .iter()
                .any(|record| record.hash == identity || record.hash == dest),
            "neither record survives"
        );
        assert!(
            trust
                .records()
                .iter()
                .any(|record| record.tier == Tier::Destination && record.denied),
            "the other blocked instance keeps its deny"
        );

        let rows = fixture.complete(&["access", "revoke", "session", ""]);
        assert!(
            rows.is_empty(),
            "a forgotten instance is not a trusted destination, got {rows:?}"
        );
        for verb in ["revoke", "forget"] {
            let identities = fixture.complete(&["access", verb, "user", ""]);
            assert!(
                !identities.iter().any(|(value, _)| *value == identity),
                "{verb} user: a forgotten identity is a stranger, got {identities:?}"
            );
        }
        assert!(
            !fixture
                .complete(&["access", "unblock", "session", ""])
                .iter()
                .any(|(value, _)| *value == dest),
            "no deny is left to unblock"
        );
        let trust_rows = fixture.complete(&["access", "trust", "session", ""]);
        assert!(
            trust_rows.iter().any(|(value, _)| *value == dest),
            "the instance is still heard, so `trust` offers it: {trust_rows:?}"
        );
        let relisted = trust
            .trust_destination(mesh, &dest, TrustOptions::default(), now)
            .unwrap();
        assert!(!relisted.deny_lifted, "there was no deny left to lift");

        fixture.stop().await;
    }

    /// Completion from the cache and with real entries: a peer heard on the mesh is
    /// offered for `info` and `knock` with its name in the description, and for `status`
    /// and `message` once it is trusted; an escalated question and one this node asked
    /// are offered for `answer`, inbound first, each described as `<id8> . <name>
    /// (<dest8>) . <age> . "<question>"`, the question cut on a word with `...` past 60
    /// characters. No network call is involved.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_offers_heard_peers_and_open_questions_from_the_cache() {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::pending::{
            CorrelationKind, InboundKind, InboundRecord, PENDING_RECORD_VERSION, PendingRecord,
            PendingState, SentBy,
        };
        use crate::mesh::test_support::{PeerSighting, derived_sighting};
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let started = crate::mesh::test_support::started_runtime("rc-mesh-complete-2").await;
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| app.mesh.enabled = true);
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let now = SystemTime::now();

        let ann = PeerSighting {
            ..derived_sighting("rc-mesh-complete-2-ann", Some("Ann"))
        };
        let heard = ann.destination_hash.clone();
        let ann_identity = ann.identity_hash.clone();
        started.runtime.peers().observe(ann, now);
        for (group, verb) in [("people", "status"), ("messaging", "send")] {
            assert_eq!(
                crate::testing::completion_pairs(ctx.repl_complete(
                    ".mesh",
                    &[group, verb, ""],
                    ""
                ))
                .iter()
                .filter(|(value, _)| *value == heard)
                .count(),
                0,
                "`{verb}` refuses a peer the list does not allow, so it is not offered"
            );
        }
        started
            .runtime
            .trust()
            .trust_destination(ctx.app.mesh.as_ref(), &heard, TrustOptions::default(), now)
            .unwrap();
        for (group, verb) in [
            ("people", "info"),
            ("people", "status"),
            ("messaging", "send"),
            ("access", "ask"),
        ] {
            let offered = crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &[group, verb, ""],
                "",
            ));
            let peer = offered
                .iter()
                .find(|(value, _)| *value == heard)
                .unwrap_or_else(|| panic!("{verb} offers the heard peer, got {offered:?}"));
            let description = peer.1.as_deref().unwrap();
            assert!(
                description.starts_with(&format!(
                    "{} / {1} . {1} . trusted . heard ",
                    short(&ann_identity),
                    short(&heard)
                )),
                "{verb}: the one row shape, whatever the verb: {description}"
            );
        }
        let after_flag: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["messaging", "send", "--yes", ""],
            "",
        ))
        .into_iter()
        .map(|(value, _)| value)
        .collect();
        assert_eq!(
            after_flag,
            [heard.as_str()],
            "message --yes offers peers alone"
        );
        // A prefix narrows the offer: the heard destination stays, the fixed word goes.
        let narrowed = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["people", "status", &heard[..4]],
            &heard[..4],
        ));
        assert!(
            narrowed.iter().any(|(value, _)| *value == heard),
            "{narrowed:?}"
        );
        assert!(
            !narrowed.iter().any(|(value, _)| value == "clear"),
            "{narrowed:?}"
        );

        ctx.app
            .mesh
            .correlations()
            .open(PendingRecord {
                version: PENDING_RECORD_VERSION,
                id: "q1".to_string(),
                peer_destination: heard.clone(),
                peer_identity: hex_lower(&[0xab; 16]),
                thread: "q1".to_string(),
                question: "what now?".to_string(),
                sent_at: Rfc3339::at(now),
                timeout_at: Rfc3339::at(now + std::time::Duration::from_secs(600)),
                state: PendingState::Open,
                reply: None,
                kind: CorrelationKind::Ask,
                profile: None,
                sent_by: SentBy::Human,
            })
            .unwrap();
        ctx.app
            .mesh
            .inbound_store()
            .expect("install attaches an inbound store")
            .upsert(
                InboundRecord {
                    id: "p1".to_string(),
                    peer_destination: hex_lower(&[0x12; 16]),
                    peer_identity: hex_lower(&[0xef; 16]),
                    thread: "p1".to_string(),
                    question: "may I read the plan?".to_string(),
                    received_at: Rfc3339::at(now),
                    ..InboundRecord::fixture()
                },
                now,
            )
            .unwrap();
        let mut answers = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "answer", ""],
            "",
        ));
        let follow_ups = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["messaging", "follow-up", ""],
            "",
        ));
        assert_eq!(follow_ups.len(), 1, "only this node's own: {follow_ups:?}");
        answers.extend(follow_ups);
        let ids: Vec<&str> = answers.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            ["p1", "q1"],
            "escalated questions under envoy answer, this node's own under follow-up"
        );
        let asker8 = &hex_lower(&[0x12; 16])[..8];
        let describe = |id: &str| -> String {
            answers
                .iter()
                .find(|(value, _)| value == id)
                .and_then(|(_, description)| description.clone())
                .unwrap_or_else(|| panic!("{id} is offered with a description, got {answers:?}"))
        };
        let p1 = describe("p1");
        let parts: Vec<&str> = p1.split(" . ").collect();
        assert_eq!(parts.len(), 4, "{p1}");
        assert_eq!(parts[0], "p1", "{p1}");
        assert_eq!(
            parts[1],
            format!("efefefef / {asker8} ({asker8})"),
            "an unheard asker is named by its short hashes: {p1}"
        );
        assert!(parts[2].ends_with("s ago"), "a relative age: {p1}");
        assert_eq!(parts[3], "\"may I read the plan?\"", "{p1}");
        let q1 = describe("q1");
        assert!(
            q1.starts_with(&format!("q1 . abababab / {0} ({0}) . ", short(&heard))),
            "a heard peer is named: {q1}"
        );
        assert!(q1.ends_with(" . \"what now?\""), "{q1}");

        // A long question is cut on a word and marked; the cut sits inside the quotes.
        let long = "please rename the branch before you merge it, the current name clashes with the release train";
        assert!(long.chars().count() > 60);
        ctx.app
            .mesh
            .inbound_store()
            .unwrap()
            .upsert(
                InboundRecord {
                    id: "p3".to_string(),
                    peer_destination: hex_lower(&[0x15; 16]),
                    peer_identity: hex_lower(&[0xec; 16]),
                    thread: "p3".to_string(),
                    question: long.to_string(),
                    received_at: Rfc3339::at(now),
                    ..InboundRecord::fixture()
                },
                now,
            )
            .unwrap();
        let answers = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "answer", ""],
            "",
        ));
        let p3 = answers
            .iter()
            .find(|(id, _)| id == "p3")
            .and_then(|(_, description)| description.clone())
            .unwrap_or_else(|| panic!("p3 is offered with a description, got {answers:?}"));
        assert!(
            p3.ends_with(" . \"please rename the branch before you merge it, the current...\""),
            "{p3}"
        );

        ctx.app
            .mesh
            .inbound_store()
            .unwrap()
            .upsert(
                InboundRecord {
                    id: "p2".to_string(),
                    peer_destination: hex_lower(&[0x13; 16]),
                    peer_identity: hex_lower(&[0xee; 16]),
                    thread: "p2".to_string(),
                    question: "line one\nline two\x1b[31m\x07 tail".to_string(),
                    received_at: Rfc3339::at(now),
                    ..InboundRecord::fixture()
                },
                now,
            )
            .unwrap();
        let answers = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "answer", ""],
            "",
        ));
        let description = answers
            .iter()
            .find(|(id, _)| id == "p2")
            .and_then(|(_, description)| description.clone())
            .unwrap_or_else(|| panic!("p2 is offered with a description, got {answers:?}"));
        assert!(
            !description.chars().any(char::is_control),
            "the description is one clean line: {description:?}"
        );
        assert!(description.starts_with("p2 . "), "{description:?}");
        assert!(description.contains(" . \"line one"), "{description:?}");
        assert!(description.ends_with("tail\""), "{description:?}");

        ctx.app
            .mesh
            .inbound_store()
            .unwrap()
            .upsert(
                InboundRecord {
                    id: "acc-1".to_string(),
                    peer_destination: hex_lower(&[0x14; 16]),
                    peer_identity: hex_lower(&[0xed; 16]),
                    thread: "acc-1".to_string(),
                    question: String::new(),
                    received_at: Rfc3339::at(now),
                    kind: InboundKind::Access,
                    paths: vec!["src/x.rs".to_string()],
                    ..InboundRecord::fixture()
                },
                now,
            )
            .unwrap();
        let ids: Vec<String> = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "answer", ""],
            "",
        ))
        .into_iter()
        .map(|(id, _)| id)
        .collect();
        assert!(ids.contains(&"p1".to_string()), "{ids:?}");
        assert!(
            !ids.contains(&"acc-1".to_string()),
            "an access request is decided, not answered: {ids:?}"
        );

        // `.mesh envoy dismiss <TAB>` offers the questions peers escalated and `--all`:
        // not this node's own question (only the peer's reply closes it), not the access
        // request (`grant`/`refuse` decide it), each row the shape the answer row has.
        let dismissals = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "dismiss", ""],
            "",
        ));
        let (all, dismissals): (Vec<_>, Vec<_>) =
            dismissals.into_iter().partition(|(id, _)| id == "--all");
        assert_eq!(all, [("--all".to_string(), None)]);
        let mut offered: Vec<&str> = dismissals.iter().map(|(id, _)| id.as_str()).collect();
        offered.sort_unstable();
        assert_eq!(offered, ["p1", "p2", "p3"], "{dismissals:?}");
        let answers = crate::testing::completion_pairs(ctx.repl_complete(
            ".mesh",
            &["envoy", "answer", ""],
            "",
        ));
        for (id, description) in &dismissals {
            let twin = answers
                .iter()
                .find(|(answer_id, _)| answer_id == id)
                .map(|(_, description)| description.clone())
                .unwrap_or_else(|| panic!("{id} is also an answer row: {answers:?}"));
            assert_eq!(description, &twin, "one row shape for both verbs: {id}");
        }
        let flags = |args: &[&str]| -> Vec<String> {
            crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""))
                .into_iter()
                .map(|(value, _)| value)
                .collect()
        };
        assert_eq!(
            flags(&["envoy", "dismiss", "p1", ""]),
            ["--silent"],
            "no id after the id, only the flag that goes with it"
        );
        assert_eq!(
            flags(&["envoy", "dismiss", "--all", ""]),
            ["--silent", "--yes", "--dry-run"],
            "no id after --all, only the flags that go with it"
        );
        assert_eq!(
            flags(&["envoy", "dismiss", "--all", "--dry-run", ""]),
            ["--silent"]
        );

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// Completion judges a row's expiry and age by the clock its caller hands it, the
    /// same instant the verb then decides under, never a second sample of its own: a
    /// store of rows filed in the distant past, read under a clock of that time, offers
    /// the question whose week has not run out under that clock and hides the one whose
    /// has, and the age in the description is measured from that clock too; the access
    /// request is offered to `grant` under the same rule. No network call is involved.
    #[test]
    #[serial]
    fn mesh_completion_judges_expiry_and_age_by_the_callers_clock() {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;
        use crate::mesh::pending::{InboundKind, InboundRecord, InboundStore, PENDING_TTL};
        use std::time::Duration;

        let _guard = HelperConfigDirGuard::new();
        let tmp = crate::mesh::test_support::TempDir::new("rc-mesh-complete-callers-clock");
        let ctx = create_test_ctx();
        let store = Arc::new(InboundStore::new(&tmp.path, "inst-clock"));
        ctx.app.mesh.set_inbound_store_for_tests(Arc::clone(&store));
        // A clock from 1970: every row here has long expired by the wall clock.
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let file = |id: &str, kind: InboundKind, received_at: SystemTime| {
            store
                .upsert(
                    InboundRecord {
                        id: id.to_string(),
                        peer_destination: hex_lower(&[0x12; 16]),
                        peer_identity: hex_lower(&[0xef; 16]),
                        thread: id.to_string(),
                        question: if kind == InboundKind::Question {
                            "may I?".to_string()
                        } else {
                            String::new()
                        },
                        received_at: Rfc3339::at(received_at),
                        kind,
                        paths: if kind == InboundKind::Access {
                            vec!["src/x.rs".to_string()]
                        } else {
                            Vec::new()
                        },
                        ..InboundRecord::fixture()
                    },
                    received_at,
                )
                .unwrap();
        };
        file(
            "young",
            InboundKind::Question,
            then - Duration::from_secs(90),
        );
        file(
            "old",
            InboundKind::Question,
            then - PENDING_TTL + Duration::from_secs(3_600),
        );
        file("ask", InboundKind::Access, then - Duration::from_secs(90));

        let listed = ctx.mesh_completion_inbound("envoy answer", then);
        let mut ids: Vec<&str> = listed.iter().map(|record| record.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["ask", "old", "young"],
            "all three are live under their own clock"
        );
        let described = ctx.mesh_completion_escalated_questions("envoy answer", then);
        let young = described.iter().find(|(id, _)| id == "young").unwrap();
        assert!(
            young
                .1
                .as_deref()
                .is_some_and(|text| text.contains(" . 1m ago . ")),
            "the age is measured from the caller's clock: {described:?}"
        );
        let later = then + Duration::from_secs(2 * 3_600);
        let ids: Vec<String> = ctx
            .mesh_completion_escalated_questions("envoy answer", later)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            ids,
            ["young"],
            "two hours on, the old question's week has run out"
        );
        assert!(
            ctx.mesh_completion_inbound("files grant", SystemTime::now())
                .is_empty(),
            "under the wall clock every row is expired, so a second sample would hide them all"
        );
    }

    /// A share-root workspace published as the fixture's snapshot, so the share verbs
    /// complete against it.
    fn publish_share_root(ctx: &RequestContext, tag: &str) -> crate::mesh::test_support::TempDir {
        let tmp = crate::mesh::test_support::TempDir::new(tag);
        let mut snapshot = crate::mesh::test_support::snapshot_fixture();
        snapshot.cwd = tmp.path.clone();
        ctx.app.mesh.publish(snapshot);
        tmp
    }

    fn seed_share_files(root: &Path, files: &[&str]) {
        for relative in files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, relative).unwrap();
        }
    }

    #[cfg(unix)]
    const ALLOW_FLAGS: [&str; 6] = [
        "--peer ",
        "--force",
        "--global",
        "--workspace",
        "--yes",
        "--dry-run",
    ];

    #[cfg(unix)]
    const DENY_FLAGS: [&str; 4] = ["--global", "--workspace", "--yes", "--dry-run"];

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_offers_share_root_paths_with_dirs_slashed_and_secrets_hidden()
    {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-root");
        let outside = crate::mesh::test_support::TempDir::new("rc-mesh-complete-allow-outside");
        seed_share_files(
            &root.path,
            &[
                "README.md",
                "docs/a.md",
                ".env",
                "id_rsa",
                "k.pem",
                ".git/HEAD",
                ".coyote/config.yaml",
            ],
        );
        std::os::unix::fs::symlink(&outside.path, root.path.join("out")).unwrap();
        std::os::unix::fs::symlink(root.path.join("docs"), root.path.join("docs-link")).unwrap();

        let expected_top = ["README.md", "docs/"]
            .into_iter()
            .chain(ALLOW_FLAGS)
            .collect::<Vec<_>>();
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", ""])),
            expected_top,
            "plain files and directories, slashed, then the flags; secrets, `.git`, the \
             config dir, the symlink out of the root and the symlinked directory inside it \
             are hidden"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "docs/"])),
            ["docs/a.md"],
            "a typed directory prefix lists that directory; the flags fall to the filter"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "RE"])),
            ["README.md"],
            "a typed name prefix narrows the rows"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "deny", ""])),
            ["README.md", "docs/"]
                .into_iter()
                .chain(DENY_FLAGS)
                .collect::<Vec<_>>(),
            "deny offers the same paths with its own flags"
        );
        for typed in [
            "/etc",
            "docs\\a",
            "../x",
            "docs/../x",
            "./",
            "docs//",
            "./docs/",
        ] {
            assert!(
                fixture.ctx.mesh_completion_share_paths(typed).is_empty(),
                "{typed}: a prefix the verb refuses offers no paths"
            );
        }

        fixture.stop().await;
    }

    /// Completion is read-only: it never runs the case probe, which writes a marker file
    /// under the root and memoises a failure that turns sharing off; the verbs still do.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_never_probes_the_share_root() {
        install_log_collector();
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow-no-probe").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-no-probe-root");
        seed_share_files(&root.path, &["README.md", "docs/a.md"]);
        let serving = fixture.started.runtime.serving();
        let listing = || {
            let mut names: Vec<String> = fs::read_dir(&root.path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort_unstable();
            names
        };
        let sharing_off_warns = || {
            warn_snapshot()
                .iter()
                .filter(|line| line.starts_with("Mesh file sharing is off for this workspace"))
                .count()
        };
        let listing_before = listing();
        let warns_before = sharing_off_warns();
        assert_eq!(serving.probed_case_for(&root.path), None, "a fresh root");

        let rows = fixture.complete(&["files", "allow", ""]);
        let values = completion_values(&rows);

        assert!(
            values.starts_with(&["README.md", "docs/"]),
            "the paths are offered without a probe: {values:?}"
        );
        assert_eq!(
            serving.probed_case_for(&root.path),
            None,
            "completion left the root unprobed"
        );
        let listing_after = listing();
        assert_eq!(
            listing_after, listing_before,
            "completion added nothing to the root"
        );
        assert!(
            !listing_after
                .iter()
                .any(|name| name.starts_with(".coyote-case-probe-")),
            "{listing_after:?}"
        );
        assert_eq!(
            sharing_off_warns(),
            warns_before,
            "completion warned of nothing"
        );

        let probed = serving.case_insensitive_for(&root.path);
        assert!(probed.is_some(), "the verbs' probe still runs: {probed:?}");
        assert!(
            matches!(serving.probed_case_for(&root.path), Some(Some(_))),
            "and is memoised"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_is_bounded_to_two_hundred_entries() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow-bound").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-bound-root");
        let names: Vec<String> = (0..250).map(|n| format!("f{n:03}.txt")).collect();
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        seed_share_files(&root.path, &files);

        let rows = fixture.complete(&["files", "allow", ""]);
        let paths: Vec<&str> = completion_values(&rows)
            .into_iter()
            .filter(|value| !value.starts_with("--"))
            .collect();
        assert_eq!(paths.len(), 200, "{rows:?}");
        assert_eq!(paths, files[..200], "the first two hundred by name");

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_offers_nothing_but_flags_once_the_pattern_is_typed() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow-typed").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-typed-root");
        seed_share_files(&root.path, &["docs/a.md"]);

        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "docs/**", ""])),
            ["--peer ", "--global", "--workspace", "--yes", "--dry-run"],
            "the positional is taken, so only flags remain; a glob cannot be forced"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "docs/a.md", ""])),
            ALLOW_FLAGS,
            "one exact file keeps --force on offer"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "x", "--global", ""])),
            ["--peer ", "--force", "--yes", "--dry-run"],
            "--global is used and excludes --workspace"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "x", "--dry-run", ""])),
            ["--peer ", "--force", "--global", "--workspace"],
            "--dry-run is used and excludes --yes"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "--force", ""])),
            ["docs/", "--global", "--workspace", "--yes", "--dry-run"],
            "a flag before the positional leaves the paths on offer; --force excludes --peer"
        );
        assert_eq!(
            completion_values(&fixture.complete(&[
                "files",
                "allow",
                "--peer",
                &fixture.trusted_destination,
                ""
            ])),
            ["docs/", "--global", "--workspace", "--yes", "--dry-run"],
            "the value after --peer is not the positional; --peer excludes --force"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "x", "--force", ""])),
            ["--global", "--workspace", "--yes", "--dry-run"],
            "--force is used and excludes --peer"
        );
        assert_eq!(
            completion_values(&fixture.complete(&[
                "files",
                "allow",
                "x",
                "--peer",
                &fixture.trusted_destination,
                ""
            ])),
            ["--global", "--workspace", "--yes", "--dry-run"],
            "--peer is used and excludes --force"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_peer_offers_trusted_destinations_and_identities() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow-peer").await;
        let _root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-peer-root");

        let rows = fixture.complete(&["files", "allow", "x", "--peer", ""]);
        let values = completion_values(&rows);
        assert_eq!(
            values[0],
            fixture.trusted_destination.as_str(),
            "the trusted destination comes first: {rows:?}"
        );
        let mut identities = values[1..].to_vec();
        identities.sort_unstable();
        let mut expected = [
            fixture.trusted_peer_identity.as_str(),
            fixture.trusted_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
            fixture.own_identity.as_str(),
        ];
        expected.sort_unstable();
        assert_eq!(
            identities, expected,
            "then every trusted identity: {rows:?}"
        );
        assert_eq!(
            completion_description(&rows, &fixture.trusted_destination),
            format!(
                "{} / Bea Lab . {} . trusted . heard 1m ago",
                short(&fixture.trusted_peer_identity),
                short(&fixture.trusted_destination)
            ),
            "the destination half is the shared row"
        );
        let identity_row = completion_description(&rows, &fixture.trusted_identity);
        let identity_prefix = format!(
            "{} . {} . trusted ",
            short(&fixture.trusted_identity),
            short(&fixture.trusted_identity)
        );
        assert!(
            identity_row.starts_with(&identity_prefix) && identity_row.ends_with(" ago"),
            "the identity half still reads `<label> . <short> . trusted <since>`: {identity_row}"
        );
        assert!(
            !values.iter().any(|value| value.starts_with("--")),
            "no flags while a peer is being typed: {rows:?}"
        );
        assert_eq!(
            fixture.complete(&["files", "list", "--peer", ""]),
            rows,
            "shares --peer takes the same records"
        );
        for prior in [
            ["deny", "--peer", ""].as_slice(),
            &["unshare", "--peer", ""],
            &["allow", "x", "--force", "--peer", ""],
        ] {
            assert!(
                fixture.complete(prior).is_empty(),
                "{prior:?}: `--peer` is not a flag this verb takes here"
            );
        }

        // The share verbs resolve a peer with no trust check, so an all-destinations
        // grant over the record's identity, which makes `untrust` drop the record, leaves
        // the share verbs' offer alone.
        fixture
            .started
            .runtime
            .trust()
            .trust_identity(
                fixture.ctx.app.mesh.as_ref(),
                &fixture.trusted_peer_identity,
                crate::mesh::trust::TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        for prior in [
            ["files", "allow", "x", "--peer", ""].as_slice(),
            &["files", "list", "--peer", ""],
        ] {
            assert_eq!(
                completion_values(&fixture.complete(prior))[0],
                fixture.trusted_destination.as_str(),
                "{prior:?} still offers the record under a covering identity grant"
            );
        }
        assert!(
            !fixture
                .complete(&["access", "revoke", "session", ""])
                .iter()
                .any(|(value, _)| *value == fixture.trusted_destination),
            "`untrust` drops the same record, since the verb refuses it"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_unshare_offers_the_patterns_of_both_files_labelled_by_kind_and_layer()
     {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-unshare").await;
        let _root = publish_share_root(&fixture.ctx, "rc-mesh-complete-unshare-root");
        let (_, locations) = fixture.ctx.share_locations().unwrap();
        for (path, yaml) in [
            (
                &locations.global,
                "version: 1\nallow:\n- pattern: docs/**\ndeny:\n- pattern: docs/private/**\n",
            ),
            (
                &locations.workspace,
                "version: 1\nallow:\n- pattern: src/**\n- pattern: docs/**\noverride:\n- path: .env.example\n",
            ),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, yaml).unwrap();
        }

        let rows = fixture.complete(&["files", "unshare", ""]);
        let described = |value: &str| Some(value.to_string());
        assert_eq!(
            rows,
            [
                ("docs/**".to_string(), described("allow . global")),
                ("docs/private/**".to_string(), described("deny . global")),
                ("src/**".to_string(), described("allow . workspace")),
                (
                    ".env.example".to_string(),
                    described("override . workspace")
                ),
                ("--global".to_string(), None),
                ("--workspace".to_string(), None),
                ("--yes".to_string(), None),
                ("--dry-run".to_string(), None),
            ],
            "global entries first, a pattern both files hold once, then the flags"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "unshare", "docs/**", ""])),
            DENY_FLAGS,
            "nothing but flags once the pattern is typed"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_shares_offers_all_only_after_effective_and_a_used_flag_is_not_offered_again()
     {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-shares").await;
        let _root = publish_share_root(&fixture.ctx, "rc-mesh-complete-shares-root");

        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", ""])),
            [
                fixture.trusted_destination.as_str(),
                "--peer ",
                "--effective"
            ]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", "--effective", ""])),
            ["--peer ", "--all"]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", "--effective", "--all", ""])),
            ["--peer "]
        );
        assert_eq!(
            completion_values(&fixture.complete(&[
                "files",
                "list",
                "--peer",
                &fixture.trusted_destination,
                ""
            ])),
            ["--effective"]
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_files_list_never_takes_a_prefix_or_next_value_for_the_session() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-list-prefix").await;
        let session = fixture.trusted_destination.clone();

        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", "--prefix", "a/", ""])),
            [session.as_str(), "--peer ", "--effective"]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", "--next", "c1", ""])),
            [session.as_str(), "--peer ", "--effective"]
        );
        assert_eq!(
            completion_values(
                &fixture.complete(&["files", "list", "--prefix", "a/", &session, ""])
            ),
            ["--peer ", "--effective", "--next "]
        );
        assert_eq!(
            completion_values(
                &fixture.complete(&["files", "list", &session, "--prefix", "a/", ""])
            ),
            ["--peer ", "--effective", "--next "]
        );

        fixture.stop().await;
    }

    mod mesh_request_completion {
        use super::*;
        #[cfg(unix)]
        use crate::mesh::file_share::ListedFile;

        #[cfg(unix)]
        fn seed_listing(fixture: &MeshCompletionFixture, paths: &[&str]) {
            let runtime = fixture.ctx.app.mesh.get().unwrap();
            runtime.memory().remember_listing_for_tests(
                &fixture.trusted_destination,
                paths
                    .iter()
                    .map(|path| ListedFile {
                        path: path.to_string(),
                        size: 0,
                    })
                    .collect(),
                SystemTime::now(),
            );
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn repl_complete_mesh_request_offers_trusted_heard_destinations() {
            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-request").await;

            assert_eq!(
                completion_values(&fixture.complete(&["files", "request", ""])),
                [fixture.trusted_destination.as_str()],
                "never a heard-only peer, a blocked instance or an identity record"
            );

            fixture.stop().await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn repl_complete_mesh_request_offers_the_last_listing_then_both_flags() {
            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-request-paths").await;
            let trusted = fixture.trusted_destination.clone();

            assert_eq!(
                completion_values(&fixture.complete(&["files", "request", &trusted, ""])),
                ["--reason ", "--yes"],
                "no listing heard yet"
            );
            seed_listing(&fixture, &["docs/a.md", "README.md", "docs/a.md"]);
            assert_eq!(
                completion_values(&fixture.complete(&["files", "request", &trusted, ""])),
                ["docs/a.md", "README.md", "--reason ", "--yes"],
                "the last listing once each in its own order, then the flags"
            );

            fixture.stop().await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn repl_complete_mesh_request_does_not_offer_a_typed_path_again() {
            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-request-typed").await;
            let trusted = fixture.trusted_destination.clone();
            seed_listing(&fixture, &["docs/a.md", "README.md", "notes.md"]);

            assert_eq!(
                completion_values(&fixture.complete(&[
                    "files",
                    "request",
                    &trusted,
                    "docs/a.md",
                    ""
                ])),
                ["README.md", "notes.md", "--reason ", "--yes"]
            );
            assert_eq!(
                completion_values(&fixture.complete(&[
                    "files",
                    "request",
                    &trusted,
                    "docs/a.md",
                    "--reason",
                    "README.md",
                    ""
                ])),
                ["README.md", "notes.md", "--yes"],
                "the reason is not a typed path"
            );

            fixture.stop().await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn repl_complete_mesh_request_does_not_offer_a_used_flag_again() {
            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-request-flags").await;
            let trusted = fixture.trusted_destination.clone();
            seed_listing(&fixture, &["docs/a.md", "notes.md"]);

            assert_eq!(
                completion_values(&fixture.complete(&["files", "request", &trusted, "--yes", ""])),
                ["docs/a.md", "notes.md", "--reason "]
            );
            assert_eq!(
                completion_values(
                    &fixture.complete(&["files", "request", &trusted, "--reason", "why", ""])
                ),
                ["docs/a.md", "notes.md", "--yes"]
            );
            assert_eq!(
                completion_values(&fixture.complete(&[
                    "files",
                    "request",
                    "--yes",
                    &trusted,
                    "--reason",
                    "why",
                    "docs/a.md",
                    ""
                ])),
                ["notes.md"],
                "the destination is the first word that is neither a flag nor a reason"
            );

            fixture.stop().await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn repl_complete_mesh_request_offers_nothing_after_reason() {
            let _guard = HelperConfigDirGuard::new();
            let fixture = seed_mesh_completion_fixture("rc-mesh-complete-request-reason").await;
            let trusted = fixture.trusted_destination.clone();
            seed_listing(&fixture, &["docs/a.md"]);

            assert!(
                fixture
                    .complete(&["files", "request", &trusted, "docs/a.md", "--reason", ""])
                    .is_empty()
            );

            fixture.stop().await;
        }

        #[test]
        fn repl_complete_mesh_request_offers_nothing_while_the_mesh_is_off() {
            let ctx = create_test_ctx();

            assert!(
                crate::testing::completion_pairs(ctx.repl_complete(
                    ".mesh",
                    &["files", "request", ""],
                    ""
                ))
                .is_empty()
            );
            assert!(
                crate::testing::completion_pairs(ctx.repl_complete(
                    ".mesh",
                    &["files", "request", "abc", ""],
                    ""
                ))
                .is_empty()
            );
        }
    }

    /// `allow` and `deny` refuse while the mesh is off, so nothing probes the tree for them;
    /// `unshare` reads the files the node would serve from and still completes.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn repl_complete_mesh_allow_offers_only_flags_while_the_mesh_is_off() {
        let _guard = HelperConfigDirGuard::new();
        let ctx = create_test_ctx();
        let root = publish_share_root(&ctx, "rc-mesh-complete-allow-off-root");
        seed_share_files(&root.path, &["README.md"]);
        let (_, locations) = ctx.share_locations().unwrap();
        fs::create_dir_all(locations.global.parent().unwrap()).unwrap();
        fs::write(
            &locations.global,
            "version: 1\nallow:\n- pattern: docs/**\n",
        )
        .unwrap();

        assert_eq!(
            completion_values(&crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["files", "allow", ""],
                ""
            ))),
            ALLOW_FLAGS
        );
        assert_eq!(
            completion_values(&crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["files", "deny", ""],
                ""
            ))),
            DENY_FLAGS
        );
        assert_eq!(
            completion_values(&crate::testing::completion_pairs(ctx.repl_complete(
                ".mesh",
                &["files", "unshare", ""],
                ""
            ))),
            ["docs/**"]
                .into_iter()
                .chain(DENY_FLAGS)
                .collect::<Vec<_>>()
        );
    }

    /// The path completer walks nested directories (a sub-directory is offered slashed
    /// under its parent), hides a built-in-denied file wherever it sits, and omits every
    /// symlinked file, inside the root or out of it, as it omits a symlinked directory:
    /// the walk serves the real path, never the link.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_walks_nested_dirs_and_hides_file_links() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-probe-complete-allow-nested").await;
        let root = publish_share_root(&fixture.ctx, "rc-probe-complete-allow-nested-root");
        let outside = crate::mesh::test_support::TempDir::new("rc-probe-complete-allow-outside");
        seed_share_files(&root.path, &["docs/a.md", "docs/sub/deep.md", "docs/.env"]);
        seed_share_files(&outside.path, &["leak.txt"]);
        std::os::unix::fs::symlink(outside.path.join("leak.txt"), root.path.join("leak.txt"))
            .unwrap();
        std::os::unix::fs::symlink(root.path.join("docs/a.md"), root.path.join("alias.md"))
            .unwrap();

        let rows = fixture.complete(&["files", "allow", ""]);
        let top = completion_values(&rows);
        assert!(top.contains(&"docs/"), "{top:?}");
        assert!(!top.iter().any(|value| value.contains("leak")), "{top:?}");
        assert!(
            !top.iter().any(|value| value.contains("alias")),
            "a link to a file inside the root is hidden too: {top:?}"
        );

        let rows = fixture.complete(&["files", "allow", "docs/"]);
        let docs = completion_values(&rows);
        assert_eq!(docs, ["docs/a.md", "docs/sub/"], "{docs:?}");

        let rows = fixture.complete(&["files", "allow", "docs/sub/"]);
        let deep = completion_values(&rows);
        assert_eq!(deep, ["docs/sub/deep.md"], "{deep:?}");

        fixture.stop().await;
    }

    /// A symlinked directory is never offered, and neither is anything typed through
    /// one: the verbs refuse a pattern spelled through a link, so a prefix that passes
    /// through one at any depth lists nothing while the real directory still does.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_lists_nothing_through_a_symlinked_directory_prefix() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-link-prefix").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-link-prefix-root");
        seed_share_files(&root.path, &["docs/a.md", "sub/notes.md", ".git/HEAD"]);
        std::os::unix::fs::symlink("docs", root.path.join("dlink")).unwrap();
        std::os::unix::fs::symlink("../docs", root.path.join("sub/dlink")).unwrap();
        std::os::unix::fs::symlink(".git", root.path.join("glink")).unwrap();

        for typed in ["dlink/", "dlink/a", "sub/dlink/", "glink/", "glink/HE"] {
            assert!(
                fixture.ctx.mesh_completion_share_paths(typed).is_empty(),
                "{typed}: a prefix through a link offers no paths"
            );
        }
        assert_eq!(
            completion_values(&fixture.ctx.mesh_completion_share_paths("d")),
            ["docs/"],
            "the real directory is offered, the link beside it is not"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "sub/"])),
            ["sub/notes.md"]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "allow", "docs/"])),
            ["docs/a.md"]
        );

        fixture.stop().await;
    }

    /// `deny` and `unshare` apply the same used-flag/exclusive-partner rule
    /// `allow` does (`--yes` hides `--dry-run`, `--workspace` hides `--global`), and a
    /// pattern already typed under `unshare` with a layer flag leaves the remaining flags.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_deny_and_unshare_drop_used_flags_and_their_partners() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-probe-complete-deny-flags").await;
        let root = publish_share_root(&fixture.ctx, "rc-probe-complete-deny-flags-root");
        seed_share_files(&root.path, &["docs/a.md"]);
        let (_, locations) = fixture.ctx.share_locations().unwrap();
        fs::create_dir_all(locations.global.parent().unwrap()).unwrap();
        fs::write(
            &locations.global,
            "version: 1\nallow:\n- pattern: docs/**\n",
        )
        .unwrap();

        assert_eq!(
            completion_values(&fixture.complete(&["files", "deny", "docs/**", "--yes", ""])),
            ["--global", "--workspace"],
            "--yes is used and excludes --dry-run"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "deny", "docs/**", "--workspace", ""])),
            ["--yes", "--dry-run"],
            "--workspace is used and excludes --global"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "unshare", "--global", ""])),
            ["docs/**", "--yes", "--dry-run"],
            "a layer flag before the positional leaves the patterns on offer"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "unshare", "docs/**", "--dry-run", ""])),
            ["--global", "--workspace"],
            "--dry-run is used and excludes --yes"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "list", "--effective", "--peer", ""]))
                .iter()
                .filter(|value| value.starts_with("--"))
                .count(),
            0,
            "no flags while a peer value is being typed"
        );

        fixture.stop().await;
    }

    /// The completer offers paths the verb accepts but never the protected
    /// directories themselves, even when the typed prefix names them.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_never_offers_inside_protected_dirs() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-probe-complete-allow-protected").await;
        let root = publish_share_root(&fixture.ctx, "rc-probe-complete-allow-protected-root");
        seed_share_files(
            &root.path,
            &[
                ".git/HEAD",
                ".git/config",
                ".coyote/config.yaml",
                ".gitignore",
                "README.md",
            ],
        );

        for typed in [".", ".g", ".git/", ".git/H", ".coyote/", ".co"] {
            let rows = fixture.complete(&["files", "allow", typed]);
            let values = completion_values(&rows);
            assert!(
                !values
                    .iter()
                    .any(|value| value.starts_with(".git/") || value.starts_with(".coyote/")),
                "{typed}: {values:?}"
            );
        }
        let rows = fixture.complete(&["files", "allow", "."]);
        let dot = completion_values(&rows);
        assert_eq!(
            dot,
            [".gitignore"],
            "a dotfile that is not protected stays on offer"
        );

        fixture.stop().await;
    }

    /// The node serves nothing from a root whose probe failed, so once the verbs have
    /// memoised that failure the completer offers nothing from it either rather than
    /// paths the verb then refuses.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_offers_nothing_from_a_root_that_cannot_be_probed() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-allow-unprobeable").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-allow-unprobeable-root");
        seed_share_files(&root.path, &["README.md", "docs/a.md"]);
        let set_mode = |mode| {
            fs::set_permissions(&root.path, fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o555);
        if fs::File::create(root.path.join("written-despite-the-mode")).is_ok() {
            set_mode(0o755);
            fixture.stop().await;
            return;
        }
        assert_eq!(
            fixture
                .started
                .runtime
                .serving()
                .case_insensitive_for(&root.path),
            None,
            "the probe fails against the read-only root"
        );

        let rows = fixture.complete(&["files", "allow", ""]);
        let values = completion_values(&rows);

        set_mode(0o755);
        assert_eq!(values, ALLOW_FLAGS, "only the flags: {values:?}");
        fixture.stop().await;
    }

    /// The walk never enters the configured inbox, so a rule under it would match
    /// nothing and the verbs refuse it; the completer leaves it off the list too.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_allow_never_offers_the_configured_inbox() {
        let _guard = HelperConfigDirGuard::new();
        let root = crate::mesh::test_support::TempDir::new("rc-mesh-complete-allow-inbox-root");
        seed_share_files(
            &root.path,
            &["README.md", "inbox/fetched.md", "inbound/x.md"],
        );
        let inbox = root.path.join("inbox");
        let fixture = seed_mesh_completion_fixture_with("rc-mesh-complete-allow-inbox", |config| {
            config.fetch.inbox_dir = Some(inbox);
        })
        .await;
        let mut snapshot = crate::mesh::test_support::snapshot_fixture();
        snapshot.cwd = root.path.clone();
        fixture.ctx.app.mesh.publish(snapshot);

        let rows = fixture.complete(&["files", "allow", ""]);
        assert_eq!(
            completion_values(&rows),
            ["README.md", "inbound/"]
                .into_iter()
                .chain(ALLOW_FLAGS)
                .collect::<Vec<_>>()
        );
        assert!(fixture.ctx.mesh_completion_share_paths("inbox/").is_empty());

        fixture.stop().await;
    }

    /// The completer leaves the configured inbox off the list while the mesh is off too,
    /// where the protected directories come from the configured paths rather than a node;
    /// candidates and protected directories must therefore agree on one spelling.
    #[test]
    #[serial]
    fn mesh_completion_share_paths_never_offers_the_configured_inbox_while_the_mesh_is_off() {
        let _guard = HelperConfigDirGuard::new();
        let mut ctx = create_test_ctx();
        let root = publish_share_root(&ctx, "rc-mesh-complete-inbox-off-root");
        seed_share_files(
            &root.path,
            &["README.md", "inbox/fetched.md", "inbound/x.md"],
        );
        let inbox = root.path.join("inbox");
        ctx.update_app_config(|app| app.mesh.fetch.inbox_dir = Some(inbox));

        let rows = ctx.mesh_completion_share_paths("");
        assert_eq!(completion_values(&rows), ["README.md", "inbound/"]);
        assert!(ctx.mesh_completion_share_paths("inbox/").is_empty());
    }

    /// A typed directory deeper than MAX_PATH resolves to a verbatim path on Windows unless
    /// the mesh canonicaliser strips the prefix, and the protected inbox beneath it is
    /// recognised only when both sides carry the same spelling.
    #[cfg(windows)]
    #[test]
    #[serial]
    fn mesh_completion_share_paths_never_offers_an_inbox_deeper_than_max_path() {
        let _guard = HelperConfigDirGuard::new();
        let mut ctx = create_test_ctx();
        let root = publish_share_root(&ctx, "rc-mesh-complete-inbox-deep-root");
        let deep = format!("{}/{}/{}", "a".repeat(90), "b".repeat(90), "c".repeat(90));
        let fetched = format!("{deep}/inbox/fetched.md");
        let keep = format!("{deep}/keep.md");
        seed_share_files(&root.path, &[fetched.as_str(), keep.as_str()]);
        let inbox = root.path.join(&deep).join("inbox");
        ctx.update_app_config(|app| app.mesh.fetch.inbox_dir = Some(inbox));

        let rows = ctx.mesh_completion_share_paths(&format!("{deep}/"));
        assert_eq!(completion_values(&rows), [keep.as_str()]);
        assert!(
            ctx.mesh_completion_share_paths(&format!("{deep}/inbox/"))
                .is_empty()
        );
    }

    /// An inbox whose own final component is 254 characters keeps the verbatim prefix the
    /// mesh canonicaliser cannot strip, so a candidate spelt by joining the plain typed
    /// directory would never match it; the candidate must resolve through the same
    /// helper for the protected check to see one spelling on both sides.
    #[cfg(windows)]
    #[test]
    #[serial]
    fn mesh_completion_share_paths_never_offers_an_inbox_whose_name_the_probe_cannot_measure() {
        let _guard = HelperConfigDirGuard::new();
        let mut ctx = create_test_ctx();
        let root = publish_share_root(&ctx, "rc-mesh-complete-inbox-254-root");
        let deep = format!("{}/{}/{}", "a".repeat(90), "b".repeat(90), "c".repeat(90));
        let inbox_name = "n".repeat(254);
        let fetched = format!("{deep}/{inbox_name}/fetched.md");
        let keep = format!("{deep}/keep.md");
        seed_share_files(&root.path, &[fetched.as_str(), keep.as_str()]);
        let inbox = root.path.join(&deep).join(&inbox_name);
        ctx.update_app_config(|app| app.mesh.fetch.inbox_dir = Some(inbox));

        let rows = ctx.mesh_completion_share_paths(&format!("{deep}/"));
        assert_eq!(completion_values(&rows), [keep.as_str()]);
        assert!(
            ctx.mesh_completion_share_paths(&format!("{deep}/{inbox_name}/"))
                .is_empty()
        );
    }

    #[cfg(unix)]
    fn seed_inbound(
        ctx: &RequestContext,
        id: &str,
        kind: InboundKind,
        paths: &[&str],
        reason: &str,
        now: SystemTime,
    ) {
        use crate::mesh::Rfc3339;
        use crate::mesh::hex_lower;

        ctx.app
            .mesh
            .inbound_store()
            .expect("install attaches an inbound store")
            .upsert(
                InboundRecord {
                    id: id.to_string(),
                    peer_destination: hex_lower(&[0x12; 16]),
                    peer_identity: hex_lower(&[0xef; 16]),
                    thread: id.to_string(),
                    question: String::new(),
                    received_at: Rfc3339::at(now),
                    kind,
                    paths: paths.iter().map(|path| (*path).to_string()).collect(),
                    reason: reason.to_string(),
                    ..InboundRecord::fixture()
                },
                now,
            )
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_grant_and_refuse_offer_pending_access_ids_with_peer_count_and_age_never_paths()
     {
        use crate::mesh::hex_lower;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-grant").await;
        let now = SystemTime::now();
        seed_inbound(
            &fixture.ctx,
            "a-1",
            InboundKind::Access,
            &["src/secret.rs", "docs/plan.md"],
            "secret reason",
            now,
        );
        seed_inbound(&fixture.ctx, "q-1", InboundKind::Question, &[], "", now);

        let grant = fixture.complete(&["files", "grant", ""]);
        let refuse = fixture.complete(&["files", "refuse", ""]);
        assert_eq!(
            completion_values(&grant),
            ["a-1"],
            "the first word is the id, so no flag is offered in its place"
        );
        assert_eq!(completion_values(&refuse), ["a-1"], "refuse takes no flags");
        let expected_prefix = format!("{} . 2 paths . ", short(&hex_lower(&[0x12; 16])));
        for rows in [&grant, &refuse] {
            let description = completion_description(rows, "a-1");
            assert!(
                description.starts_with(&expected_prefix) && description.ends_with("s ago"),
                "{description:?}"
            );
            for (_, description) in rows.iter() {
                let description = description.as_deref().unwrap_or_default();
                assert!(
                    !description.contains("secret") && !description.contains('/'),
                    "neither a path nor the reason leaks: {description:?}"
                );
            }
        }
        assert_eq!(
            completion_values(&fixture.complete(&["envoy", "answer", ""])),
            ["q-1"],
            "an access request is decided, not answered"
        );

        fixture.stop().await;
    }

    /// With the inbound store unreadable, `grant` and `refuse` complete to nothing and
    /// the debug line names the verb that was being completed, so a log reader can
    /// tell the two reads apart.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_grant_and_refuse_name_their_verb_when_the_inbound_store_is_unreadable()
     {
        install_log_collector();
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-decision-unreadable").await;
        let unreadable_reports = |verb: &str| {
            let head = format!("inbound store unreadable while completing `.mesh files {verb}`: ");
            debug_snapshot()
                .iter()
                .filter(|line| line.starts_with(&head))
                .count()
        };
        let path = fixture
            .ctx
            .app
            .mesh
            .inbound_store()
            .expect("install attaches an inbound store")
            .path()
            .to_path_buf();
        fs::write(&path, "{this is not an inbound record\n").unwrap();
        let refuse_before = unreadable_reports("refuse");
        let grant_before = unreadable_reports("grant");

        assert!(fixture.complete(&["files", "refuse", ""]).is_empty());
        assert_eq!(
            unreadable_reports("refuse"),
            refuse_before + 1,
            "`refuse` reported the store under its own verb"
        );
        assert_eq!(
            unreadable_reports("grant"),
            grant_before,
            "`refuse` did not report under `grant`"
        );

        assert!(fixture.complete(&["files", "grant", ""]).is_empty());
        assert_eq!(unreadable_reports("grant"), grant_before + 1);
        assert_eq!(unreadable_reports("refuse"), refuse_before + 1);

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_grant_flags_follow_standing_and_for_exclusions() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-grant-flags").await;

        assert_eq!(
            completion_values(&fixture.complete(&["files", "grant", "a-1", ""])),
            ["--standing", "--for "]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "grant", "a-1", "--standing", ""])),
            ["--global", "--workspace"],
            "the share-file flags follow `--standing`; `--for` does not apply"
        );
        assert!(
            fixture
                .complete(&["files", "grant", "a-1", "--for", "2h", ""])
                .is_empty(),
            "a timed grant is neither standing nor written to a share file"
        );
        assert!(
            fixture
                .complete(&["files", "grant", "a-1", "--standing", "--global", ""])
                .is_empty()
        );
        assert!(fixture.complete(&["files", "refuse", "a-1", ""]).is_empty());

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_offers_trusted_heard_peers_then_the_last_listing() {
        use crate::mesh::file_share::ListedFile;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch").await;
        let trusted = fixture.trusted_destination.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();

        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", ""])),
            [trusted.as_str()],
            "the trusted heard peers; never a heard-only peer, a blocked instance or an identity record"
        );

        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, ""])),
            ["--if-sha256 "],
            "no listing heard yet"
        );
        runtime.memory().remember_listing_for_tests(
            &trusted,
            ["docs/a.md", "README.md"]
                .into_iter()
                .map(|path| ListedFile {
                    path: path.to_string(),
                    size: 0,
                })
                .collect(),
            SystemTime::now(),
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, ""])),
            ["docs/a.md", "README.md", "--if-sha256 "],
            "the last listing in its own order, then the flag"
        );
        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, "docs/a.md", ""])),
            ["--if-sha256 "]
        );
        assert!(
            fixture
                .complete(&["files", "fetch", &trusted, "docs/a.md", "--if-sha256", ""])
                .is_empty()
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_offers_unfetched_reference_attachments() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-refs").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();

        runtime.memory().remember_reference(
            &trusted,
            &identity,
            "0123456789abcdef0123456789abcdef",
            "docs/plan.md",
        );
        runtime
            .memory()
            .remember_reference(&trusted, &identity, "fedcba9876543210", "notes.txt");
        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            ["docs/plan.md", "notes.txt", "--if-sha256 "],
            "every unfetched reference in the order heard, then the flag"
        );
        assert_eq!(
            completion_description(&rows, "docs/plan.md"),
            "attachment from 01234567, not fetched"
        );
        assert_eq!(
            completion_description(&rows, "notes.txt"),
            "attachment from fedcba98, not fetched"
        );

        runtime
            .memory()
            .mark_fetched(&trusted, "docs/plan.md", Path::new("/tmp/staged/plan.md"));
        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, ""])),
            ["notes.txt", "--if-sha256 "],
            "a fetched reference is no longer offered"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_offers_unexpired_grants() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-grants").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let now = SystemTime::now();
        let future = now + Duration::from_secs(3600);

        runtime.memory().remember_grant(
            &trusted,
            &identity,
            "old/expired.md",
            Some(now - Duration::from_secs(60)),
        );
        runtime
            .memory()
            .remember_grant(&trusted, &identity, "soon/timed.md", Some(future));
        runtime
            .memory()
            .remember_grant(&trusted, &identity, "always/standing.md", None);
        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            ["soon/timed.md", "always/standing.md", "--if-sha256 "],
            "an expired grant is omitted; the rest in the order heard, then the flag"
        );
        assert_eq!(
            completion_description(&rows, "soon/timed.md"),
            format!("granted until {}", rfc3339_utc(future))
        );
        assert_eq!(
            completion_description(&rows, "always/standing.md"),
            "granted, standing"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_describes_the_last_listing_by_size_and_age() {
        use crate::mesh::file_share::ListedFile;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-listing").await;
        let trusted = fixture.trusted_destination.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let heard_at = SystemTime::now() - Duration::from_secs(3 * 60 + 10);

        runtime.memory().remember_listing_for_tests(
            &trusted,
            vec![
                ListedFile {
                    path: "docs/a.md".to_string(),
                    size: 12,
                },
                ListedFile {
                    path: "README.md".to_string(),
                    size: 2048,
                },
            ],
            heard_at,
        );
        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            ["docs/a.md", "README.md", "--if-sha256 "]
        );
        assert_eq!(
            completion_description(&rows, "docs/a.md"),
            "12 B . listed 3m ago"
        );
        assert_eq!(
            completion_description(&rows, "README.md"),
            "2048 B . listed 3m ago"
        );

        fixture.stop().await;
    }

    /// A path the peer has spoken of more than once is offered once, under the earliest
    /// source that named it: a reference beats a grant beats the listing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_orders_references_grants_then_the_listing_once_each() {
        use crate::mesh::file_share::ListedFile;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-order").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let memory = runtime.memory();
        let listed = |path: &str| ListedFile {
            path: path.to_string(),
            size: 12,
        };

        memory.remember_listing_for_tests(
            &trusted,
            vec![listed("shared.md"), listed("only/listed.md")],
            SystemTime::now(),
        );
        memory.remember_grant(&trusted, &identity, "shared.md", None);
        memory.remember_grant(&trusted, &identity, "only/granted.md", None);
        memory.remember_reference(&trusted, &identity, "aaaabbbbccccdddd", "shared.md");
        memory.remember_reference(
            &trusted,
            &identity,
            "aaaabbbbccccdddd",
            "only/referenced.md",
        );

        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            [
                "shared.md",
                "only/referenced.md",
                "only/granted.md",
                "only/listed.md",
                "--if-sha256 "
            ],
            "references, then grants, then the listing, a shared path once at its first source"
        );
        assert_eq!(
            completion_description(&rows, "shared.md"),
            "attachment from aaaabbbb, not fetched"
        );
        assert_eq!(
            completion_description(&rows, "only/granted.md"),
            "granted, standing"
        );
        assert!(
            completion_description(&rows, "only/listed.md").starts_with("12 B . listed "),
            "got {rows:?}"
        );

        fixture.stop().await;
    }

    /// Listing entries are stored as the peer's `/list` page named them, so a hostile
    /// path reaches the completer unvalidated; a reference or grant passes the wire
    /// grammar, which still admits a variation selector. A path that would not display
    /// as the peer spelled it is not offered at all: the cleaned spelling is one the peer
    /// never named, so a fetch of it would be refused. The clean paths beside them are
    /// still offered.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_omits_hostile_peer_paths_and_keeps_the_clean_ones() {
        use crate::mesh::file_share::ListedFile;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-hostile").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let memory = runtime.memory();
        let listed = |path: &str| ListedFile {
            path: path.to_string(),
            size: 12,
        };

        memory.remember_listing_for_tests(
            &trusted,
            vec![
                listed("docs/line\nbreak.md"),
                listed("docs/carriage\rreturn.md"),
                listed("docs/red\u{1b}[31malert\u{1b}[0m.md"),
                listed("docs/para\u{2028}graph.md"),
                listed("docs/heart\u{FE0F}.md"),
                listed("\u{1b}[2J\u{1b}[31m"),
                listed("docs/plain.md"),
            ],
            SystemTime::now(),
        );
        memory.remember_grant(&trusted, &identity, "only/granted\u{FE0F}.md", None);
        memory.remember_grant(&trusted, &identity, "only/granted.md", None);
        memory.remember_reference(
            &trusted,
            &identity,
            "aaaabbbbccccdddd",
            "only/referenced\u{FE0F}.md",
        );
        memory.remember_reference(
            &trusted,
            &identity,
            "aaaabbbbccccdddd",
            "only/referenced.md",
        );

        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            [
                "only/referenced.md",
                "only/granted.md",
                "docs/plain.md",
                "--if-sha256 "
            ],
            "every path that would display otherwise than spelled is gone, the clean ones stay"
        );
        for (value, _) in &rows {
            assert!(
                !value.chars().any(|c| {
                    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{FE0F}')
                }),
                "{value:?} is one clean line"
            );
            assert_eq!(value.lines().count(), 1, "{value:?}");
        }
        assert_eq!(
            completion_description(&rows, "only/referenced.md"),
            "attachment from aaaabbbb, not fetched"
        );
        assert_eq!(
            completion_description(&rows, "only/granted.md"),
            "granted, standing"
        );

        fixture.stop().await;
    }

    /// The claims a peer row's old identity made leave `fetch <dest> <TAB>` the moment
    /// the peer table binds the destination to a new identity, with nothing written under
    /// it: the listing is the destination's and stays, the references and grants were the
    /// old identity's word.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_drops_the_claims_of_a_rotated_peer_identity_unwritten() {
        use crate::mesh::file_share::ListedFile;
        use crate::mesh::test_support::PeerSighting;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-rotated").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let memory = runtime.memory();
        let rotated = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string();
        assert_ne!(identity.to_ascii_lowercase(), rotated);

        memory.remember_listing_for_tests(
            &trusted,
            vec![ListedFile {
                path: "docs/l.md".to_string(),
                size: 12,
            }],
            SystemTime::now(),
        );
        memory.remember_grant(&trusted, &identity, "docs/b.md", None);
        memory.remember_reference(&trusted, &identity, "aaaabbbbccccdddd", "docs/a.md");
        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, ""])),
            ["docs/a.md", "docs/b.md", "docs/l.md", "--if-sha256 "]
        );

        let bea = runtime.peers().get(&trusted).unwrap();
        runtime.peers().observe(
            PeerSighting {
                destination_hash: trusted.clone(),
                identity_hash: rotated.clone(),
                name_hash: bea.name_hash.clone(),
                public_key: None,
                display_name: bea.display_name.clone(),
                protocol_version: bea.protocol_version,
            },
            SystemTime::now(),
        );

        assert_eq!(
            completion_values(&fixture.complete(&["files", "fetch", &trusted, ""])),
            ["docs/l.md", "--if-sha256 "],
            "the old identity's attachment and grant are gone; the listing is the destination's"
        );
        assert_eq!(
            memory.claim_count(&identity),
            2,
            "completing wrote nothing: the old identity's claims stand until the new one lends"
        );
        assert_eq!(memory.claim_count(&rotated), 0);

        fixture.stop().await;
    }

    /// A path is offered once, under the first word on it, and only as the peer spelled
    /// it. So a hostile spelling leaves its clean twin standing: a reference the peer
    /// named with a variation selector is left out while the listing's clean spelling of
    /// the same name is offered as a listed file, not as that attachment; a clean grant
    /// is offered once even though the listing also names it with a selector; and a
    /// clean path named by both a reference and the listing is offered once, as the
    /// attachment. No value appears twice.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_keeps_a_clean_twin_of_an_omitted_hostile_path() {
        use crate::mesh::file_share::ListedFile;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-clean-twin").await;
        let trusted = fixture.trusted_destination.clone();
        let identity = fixture.trusted_peer_identity.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let memory = runtime.memory();
        let listed = |path: &str| ListedFile {
            path: path.to_string(),
            size: 12,
        };

        memory.remember_listing_for_tests(
            &trusted,
            vec![
                listed("docs/heart.md"),
                listed("only/granted\u{FE0F}.md"),
                listed("docs/plain.md"),
            ],
            SystemTime::now(),
        );
        memory.remember_reference(
            &trusted,
            &identity,
            "aaaabbbbccccdddd",
            "docs/heart\u{FE0F}.md",
        );
        memory.remember_reference(&trusted, &identity, "aaaabbbbccccdddd", "docs/plain.md");
        memory.remember_grant(&trusted, &identity, "only/granted.md", None);

        let rows = fixture.complete(&["files", "fetch", &trusted, ""]);
        assert_eq!(
            completion_values(&rows),
            [
                "docs/plain.md",
                "only/granted.md",
                "docs/heart.md",
                "--if-sha256 "
            ],
            "the hostile spellings are gone, their clean twins stand, each path once"
        );
        let mut seen = std::collections::HashSet::new();
        for (value, _) in &rows {
            assert!(seen.insert(value.as_str()), "{value:?} offered twice");
        }
        assert_eq!(
            completion_description(&rows, "docs/plain.md"),
            "attachment from aaaabbbb, not fetched",
            "a reference outranks the listing for the same spelling"
        );
        assert_eq!(
            completion_description(&rows, "only/granted.md"),
            "granted, standing",
            "the grant's clean spelling is the one offered; the listing's selector twin is not"
        );
        assert!(
            completion_description(&rows, "docs/heart.md").starts_with("12 B . listed "),
            "the listing's clean spelling is a listed file, never the selector attachment: {rows:?}"
        );

        fixture.stop().await;
    }

    /// `fetch <TAB>` filters on trust alone; the last status card decides the ` . fetch`
    /// tag and nothing else, so a peer is offered before any card is heard, and a peer
    /// without a card is still offered next to one whose card is in.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_fetch_lists_a_trusted_peer_without_a_card() {
        use crate::mesh::card::build_card;
        use crate::mesh::trust::TrustOptions;

        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-fetch-card").await;
        let trusted = fixture.trusted_destination.clone();
        let second = fixture.heard_destination.clone();
        let runtime = fixture.ctx.app.mesh.get().unwrap();
        let card = |caps: &[&str]| {
            let caps: Vec<String> = caps.iter().map(|cap| (*cap).to_string()).collect();
            build_card(None, None, None, None, None, &caps, SystemTime::now())
        };
        let untagged = format!(
            "{} / Bea Lab . {} . trusted . heard 1m ago",
            short(&fixture.trusted_peer_identity),
            short(&trusted)
        );
        runtime
            .trust()
            .trust_destination(
                fixture.ctx.app.mesh.as_ref(),
                &second,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let second_untagged = format!(
            "{} / {1} . {1} . trusted . heard 2m ago",
            short(&fixture.heard_identity),
            short(&second)
        );

        let fresh = fixture.complete(&["files", "fetch", ""]);
        assert_eq!(
            completion_values(&fresh),
            [trusted.as_str(), second.as_str()]
        );
        assert_eq!(
            completion_description(&fresh, &trusted),
            untagged,
            "no card heard yet: the shared row, untagged"
        );
        assert_eq!(completion_description(&fresh, &second), second_untagged);

        runtime
            .card_memory()
            .remember_card(&trusted, card(&["fetch"]));
        let capable = fixture.complete(&["files", "fetch", ""]);
        assert_eq!(
            completion_values(&capable),
            [trusted.as_str(), second.as_str()],
            "one card heard for two trusted peers: both are still offered; the completer used to switch to the carded peers alone once any card was in, hiding the card-less one: {capable:?}"
        );
        assert_eq!(
            completion_description(&capable, &trusted),
            format!("{untagged} . fetch"),
            "a card listing the `fetch` cap tags the row"
        );
        assert_eq!(
            completion_description(&capable, &second),
            second_untagged,
            "the peer without a card keeps the untagged shared row"
        );

        runtime
            .card_memory()
            .remember_card(&trusted, card(&["list", "message"]));
        assert_eq!(
            fixture.complete(&["files", "fetch", ""]),
            fresh,
            "a card without the `fetch` cap leaves the row as it was"
        );

        fixture.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_answer_and_message_offer_attach_then_share_root_paths_then_force() {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture("rc-mesh-complete-attach").await;
        let root = publish_share_root(&fixture.ctx, "rc-mesh-complete-attach-root");
        seed_share_files(
            &root.path,
            &[
                "README.md",
                "docs/a.md",
                ".env",
                ".git/HEAD",
                ".coyote/config.yaml",
            ],
        );
        let heard = fixture.heard_destination.clone();

        assert_eq!(
            completion_values(&fixture.complete(&["envoy", "answer", "p1", ""])),
            ["--attach "]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["envoy", "answer", "p1", "--attach", ""])),
            ["README.md", "docs/"],
            "the share-root completer, secrets and the config dir hidden"
        );
        assert_eq!(
            completion_values(&fixture.complete(&[
                "envoy",
                "answer",
                "p1",
                "--attach",
                "docs/a.md",
                ""
            ])),
            ["--force"]
        );
        assert!(
            fixture
                .complete(&[
                    "envoy",
                    "answer",
                    "p1",
                    "--attach",
                    "docs/a.md",
                    "--force",
                    ""
                ])
                .is_empty()
        );
        assert_eq!(
            completion_values(&fixture.complete(&["messaging", "send", &heard, ""])),
            ["--attach ", "--yes"]
        );
        assert_eq!(
            completion_values(&fixture.complete(&["messaging", "send", &heard, "--yes", ""])),
            ["--attach "]
        );
        let after_flag = fixture.complete(&["messaging", "send", "--yes", ""]);
        assert_eq!(
            completion_values(&after_flag),
            [fixture.trusted_destination.as_str()],
            "`message --yes <TAB>` still offers the trusted heard peers alone, never a merely heard one"
        );

        fixture.stop().await;
    }

    #[test]
    fn repl_complete_mesh_inbox_offers_the_purge_flags_with_their_exclusions() {
        let ctx = create_test_ctx();
        let complete =
            |args: &[&str]| crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""));

        assert_eq!(
            complete(&["messaging", "inbox", ""]),
            [
                ("clear".to_string(), None),
                ("--purge-files".to_string(), None)
            ]
        );
        assert_eq!(
            complete(&["messaging", "inbox", "--purge-files", ""]),
            [("--yes".to_string(), None), ("--dry-run".to_string(), None)]
        );
        assert!(complete(&["messaging", "inbox", "--purge-files", "--dry-run", ""]).is_empty());
        assert!(complete(&["messaging", "inbox", "--purge-files", "--yes", ""]).is_empty());
        assert_eq!(
            complete(&["messaging", "inbox", "clear", ""]),
            [("--yes".to_string(), None)]
        );
        assert!(complete(&["messaging", "inbox", "clear", "--yes", ""]).is_empty());
    }

    const REMEMBERED_IDENTITY_A: &str = "0123456789abcdef0123456789abcdef";
    const REMEMBERED_IDENTITY_B: &str = "fedcba9876543210fedcba9876543210";

    /// Two instance stores under `cache_dir`: A with a thread in each, B with one.
    fn seed_envoy_memory(cache_dir: &Path) {
        use crate::mesh::envoy_sessions::{EnvoyRole, EnvoySessions, EnvoyTurn};

        let config = crate::config::mesh_config::EnvoyMemoryConfig {
            enabled: true,
            ..Default::default()
        };
        let now = SystemTime::now();
        let turns = vec![
            EnvoyTurn {
                role: EnvoyRole::User,
                text: "where were we?".into(),
                answered_by: None,
                correlation: None,
                interim: false,
            },
            EnvoyTurn {
                role: EnvoyRole::Assistant,
                text: "the build".into(),
                answered_by: None,
                correlation: None,
                interim: false,
            },
        ];
        let own = EnvoySessions::open(cache_dir, "inst", &config).unwrap();
        let fork = EnvoySessions::open(cache_dir, "fork", &config).unwrap();
        for (store, identity, thread) in [
            (&own, REMEMBERED_IDENTITY_A, "a-first"),
            (&fork, REMEMBERED_IDENTITY_A, "a-second"),
            (&fork, REMEMBERED_IDENTITY_B, "b-first"),
        ] {
            store
                .save(
                    identity,
                    crate::mesh::envoy_sessions::TEST_DESTINATION,
                    thread,
                    turns.clone(),
                    now,
                )
                .unwrap();
        }
    }

    #[test]
    #[serial]
    fn repl_complete_mesh_memory_offers_forget_then_the_remembered_identities_from_disk_while_off()
    {
        let guard = HelperConfigDirGuard::new();
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), guard.path.join("cache"));
        let ctx = create_test_ctx();
        assert!(ctx.app.mesh.get().is_none());
        let complete =
            |args: &[&str]| crate::testing::completion_pairs(ctx.repl_complete(".mesh", args, ""));

        assert_eq!(
            complete(&["envoy", "memory", ""]),
            [("forget ".to_string(), None)]
        );
        assert_eq!(
            complete(&["envoy", "memory", "forget", ""]),
            [(
                "all".to_string(),
                Some("every remembered conversation".to_string())
            )],
            "nothing on disk yet"
        );

        seed_envoy_memory(&MeshPaths::from_env().cache_dir);

        assert_eq!(
            complete(&["envoy", "memory", "forget", ""]),
            [
                (
                    REMEMBERED_IDENTITY_A.to_string(),
                    Some(format!(
                        "{} . 2 conversations",
                        short(REMEMBERED_IDENTITY_A)
                    ))
                ),
                (
                    REMEMBERED_IDENTITY_B.to_string(),
                    Some(format!("{} . 1 conversation", short(REMEMBERED_IDENTITY_B)))
                ),
                (
                    "all".to_string(),
                    Some("every remembered conversation".to_string())
                ),
            ],
            "the records outlive the node, so the verb and its completion work with the mesh off"
        );
        assert_eq!(
            complete(&["envoy", "memory", "forget", REMEMBERED_IDENTITY_A, ""]),
            [
                ("a-first".to_string(), None),
                ("a-second".to_string(), None),
                ("--yes".to_string(), None),
                ("--dry-run".to_string(), None),
            ]
        );
        assert_eq!(
            complete(&[
                "envoy",
                "memory",
                "forget",
                &REMEMBERED_IDENTITY_B.to_uppercase(),
                ""
            ]),
            [
                ("b-first".to_string(), None),
                ("--yes".to_string(), None),
                ("--dry-run".to_string(), None),
            ],
            "the identity is matched in either case"
        );
        assert_eq!(
            complete(&["envoy", "memory", "forget", "all", ""]),
            [("--yes".to_string(), None), ("--dry-run".to_string(), None)]
        );
        assert!(
            complete(&["envoy", "memory", "forget", "all", "--yes", ""]).is_empty(),
            "either flag rules the other out"
        );
        assert_eq!(
            complete(&[
                "envoy",
                "memory",
                "forget",
                REMEMBERED_IDENTITY_A,
                "--dry-run",
                ""
            ]),
            [
                ("a-first".to_string(), None),
                ("a-second".to_string(), None)
            ],
            "a flag takes no position: the thread is still accepted after it"
        );
        assert_eq!(
            complete(&["envoy", "memory", "forget", "--yes", ""]),
            [
                (
                    REMEMBERED_IDENTITY_A.to_string(),
                    Some(format!(
                        "{} . 2 conversations",
                        short(REMEMBERED_IDENTITY_A)
                    ))
                ),
                (
                    REMEMBERED_IDENTITY_B.to_string(),
                    Some(format!("{} . 1 conversation", short(REMEMBERED_IDENTITY_B)))
                ),
                (
                    "all".to_string(),
                    Some("every remembered conversation".to_string())
                ),
            ],
            "the target is still wanted after a leading flag"
        );
        assert!(
            complete(&[
                "envoy",
                "memory",
                "forget",
                REMEMBERED_IDENTITY_A,
                "--dry-run",
                "a-first",
                ""
            ])
            .is_empty()
        );
        assert!(complete(&["envoy", "memory", "list", ""]).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn repl_complete_mesh_memory_forget_offers_remembered_identities_by_peer_name_then_trusted_ones_with_nothing_remembered()
     {
        let _guard = HelperConfigDirGuard::new();
        let fixture = seed_mesh_completion_fixture_with("rc-mesh-complete-memory", |c| {
            c.envoy_memory.enabled = true;
        })
        .await;
        let runtime = &fixture.started.runtime;
        let store = runtime
            .envoy_memory()
            .expect("an enabled store is opened at start");
        let now = SystemTime::now();
        let turns = vec![crate::mesh::envoy_sessions::EnvoyTurn {
            role: crate::mesh::envoy_sessions::EnvoyRole::User,
            text: "where were we?".into(),
            answered_by: None,
            correlation: None,
            interim: false,
        }];
        store
            .save(
                &fixture.trusted_peer_identity,
                crate::mesh::envoy_sessions::TEST_DESTINATION,
                "bea-first",
                turns.clone(),
                now,
            )
            .unwrap();
        store
            .save(
                &fixture.trusted_peer_identity,
                crate::mesh::envoy_sessions::TEST_DESTINATION,
                "bea-second",
                turns.clone(),
                now,
            )
            .unwrap();
        store
            .save(
                REMEMBERED_IDENTITY_A,
                crate::mesh::envoy_sessions::TEST_DESTINATION,
                "stranger-first",
                turns,
                now,
            )
            .unwrap();

        fixture
            .started
            .runtime
            .trust()
            .set_person_alias(&fixture.trusted_peer_identity, Some("Bea"), &[])
            .unwrap();
        let values = fixture.complete(&["envoy", "memory", "forget", ""]);

        let (remembered, rest) = values.split_at(2);
        let mut remembered = remembered.to_vec();
        remembered.sort_unstable();
        let mut expected = vec![
            (
                fixture.trusted_peer_identity.clone(),
                Some("Bea . 2 conversations".to_string()),
            ),
            (
                REMEMBERED_IDENTITY_A.to_string(),
                Some(format!("{} . 1 conversation", short(REMEMBERED_IDENTITY_A))),
            ),
        ];
        expected.sort_unstable();
        assert_eq!(
            remembered, expected,
            "a remembered identity is named as the people view names its user, else by its short hash: {values:?}"
        );
        let (all, trusted) = rest.split_last().expect("`all` closes the list");
        assert_eq!(
            *all,
            (
                "all".to_string(),
                Some("every remembered conversation".to_string())
            )
        );
        let mut trusted_values = completion_values(trusted);
        trusted_values.sort_unstable();
        let unlabelled = [
            fixture.trusted_identity.as_str(),
            fixture.refused_peer_identity.as_str(),
        ];
        let mut expected_trusted =
            [unlabelled.as_slice(), &[fixture.own_identity.as_str()]].concat();
        expected_trusted.sort_unstable();
        assert_eq!(
            trusted_values, expected_trusted,
            "every trust-known identity not already listed, less the blocked: {values:?}"
        );
        for identity in unlabelled {
            assert_eq!(
                completion_description(&values, identity),
                format!("{} . nothing remembered", short(identity))
            );
        }
        assert_eq!(
            completion_description(&values, &fixture.own_identity),
            "this node . nothing remembered",
            "the node's own identity is named by the label its start gave it"
        );
        assert!(
            !values
                .iter()
                .any(|(value, _)| *value == fixture.blocked_identity),
            "a blocked identity is not offered: {values:?}"
        );

        assert_eq!(
            fixture.complete(&[
                "envoy",
                "memory",
                "forget",
                &fixture.trusted_peer_identity,
                ""
            ]),
            [
                ("bea-first".to_string(), None),
                ("bea-second".to_string(), None),
                ("--yes".to_string(), None),
                ("--dry-run".to_string(), None),
            ]
        );

        fixture.stop().await;
    }
}
