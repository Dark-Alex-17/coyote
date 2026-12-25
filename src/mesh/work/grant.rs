//! A work grant: which profiles an identity may run tasks under and the budget it runs
//! within, whether this node accepts work from that identity, and the words an owner is
//! shown at the moment of granting (spec section 3).

use super::constants::{WORK_PROFILE_MAX_CHARS, WORK_PROFILES_MAX};
use crate::mesh::announce::is_control_or_invisible;
use crate::mesh::trust::{TRUST_TEXT_MAX_CHARS, TrustStore};
use crate::mesh::{parse_rfc3339, rfc3339_utc};

use serde::de::{self, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One identity's grant to run work on this node. `label` and `note` are the owner's own
/// and are never shown to a peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkGrant {
    #[serde(default)]
    pub profiles: ProfileScope,
    #[serde(default)]
    pub overrides: BudgetOverrides,
    #[serde(
        default,
        deserialize_with = "capped_label",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "capped_note",
        skip_serializing_if = "Option::is_none"
    )]
    pub note: Option<String>,
    /// Whole seconds, so a grant compares equal to its reloaded self.
    #[serde(with = "rfc3339_seconds")]
    pub granted_at: SystemTime,
}

impl WorkGrant {
    /// Floors `granted_at` to the second.
    pub(crate) fn new(
        profiles: ProfileScope,
        overrides: BudgetOverrides,
        label: Option<String>,
        note: Option<String>,
        granted_at: SystemTime,
    ) -> Self {
        Self {
            profiles,
            overrides,
            label,
            note,
            granted_at: floor_to_second(granted_at),
        }
    }

    pub(crate) fn covers(&self, name: &str) -> bool {
        self.profiles.covers(name)
    }
}

fn floor_to_second(at: SystemTime) -> SystemTime {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn capped_label<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    capped_text("label", deserializer)
}

fn capped_note<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    capped_text("note", deserializer)
}

/// The cap the trust list puts on every label and note.
fn capped_text<'de, D: Deserializer<'de>>(
    field: &str,
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    if text
        .as_ref()
        .is_some_and(|text| text.chars().count() > TRUST_TEXT_MAX_CHARS)
    {
        return Err(de::Error::custom(format!(
            "the {field} is longer than {TRUST_TEXT_MAX_CHARS} characters"
        )));
    }
    Ok(text)
}

/// RFC 3339 UTC seconds on disk. Parsing happens at load, so a hand-edited value that is
/// not a timestamp fails the whole load instead of one query.
mod rfc3339_seconds {
    use super::{
        Deserialize, Deserializer, Serializer, SystemTime, de, floor_to_second, parse_rfc3339,
        rfc3339_utc,
    };

    pub(super) fn serialize<S: Serializer>(
        at: &SystemTime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&rfc3339_utc(*at))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SystemTime, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_rfc3339(&text)
            .map(floor_to_second)
            .ok_or_else(|| de::Error::custom(format!("'{text}' is not an RFC 3339 timestamp")))
    }
}

const ALL_PROFILES: &str = "all";

/// The profiles a grant covers: `all` on disk, or a list of profile names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ProfileScope {
    #[default]
    All,
    Named(Vec<String>),
}

impl ProfileScope {
    pub(crate) fn covers(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Named(names) => names.iter().any(|named| named == name),
        }
    }
}

impl Serialize for ProfileScope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str(ALL_PROFILES),
            Self::Named(names) => names.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ProfileScope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ScopeVisitor;

        impl<'de> Visitor<'de> for ScopeVisitor {
            type Value = ProfileScope;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "`{ALL_PROFILES}` or a list of profile names")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<ProfileScope, E> {
                if text == ALL_PROFILES {
                    Ok(ProfileScope::All)
                } else {
                    Err(E::invalid_value(Unexpected::Str(text), &self))
                }
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ProfileScope, A::Error> {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    if names.len() == WORK_PROFILES_MAX {
                        return Err(de::Error::custom(format!(
                            "a grant names at most {WORK_PROFILES_MAX} profiles"
                        )));
                    }
                    if name.chars().count() > WORK_PROFILE_MAX_CHARS {
                        return Err(de::Error::custom(format!(
                            "a profile name is longer than {WORK_PROFILE_MAX_CHARS} characters"
                        )));
                    }
                    if name.chars().any(is_control_or_invisible) {
                        return Err(de::Error::custom(
                            "a profile name holds a control or invisible character",
                        ));
                    }
                    names.push(name);
                }
                Ok(ProfileScope::Named(names))
            }
        }

        deserializer.deserialize_any(ScopeVisitor)
    }
}

