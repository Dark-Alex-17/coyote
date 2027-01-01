use super::SELF_TRUST_LABEL;
use crate::mesh::people::{self, PersonEntry, Slot};
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::work::grant::WorkGrant;
use crate::mesh::{canonical_hash, parse_rfc3339, rfc3339_utc};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const TRUST_FILE_VERSION: u64 = 2;
/// Written ahead of the YAML so the file explains itself to whoever opens it. The parser
/// never sees it: YAML comments are skipped, so a file without it reads the same.
pub(super) const TRUST_FILE_HEADER: &str = "\
# Coyote's mesh trust list. .mesh access trust, revoke, block, unblock and forget edit\n\
# it; a hand edit is read on the next look.\n\
# `version`: the file format.\n\
# `identities`: the users this session knows. all_destinations: true trusts every session\n\
#   of that user; all_destinations: false only means its other sessions may ask to be\n\
#   trusted.\n\
# `destinations`: the sessions this session trusts and serves, one per session address.\n\
# `denied_destinations`: sessions refused by .mesh access block session <session>.\n\
# `blocked_identities`: users refused outright by\n\
#   .mesh access block user <user>.\n\
# `self_trust_seeded`: true once your own user ID got its own grant (or was\n\
#   blocked), so it is never granted again; .mesh access revoke user takes the\n\
#   grant back.\n\
# `people`: display names by user, never read for trust: alias is the name you gave,\n\
#   advertised the one their status card gave, and sessions holds both per session.\n\
# `delegations`: what you let each user do beyond being served, by kind: steering\n\
#   has granted_at and max_per_hour; work has profiles (all or a list), overrides,\n\
#   label, note and granted_at.\n\
# `steering_exclusions`: by user, the sessions of that user whose steering you\n\
#   refuse: its own sending sessions, never yours.\n\
# Every entry has added_at and note; users and sessions also have last_seen_at,\n\
#   a session's identity names its user, key_changed on a session records the other\n\
#   user ID its name was seen under, and label marks the grant your own user ID holds.\n";
/// The trust list is the human's own decisions, so a refusal says what starting fresh costs.
const TRUST_STORE: Store = Store {
    store: "trust list",
    record: "trust list",
    version: TRUST_FILE_VERSION,
    remedy: Remedy::UserFile("is the trust list, and a fresh one trusts nobody"),
};

/// A timestamp that is RFC 3339 UTC seconds on disk, floored to the second at construction
/// so a record compares equal to its reloaded self. Parsing happens at load, so a
/// hand-edited value that is not a timestamp fails the whole load instead of one query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Stamp(pub(super) SystemTime);

impl Stamp {
    pub(super) fn new(at: SystemTime) -> Self {
        let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self(UNIX_EPOCH + Duration::from_secs(secs))
    }
}

impl Serialize for Stamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&rfc3339_utc(self.0))
    }
}

impl<'de> Deserialize<'de> for Stamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_rfc3339(&text).map(Stamp).ok_or_else(|| {
            serde::de::Error::custom(format!("'{text}' is not an RFC 3339 timestamp"))
        })
    }
}

/// The trust list as it sits on disk: this module declares that shape and its header,
/// parses it and refuses a file it cannot read; the store writes it. Every section is
/// `pub(super)` so the store can edit it, but `version` is not, so only a load or
/// `Default` sets it. Keeping the in-memory invariants is the store's job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrustFile {
    version: u64,
    #[serde(default)]
    pub(super) identities: BTreeMap<String, IdentityEntry>,
    #[serde(default)]
    pub(super) destinations: BTreeMap<String, DestinationEntry>,
    #[serde(default)]
    pub(super) denied_destinations: BTreeMap<String, OverlayEntry>,
    #[serde(default)]
    pub(super) blocked_identities: BTreeMap<String, OverlayEntry>,
    /// Display names only: no access decision, knock or dispatch reads this section.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) people: BTreeMap<String, PersonEntry>,
    /// Owner-only, like `people`: written by the owner's own verbs and never learned from
    /// a peer. Forget, block and revoke of an identity drop its whole entry, every kind of
    /// grant, and its `steering_exclusions` in the same write.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) delegations: BTreeMap<String, Vec<DelegationGrant>>,
    /// Destination hashes by identity hash: sessions of that identity whose steering is
    /// refused. Kept apart from `delegations` so revoking a steering grant leaves them for
    /// a later grant.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) steering_exclusions: BTreeMap<String, BTreeSet<String>>,
    /// Set once this node's own identity was given its `this node` grant, or passed over
    /// because it is blocked, so an untrust or unblock of it is never undone at a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) self_trust_seeded: bool,
}