/// Budget limits this grant sets in place of the worker's defaults; absent keeps the
/// default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetOverrides {
    /// 0 is unlimited; absent is the default of 1, applied where tasks are scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queued: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd_per_day: Option<UsdAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_secs: Option<u64>,
}

/// US dollars, finite and not negative.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UsdAmount(f64);

// Sound because construction refuses NaN, the one f64 that is not equal to itself.
impl Eq for UsdAmount {}

impl UsdAmount {
    pub(crate) fn new(dollars: f64) -> Option<Self> {
        (dollars.is_finite() && dollars >= 0.0).then_some(Self(dollars))
    }

    pub(crate) fn dollars(self) -> f64 {
        self.0
    }
}

impl Serialize for UsdAmount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for UsdAmount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dollars = f64::deserialize(deserializer)?;
        Self::new(dollars).ok_or_else(|| {
            de::Error::custom(format!(
                "{dollars} is not a dollar amount: it must be finite and not negative"
            ))
        })
    }
}

/// Whether this node takes work from an identity. Whether the grant covers the profile a
/// task names is judged after the task is acknowledged, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Acceptance {
    Accept(WorkGrant),
    NotAccepting(Why),
}

/// Why this node does not take work from an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    WorkOff,
    DestinationNotTrusted,
    NoGrant,
}

impl Why {
    /// Owner-facing, shown as "inert: <text>".
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::WorkOff => "work is turned off here",
            Self::DestinationNotTrusted => "the destination is not trusted",
            Self::NoGrant => "the identity holds no work grant",
        }
    }
}

/// The first check that fails, in order: work enabled, destination trusted, grant held.
pub(crate) fn acceptance(
    enabled: bool,
    destination_trusted: bool,
    grant: Option<WorkGrant>,
) -> Acceptance {
    if !enabled {
        return Acceptance::NotAccepting(Why::WorkOff);
    }
    if !destination_trusted {
        return Acceptance::NotAccepting(Why::DestinationNotTrusted);
    }
    match grant {
        Some(grant) => Acceptance::Accept(grant),
        None => Acceptance::NotAccepting(Why::NoGrant),
    }
}

/// `acceptance` judged against the trust list as it is on disk now, so a grant another
/// process wrote counts at once. A later check is not made once an earlier one fails.
pub(crate) fn work_acceptance(
    store: &TrustStore,
    identity: &str,
    destination: &str,
    enabled: bool,
) -> Acceptance {
    let trusted = enabled && store.is_trusted_destination(identity, destination);
    let grant = if trusted {
        store.work_grant(identity)
    } else {
        None
    };
    acceptance(enabled, trusted, grant)
}

/// Each grant holder, by the name the owner knows them by, beside the profiles its grant
/// names. An `all` grant names none, so it never holds a profile in use.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no caller until a command edits the worker profiles"
    )
)]
pub(crate) fn granted_profile_names(store: &TrustStore) -> Vec<(String, Vec<String>)> {
    store
        .work_grants()
        .into_iter()
        .map(|held| {
            let names = match held.grant.profiles {
                ProfileScope::All => Vec::new(),
                ProfileScope::Named(names) => names,
            };
            (held.holder, names)
        })
        .collect()
}

/// What a work grant is, shown to the owner at the moment of granting.
pub(crate) const WORK_GRANT_WARNING: &str = "Their sessions, whatever model drives them and however it was prompted, will have their instructions run on this machine under the profiles this grant covers, inside whatever isolation those profiles give.";

pub(crate) const UNSANDBOXED_PROFILE_WARNING: &str = "At least one profile this grant covers has sandbox: false: its tasks run directly on this machine, with your user's access to files, network and credentials, and no sandbox at all.";

/// The warning for one grant, the same words in every interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantWarning {
    /// The covered profiles with `sandbox: false`, in the order given.
    pub unsandboxed: Vec<String>,
}

impl GrantWarning {
    pub(crate) fn lines(&self) -> Vec<&'static str> {
        let mut lines = vec![WORK_GRANT_WARNING];
        if !self.unsandboxed.is_empty() {
            lines.push(UNSANDBOXED_PROFILE_WARNING);
        }
        lines
    }
}

/// `profiles` pairs each profile name with whether it is sandboxed.
pub(crate) fn grant_warning(grant: &WorkGrant, profiles: &[(&str, bool)]) -> GrantWarning {
    GrantWarning {
        unsandboxed: profiles
            .iter()
            .filter(|(name, sandboxed)| !sandboxed && grant.covers(name))
            .map(|(name, _)| name.to_string())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mesh::test_support::{TempDir, fake_hash};
    use crate::mesh::trust::TRUST_FILE_VERSION;
    use crate::mesh::work::profile_edit::{self, EditError};
    use std::fs;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn grant(profiles: ProfileScope) -> WorkGrant {
        WorkGrant::new(
            profiles,
            BudgetOverrides::default(),
            None,
            None,
            at(1_700_000_000),
        )
    }

    fn named(names: &[&str]) -> ProfileScope {
        ProfileScope::Named(names.iter().map(|name| name.to_string()).collect())
    }

    #[test]
    fn all_covers_every_name_and_named_only_its_list() {
        let all = grant(ProfileScope::All);
        assert!(all.covers("coding"));
        assert!(all.covers(""));
        let listed = grant(named(&["coding", "review"]));
        assert!(listed.covers("coding"));
        assert!(listed.covers("review"));
        assert!(!listed.covers("research"));
        assert!(!listed.covers("Coding"));
        assert!(!grant(named(&[])).covers("coding"));
        assert_eq!(ProfileScope::default(), ProfileScope::All);
    }

    #[test]
    fn new_floors_granted_at_to_the_second() {
        let floored = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            None,
            None,
            at(1_700_000_000) + Duration::from_millis(999),
        );
        assert_eq!(floored.granted_at, at(1_700_000_000));
    }

    #[test]
    fn a_fractional_granted_at_reads_floored_and_reloads_equal() {
        let read: WorkGrant = serde_yaml::from_str("granted_at: 2023-11-14T22:13:20.5Z\n").unwrap();
        assert_eq!(read.granted_at, at(1_700_000_000));
        let text = serde_yaml::to_string(&read).unwrap();
        assert_eq!(serde_yaml::from_str::<WorkGrant>(&text).unwrap(), read);
    }

    #[test]
    fn work_off_beats_an_untrusted_destination_which_beats_no_grant() {
        let held = grant(ProfileScope::All);
        for (trusted, grant) in [
            (false, None),
            (true, None),
            (false, Some(held.clone())),
            (true, Some(held.clone())),
        ] {
            assert_eq!(
                acceptance(false, trusted, grant),
                Acceptance::NotAccepting(Why::WorkOff)
            );
        }
        for grant in [None, Some(held.clone())] {
            assert_eq!(
                acceptance(true, false, grant),
                Acceptance::NotAccepting(Why::DestinationNotTrusted)
            );
        }
        assert_eq!(
            acceptance(true, true, None),
            Acceptance::NotAccepting(Why::NoGrant)
        );
    }

    #[test]
    fn all_checks_passing_accepts_with_the_grant_held() {
        let held = grant(named(&["coding"]));
        assert_eq!(
            acceptance(true, true, Some(held.clone())),
            Acceptance::Accept(held)
        );
    }

    #[test]
    fn each_why_reads_differently() {
        let texts = [Why::WorkOff, Why::DestinationNotTrusted, Why::NoGrant].map(Why::text);
        assert!(texts.iter().all(|text| !text.is_empty()));
        assert_ne!(texts[0], texts[1]);
        assert_ne!(texts[1], texts[2]);
        assert_ne!(texts[0], texts[2]);
    }

    #[test]
    fn a_grant_over_sandboxed_profiles_warns_with_the_grant_text_alone() {
        let warning = grant_warning(
            &grant(ProfileScope::All),
            &[("coding", true), ("review", true)],
        );
        assert!(warning.unsandboxed.is_empty());
        assert_eq!(warning.lines(), [WORK_GRANT_WARNING]);
        assert_eq!(
            grant_warning(&grant(ProfileScope::All), &[]).lines(),
            [WORK_GRANT_WARNING]
        );
    }

    #[test]
    fn one_unsandboxed_covered_profile_adds_the_unsandboxed_text() {
        let warning = grant_warning(
            &grant(ProfileScope::All),
            &[("coding", true), ("shell", false)],
        );
        assert_eq!(warning.unsandboxed, ["shell"]);
        assert_eq!(
            warning.lines(),
            [WORK_GRANT_WARNING, UNSANDBOXED_PROFILE_WARNING]
        );
    }

    #[test]
    fn several_unsandboxed_covered_profiles_add_the_unsandboxed_text_once() {
        let warning = grant_warning(
            &grant(named(&["shell", "coding", "host"])),
            &[("shell", false), ("coding", true), ("host", false)],
        );
        assert_eq!(warning.unsandboxed, ["shell", "host"]);
        assert_eq!(
            warning.lines(),
            [WORK_GRANT_WARNING, UNSANDBOXED_PROFILE_WARNING]
        );
    }

    #[test]
    fn an_unsandboxed_profile_the_grant_does_not_cover_adds_nothing() {
        let warning = grant_warning(
            &grant(named(&["coding"])),
            &[("coding", true), ("shell", false)],
        );
        assert!(warning.unsandboxed.is_empty());
        assert_eq!(warning.lines(), [WORK_GRANT_WARNING]);
    }

    #[test]
    fn label_and_note_never_reach_a_why_or_the_warning() {
        let label = "owner-only-label-text";
        let note = "owner-only-note-text";
        let held = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            Some(label.to_string()),
            Some(note.to_string()),
            at(1_700_000_000),
        );
        let warning = grant_warning(&held, &[("shell", false)]);
        let mut shown: Vec<String> = [Why::WorkOff, Why::DestinationNotTrusted, Why::NoGrant]
            .map(|why| why.text().to_string())
            .to_vec();
        shown.extend(warning.lines().iter().map(|line| line.to_string()));
        shown.push(format!("{warning:?}"));
        for text in shown {
            assert!(!text.contains(label) && !text.contains(note), "{text}");
        }
    }

    #[test]
    fn a_grant_with_only_granted_at_reads_with_defaults() {
        let read: WorkGrant = serde_yaml::from_str("granted_at: 2023-11-14T22:13:20Z\n").unwrap();
        assert_eq!(read, grant(ProfileScope::All));
        assert_eq!(read.overrides, BudgetOverrides::default());
        assert_eq!((read.label, read.note), (None, None));
    }

    #[test]
    fn a_full_grant_round_trips() {
        let full = WorkGrant::new(
            named(&["coding", "review"]),
            BudgetOverrides {
                concurrency: Some(0),
                max_queued: Some(2),
                max_tokens_per_day: Some(500_000),
                max_cost_usd_per_day: UsdAmount::new(2.5),
                run_timeout_secs: Some(900),
            },
            Some("Bea's laptop".to_string()),
            Some("for the release".to_string()),
            at(1_700_000_000),
        );
        let text = serde_yaml::to_string(&full).unwrap();
        assert!(text.contains("- coding\n"), "{text}");
        assert_eq!(serde_yaml::from_str::<WorkGrant>(&text).unwrap(), full);
        assert_eq!(
            full.overrides.max_cost_usd_per_day.map(UsdAmount::dollars),
            Some(2.5)
        );

        let minimal = grant(ProfileScope::All);
        let text = serde_yaml::to_string(&minimal).unwrap();
        assert!(text.contains("profiles: all\n"), "{text}");
        assert!(!text.contains("label") && !text.contains("note"), "{text}");
        assert_eq!(serde_yaml::from_str::<WorkGrant>(&text).unwrap(), minimal);
    }

    #[test]
    fn unknown_keys_and_scopes_are_refused() {
        for text in [
            "granted_at: 2023-11-14T22:13:20Z\ncolour: red\n",
            "granted_at: 2023-11-14T22:13:20Z\noverrides:\n  burst: 2\n",
            "granted_at: 2023-11-14T22:13:20Z\nprofiles: some\n",
            "granted_at: 2023-11-14T22:13:20Z\nprofiles: 3\n",
        ] {
            assert!(serde_yaml::from_str::<WorkGrant>(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_cost_that_is_negative_or_not_finite_is_refused() {
        for cost in ["-1.0", ".nan", ".inf", "-.inf"] {
            let text = format!(
                "granted_at: 2023-11-14T22:13:20Z\noverrides:\n  max_cost_usd_per_day: {cost}\n"
            );
            assert!(serde_yaml::from_str::<WorkGrant>(&text).is_err(), "{text}");
        }
        assert_eq!(UsdAmount::new(0.0).map(UsdAmount::dollars), Some(0.0));
        assert_eq!(UsdAmount::new(-0.5), None);
        assert_eq!(UsdAmount::new(f64::NAN), None);
    }

    #[test]
    fn a_granted_at_that_is_not_a_timestamp_is_refused() {
        for text in [
            "granted_at: yesterday\n",
            "granted_at: 1700000000\n",
            "profiles: all\n",
        ] {
            assert!(serde_yaml::from_str::<WorkGrant>(text).is_err(), "{text}");
        }
    }

    #[test]
    fn profile_lists_and_names_past_their_caps_are_refused() {
        let names = |count: usize| {
            (0..count)
                .map(|n| format!("p{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let text = |profiles: String| {
            format!("granted_at: 2023-11-14T22:13:20Z\nprofiles: [{profiles}]\n")
        };
        let full = serde_yaml::from_str::<WorkGrant>(&text(names(WORK_PROFILES_MAX))).unwrap();
        assert!(
            matches!(full.profiles, ProfileScope::Named(listed) if listed.len() == WORK_PROFILES_MAX)
        );

        let err = serde_yaml::from_str::<WorkGrant>(&text(names(WORK_PROFILES_MAX + 1)))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("at most {WORK_PROFILES_MAX} profiles")),
            "{err}"
        );
        let long = "x".repeat(WORK_PROFILE_MAX_CHARS + 1);
        let err = serde_yaml::from_str::<WorkGrant>(&text(long))
            .unwrap_err()
            .to_string();
        assert!(err.contains("longer than"), "{err}");
    }

    #[test]
    fn a_profile_name_with_a_control_or_invisible_character_is_refused_at_load() {
        for name in ["\"cod\\u0007ing\"", "\"cod\\u200bing\"", "\"cod\\u202eing\""] {
            let text = format!("granted_at: 2023-11-14T22:13:20Z\nprofiles: [{name}]\n");
            let err = serde_yaml::from_str::<WorkGrant>(&text)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("control or invisible character"),
                "{name}: {err}"
            );
        }
    }

    /// A trust list holding `identities`, each with an owner alias, opened as a store.
    fn store_knowing(tmp: &TempDir, identities: &[(&str, &str)]) -> TrustStore {
        let ts = "2023-11-14T22:13:20Z";
        let mut yaml = format!("version: {TRUST_FILE_VERSION}\nidentities:\n");
        for (identity, _) in identities {
            yaml.push_str(&format!(
                "  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n    all_destinations: false\n"
            ));
        }
        fs::create_dir_all(tmp.path.join("mesh")).unwrap();
        fs::write(tmp.path.join("mesh").join("trust.yaml"), yaml).unwrap();
        let store = TrustStore::open(&tmp.path).unwrap();
        for (identity, alias) in identities {
            store.set_person_alias(identity, Some(alias), &[]).unwrap();
        }
        store
    }

    #[test]
    fn granted_profile_names_lists_named_grants_and_drives_the_in_use_refusal() {
        let tmp = TempDir::new("grant-profile-names");
        let (alice, bob, carol) = (fake_hash(0x11), fake_hash(0x22), fake_hash(0x33));
        let store = store_knowing(&tmp, &[(&alice, "alice"), (&bob, "bob"), (&carol, "carol")]);
        store
            .set_work_grant(&alice, grant(named(&["coding", "review"])))
            .unwrap();
        store
            .set_work_grant(&bob, grant(ProfileScope::All))
            .unwrap();

        let names = granted_profile_names(&store);

        assert_eq!(
            names,
            [
                (
                    "alice".to_string(),
                    vec!["coding".to_string(), "review".to_string()]
                ),
                ("bob".to_string(), Vec::new()),
            ]
        );

        let worker = Config::load_from_str(
            "mesh:\n  worker:\n    enabled: true\n    profiles:\n    - name: coding\n      macro: [\"Code {{r}}\"]\n      params:\n        r: {type: str}\n    - name: research\n      macro: [\"Research {{r}}\"]\n      params:\n        r: {type: str}\n",
        )
        .unwrap()
        .mesh
        .worker;
        let in_use = EditError::ProfileInUse {
            profile: "coding".to_string(),
            grants: vec!["alice".to_string()],
        };
        assert_eq!(
            profile_edit::remove(&worker, "coding", &names).unwrap_err(),
            in_use
        );
        assert_eq!(
            profile_edit::rename(&worker, "coding", "code", &names).unwrap_err(),
            in_use
        );
        assert!(profile_edit::remove(&worker, "research", &names).is_ok());
    }
}