impl Default for TrustFile {
    fn default() -> Self {
        Self {
            version: TRUST_FILE_VERSION,
            identities: BTreeMap::new(),
            destinations: BTreeMap::new(),
            denied_destinations: BTreeMap::new(),
            blocked_identities: BTreeMap::new(),
            people: BTreeMap::new(),
            delegations: BTreeMap::new(),
            steering_exclusions: BTreeMap::new(),
            self_trust_seeded: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IdentityEntry {
    pub(super) added_at: Stamp,
    pub(super) last_seen_at: Stamp,
    /// Read from older files and moved into `people` on load; written only as the
    /// `this node` mark of this node's own grant, which is not a name.
    #[serde(default, skip_serializing_if = "is_not_self_label")]
    pub(super) label: Option<String>,
    pub(super) note: Option<String>,
    /// The `--identity` flag: every destination this identity announces is accepted.
    pub(super) all_destinations: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DestinationEntry {
    pub(super) identity: String,
    pub(super) added_at: Stamp,
    pub(super) last_seen_at: Stamp,
    /// Read from older files and moved into `people` on load; never written.
    #[serde(default, skip_serializing)]
    pub(super) label: Option<String>,
    pub(super) note: Option<String>,
    /// Set once this destination's name hash was seen under an identity other than
    /// `identity`. A current-version file written without it loads with it absent. A
    /// field added with a default stays inside the version, since a file without it reads
    /// as before; a change an older reader would misread bumps `TRUST_FILE_VERSION`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) key_changed: Option<KeyChanged>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KeyChanged {
    pub(super) seen_identity: String,
    pub(super) at: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OverlayEntry {
    pub(super) added_at: Stamp,
    pub(super) note: Option<String>,
}

/// Transparent, so a grant on disk is its tagged kind alone and a new kind adds a tag
/// without reshaping existing records; `DelegationKind` is what refuses an unknown field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent, deny_unknown_fields)]
pub(super) struct DelegationGrant {
    pub(super) kind: DelegationKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum DelegationKind {
    Steering {
        granted_at: Stamp,
        max_per_hour: Option<u32>,
    },
    /// The tag is consumed before the grant is read, so the grant's own
    /// `deny_unknown_fields` never sees `kind`.
    Work(WorkGrant),
}

/// Refuses in place, setting nothing aside, a list it cannot read at this version or with an entry to fix.
pub(super) fn parse_trust_file(path: &Path, text: &str) -> Result<TrustFile> {
    let mut file: TrustFile = TRUST_STORE
        .decode_versioned(text.as_bytes(), Format::Yaml)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                anyhow!(err).context(TRUST_STORE.unversioned_refusal(path, None))
            }
            Undecoded::Version(found) => anyhow!(TRUST_STORE.version_refusal(path, None, found)),
            Undecoded::Malformed(err) => anyhow!(err).context(format!(
                "Mesh trust list '{}' could not be parsed as version {TRUST_FILE_VERSION}. {}",
                path.display(),
                TRUST_STORE.remedy.sentence()
            )),
        })?;
    // An entry to fix is a key that is not canonical or a destination bound to an identity
    // the list does not hold.
    refuse_non_canonical_keys(path, &file)?;
    refuse_dangling_identities(path, &file)?;
    migrate_labels(&mut file);
    Ok(file)
}

/// Queries lower-case their inputs and look keys up verbatim, so a hand-edited key that is
/// not lower hex would never match and a deny or block written that way would be inert.
fn refuse_non_canonical_keys(path: &Path, file: &TrustFile) -> Result<()> {
    let hashes = file
        .identities
        .keys()
        .map(|hash| ("identities", hash))
        .chain(file.destinations.keys().map(|hash| ("destinations", hash)))
        .chain(
            file.destinations
                .values()
                .map(|entry| ("destinations.*.identity", &entry.identity)),
        )
        .chain(
            file.destinations
                .values()
                .filter_map(|entry| entry.key_changed.as_ref())
                .map(|mark| {
                    (
                        "destinations.*.key_changed.seen_identity",
                        &mark.seen_identity,
                    )
                }),
        )
        .chain(
            file.denied_destinations
                .keys()
                .map(|hash| ("denied_destinations", hash)),
        )
        .chain(
            file.blocked_identities
                .keys()
                .map(|hash| ("blocked_identities", hash)),
        )
        .chain(file.people.keys().map(|hash| ("people", hash)))
        .chain(file.people.values().flat_map(|person| {
            person
                .sessions
                .keys()
                .map(|hash| ("people.*.sessions", hash))
        }))
        .chain(file.delegations.keys().map(|hash| ("delegations", hash)))
        .chain(
            file.steering_exclusions
                .keys()
                .map(|hash| ("steering_exclusions", hash)),
        )
        .chain(file.steering_exclusions.values().flat_map(|destinations| {
            destinations
                .iter()
                .map(|hash| ("steering_exclusions.*", hash))
        }));
    for (section, hash) in hashes {
        if canonical_hash(hash).as_deref() != Some(hash.as_str()) {
            bail!(
                "Mesh trust list '{}' has a non-canonical hash '{hash}' under `{section}`: expected 32 lowercase hex characters. Fix the key, or move the file aside to start a fresh trust list.",
                path.display()
            );
        }
    }
    Ok(())
}

/// Every destination the store writes has its identity's record beside it, so a
/// destination bound to an identity the file does not list is a hand edit gone wrong.
fn refuse_dangling_identities(path: &Path, file: &TrustFile) -> Result<()> {
    for (destination, entry) in &file.destinations {
        if !file.identities.contains_key(&entry.identity) {
            bail!(
                "Mesh trust list '{}' binds session {destination} to user {} but has no such entry under `identities`. Fix the file, or move it aside to start a fresh trust list.",
                path.display(),
                entry.identity
            );
        }
    }
    Ok(())
}

fn is_not_self_label(label: &Option<String>) -> bool {
    label.as_deref() != Some(SELF_TRUST_LABEL)
}

/// Moves the labels an older file kept on its records into the people section, in memory
/// and idempotently: an identity's label becomes the owner's alias of the person, a
/// destination's the owner's alias of that session. The `this node` mark on this node's own
/// grant is not a name and stays where it is. An alias already in the people section wins
/// over a label. The next write persists the move.
pub(super) fn migrate_labels(file: &mut TrustFile) {
    let mut moves = Vec::new();
    for (identity, entry) in &mut file.identities {
        if entry.label.as_deref() == Some(SELF_TRUST_LABEL) {
            continue;
        }
        if let Some(label) = entry.label.take() {
            moves.push((identity.clone(), None, label));
        }
    }
    for (destination, entry) in &mut file.destinations {
        if let Some(label) = entry.label.take() {
            moves.push((entry.identity.clone(), Some(destination.clone()), label));
        }
    }
    for (identity, destination, label) in moves {
        if label.trim().is_empty() {
            continue;
        }
        let existing = file
            .people
            .get(&identity)
            .and_then(|person| match &destination {
                None => person.alias.as_ref(),
                Some(destination) => person
                    .sessions
                    .get(destination)
                    .and_then(|session| session.alias.as_ref()),
            });
        if existing.is_none() {
            people::set_name(
                &mut file.people,
                &identity,
                destination.as_deref(),
                Slot::Alias,
                Some(label),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::{fake_hash, t_epoch};
    use crate::mesh::trust::TRUST_TEXT_MAX_CHARS;
    use crate::mesh::work::constants::{WORK_PROFILE_MAX_CHARS, WORK_PROFILES_MAX};
    use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, UsdAmount};

    #[test]
    fn the_trust_file_header_is_ascii_comment_lines() {
        assert!(TRUST_FILE_HEADER.is_ascii());
        assert!(TRUST_FILE_HEADER.ends_with('\n'));
        for line in TRUST_FILE_HEADER.lines() {
            assert!(line.starts_with("# "), "{line:?}");
            assert!(line.len() <= 100, "{line:?}");
        }
        for section in [
            "`version`:",
            "`identities`:",
            "`destinations`:",
            "`denied_destinations`:",
            "`blocked_identities`:",
            "`people`:",
            "`delegations`:",
            "`steering_exclusions`:",
        ] {
            assert!(
                TRUST_FILE_HEADER.contains(&format!("# {section}")),
                "the header explains {section}"
            );
        }
        for key in [
            "added_at",
            "last_seen_at",
            "label",
            "note",
            "identity",
            "key_changed",
            "alias",
            "advertised",
            "sessions",
            "granted_at",
            "max_per_hour",
            "profiles",
            "overrides",
        ] {
            assert!(TRUST_FILE_HEADER.contains(key), "the header names {key}");
        }
    }

    fn with_delegations(grant: &str) -> String {
        format!(
            "version: {TRUST_FILE_VERSION}\nidentities: {{}}\ndestinations: {{}}\ndenied_destinations: {{}}\nblocked_identities: {{}}\ndelegations:\n  {}:\n  - {grant}\n",
            fake_hash(0x11)
        )
    }

    #[test]
    fn a_steering_grant_round_trips_through_the_file() {
        let mut file = TrustFile::default();
        file.delegations.insert(
            fake_hash(0x11),
            vec![DelegationGrant {
                kind: DelegationKind::Steering {
                    granted_at: Stamp::new(t_epoch(3_000)),
                    max_per_hour: Some(12),
                },
            }],
        );
        file.steering_exclusions
            .insert(fake_hash(0x11), BTreeSet::from([fake_hash(0x22)]));
        let yaml = serde_yaml::to_string(&file).unwrap();

        assert!(yaml.contains("kind: steering"), "{yaml}");
        assert_eq!(
            parse_trust_file(Path::new("trust.yaml"), &yaml).unwrap(),
            file
        );
    }

    #[test]
    fn an_unknown_field_inside_a_delegation_grant_is_refused() {
        let path = Path::new("trust.yaml");
        let known = with_delegations(
            "{kind: steering, granted_at: '1970-01-01T00:50:00Z', max_per_hour: null}",
        );
        parse_trust_file(path, &known).unwrap();

        let unknown = with_delegations(
            "{kind: steering, granted_at: '1970-01-01T00:50:00Z', max_per_hour: null, scope: all}",
        );
        let err = format!("{:#}", parse_trust_file(path, &unknown).unwrap_err());
        assert!(err.contains("scope"), "{err}");

        let work = with_delegations("{kind: work, granted_at: '1970-01-01T00:50:00Z'}");
        let parsed = parse_trust_file(path, &work).unwrap();
        assert!(matches!(
            parsed.delegations[&fake_hash(0x11)][..],
            [DelegationGrant {
                kind: DelegationKind::Work(_)
            }]
        ));

        let unknown_work = with_delegations(
            "{kind: work, granted_at: '1970-01-01T00:50:00Z', profiles: all, colour: red}",
        );
        let err = format!("{:#}", parse_trust_file(path, &unknown_work).unwrap_err());
        assert!(err.contains("colour"), "{err}");
    }

    fn work_grant(profiles: ProfileScope) -> WorkGrant {
        WorkGrant::new(
            profiles,
            BudgetOverrides {
                concurrency: Some(2),
                max_cost_usd_per_day: UsdAmount::new(1.5),
                ..BudgetOverrides::default()
            },
            Some("laptop".to_string()),
            Some("for the release".to_string()),
            t_epoch(4_000),
        )
    }

    #[test]
    fn a_work_grant_beside_a_steering_grant_round_trips_byte_for_byte() {
        let path = Path::new("trust.yaml");
        let mut file = TrustFile::default();
        file.delegations.insert(
            fake_hash(0x11),
            vec![
                DelegationGrant {
                    kind: DelegationKind::Steering {
                        granted_at: Stamp::new(t_epoch(3_000)),
                        max_per_hour: None,
                    },
                },
                DelegationGrant {
                    kind: DelegationKind::Work(work_grant(ProfileScope::Named(vec![
                        "coding".to_string(),
                        "review".to_string(),
                    ]))),
                },
            ],
        );
        file.delegations.insert(
            fake_hash(0x22),
            vec![DelegationGrant {
                kind: DelegationKind::Work(work_grant(ProfileScope::All)),
            }],
        );
        let yaml = serde_yaml::to_string(&file).unwrap();

        assert!(yaml.contains("kind: work"), "{yaml}");
        assert!(yaml.contains("profiles: all"), "{yaml}");
        let reloaded = parse_trust_file(path, &yaml).unwrap();
        assert_eq!(reloaded, file);
        assert_eq!(serde_yaml::to_string(&reloaded).unwrap(), yaml);
    }

    #[test]
    fn a_work_grant_over_its_caps_is_refused_at_load() {
        let path = Path::new("trust.yaml");
        let names = |count: usize| {
            (0..count)
                .map(|n| format!("p{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let at_caps = with_delegations(&format!(
            "{{kind: work, granted_at: '1970-01-01T00:50:00Z', profiles: [{}, {}], note: {}}}",
            names(WORK_PROFILES_MAX - 1),
            "x".repeat(WORK_PROFILE_MAX_CHARS),
            "n".repeat(TRUST_TEXT_MAX_CHARS)
        ));
        parse_trust_file(path, &at_caps).unwrap();

        for (grant, says) in [
            (
                format!("profiles: [{}]", names(WORK_PROFILES_MAX + 1)),
                "at most",
            ),
            (
                format!("profiles: [{}]", "x".repeat(WORK_PROFILE_MAX_CHARS + 1)),
                "longer than",
            ),
            (
                format!("label: {}", "l".repeat(TRUST_TEXT_MAX_CHARS + 1)),
                "label",
            ),
            (
                format!("note: {}", "n".repeat(TRUST_TEXT_MAX_CHARS + 1)),
                "note",
            ),
        ] {
            let text = with_delegations(&format!(
                "{{kind: work, granted_at: '1970-01-01T00:50:00Z', {grant}}}"
            ));
            let err = format!("{:#}", parse_trust_file(path, &text).unwrap_err());
            assert!(err.contains(says), "{err}");
        }
    }

    #[test]
    fn a_non_canonical_hash_in_the_steering_sections_is_refused() {
        let path = Path::new("trust.yaml");
        let upper = fake_hash(0xab).to_ascii_uppercase();
        let bad_key = format!(
            "version: {TRUST_FILE_VERSION}\nsteering_exclusions:\n  {upper}: [{}]\n",
            fake_hash(0x22)
        );
        let bad_destination = format!(
            "version: {TRUST_FILE_VERSION}\nsteering_exclusions:\n  {}: [{upper}]\n",
            fake_hash(0x22)
        );
        let bad_grant = with_delegations(
            "{kind: steering, granted_at: '1970-01-01T00:50:00Z', max_per_hour: 1}",
        )
        .replace(&fake_hash(0x11), &upper);
        for text in [bad_key, bad_destination, bad_grant] {
            let err = parse_trust_file(path, &text).unwrap_err().to_string();
            assert!(err.contains("non-canonical hash"), "{err}");
        }
    }
}
