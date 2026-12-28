//! The `work` sub-map of a status card (spec section 5): built from the profile descriptors
//! a requester's grant covers and kept within `WORK_CARD_MAX_BYTES`, and read from a
//! peer's card by the receiver rules.

use super::constants::{
    WORK_CARD_MAX_BYTES, WORK_PARAM_NAME_MAX_CHARS, WORK_PARAM_VALUE_MAX_CHARS,
    WORK_PARAM_VALUES_MAX, WORK_PARAMS_MAX, WORK_PROFILE_MAX_CHARS, WORK_PROFILES_MAX,
};
use super::fields::{ParamDescriptor, ParamType, ProfileDescriptor};
use crate::mesh::text::display_text;
use crate::mesh::wire::{Dupes, MapBuilder, MapReader};

use rmpv::Value;

const WORK_KEY: &str = "work";

/// The card's `work` entry for `profiles`, `None` when none can be listed.
pub(crate) fn work_card_field(profiles: &[ProfileDescriptor]) -> Option<(String, Value)> {
    card_preview(profiles)
        .work
        .map(|work| (WORK_KEY.to_string(), work))
}

/// What a card built from a list of profiles would carry, and what it leaves out.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WorkCardPreview {
    pub work: Option<Value>,
    /// Listed profiles whose params were left out to fit `WORK_CARD_MAX_BYTES`.
    pub params_dropped: Vec<String>,
}

/// Lists at most `WORK_PROFILES_MAX` profiles, skipping any whose name `display_text`
/// would change, and leaves out `params` from the last listed profile backward until
/// the map fits.
pub(crate) fn card_preview(profiles: &[ProfileDescriptor]) -> WorkCardPreview {
    let listed: Vec<&ProfileDescriptor> = profiles
        .iter()
        .filter(|profile| shows_as_written(&profile.name, WORK_PROFILE_MAX_CHARS))
        .take(WORK_PROFILES_MAX)
        .collect();
    if listed.is_empty() {
        return WorkCardPreview::default();
    }
    let mut with_params: Vec<bool> = listed.iter().map(|p| p.params.is_some()).collect();
    let mut work = work_map(&listed, &with_params);
    for at in (0..listed.len()).rev() {
        if packed_len(&work) <= WORK_CARD_MAX_BYTES {
            break;
        }
        if with_params[at] {
            with_params[at] = false;
            work = work_map(&listed, &with_params);
        }
    }
    let params_dropped = listed
        .iter()
        .zip(&with_params)
        .filter(|(profile, kept)| profile.params.is_some() && !**kept)
        .map(|(profile, _)| profile.name.clone())
        .collect();
    WorkCardPreview {
        work: Some(work),
        params_dropped,
    }
}

fn work_map(listed: &[&ProfileDescriptor], with_params: &[bool]) -> Value {
    let profiles = listed
        .iter()
        .zip(with_params)
        .map(|(profile, with_params)| profile_map(profile, *with_params))
        .collect();
    let mut work = MapBuilder::default();
    work.push("profiles", Value::Array(profiles));
    work.finish()
}

fn profile_map(profile: &ProfileDescriptor, with_params: bool) -> Value {
    let mut map = MapBuilder::default();
    map.push("name", profile.name.as_str());
    if profile.default {
        map.push("default", true);
    }
    if with_params && let Some(params) = &profile.params {
        map.push(
            "params",
            Value::Array(params.iter().map(param_map).collect()),
        );
    }
    map.finish()
}

fn param_map(param: &ParamDescriptor) -> Value {
    let mut map = MapBuilder::default();
    map.push("name", param.name.as_str());
    map.push("type", type_name(param.kind));
    if param.required {
        map.push("required", true);
    }
    map.push_opt("max_chars", param.max_chars);
    map.push_opt(
        "values",
        param.values.as_ref().map(|values| {
            Value::Array(
                values
                    .iter()
                    .map(|value| Value::from(value.as_str()))
                    .collect(),
            )
        }),
    );
    if param.pattern {
        map.push("pattern", true);
    }
    map.finish()
}

fn type_name(kind: ParamType) -> &'static str {
    match kind {
        ParamType::Str => "str",
        ParamType::Uint => "uint",
        ParamType::Bool => "bool",
    }
}

fn param_type(name: &str) -> Option<ParamType> {
    [ParamType::Str, ParamType::Uint, ParamType::Bool]
        .into_iter()
        .find(|kind| type_name(*kind) == name)
}

/// Whether `text` is an identifier `display_text` leaves exactly as written: not blank,
/// within `max_chars`, and with nothing for cleaning to change.
fn shows_as_written(text: &str, max_chars: usize) -> bool {
    display_text(text, max_chars).as_deref() == Some(text)
}

fn packed_len(value: &Value) -> usize {
    let mut packed = Vec::new();
    match rmpv::encode::write_value(&mut packed, value) {
        Ok(()) => packed.len(),
        Err(_) => usize::MAX,
    }
}

/// The profiles a peer's card offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkOffer {
    pub profiles: Vec<ProfileDescriptor>,
}

impl WorkOffer {
    /// `None` when `work` must be read as absent: not a map, or over `WORK_CARD_MAX_BYTES`
    /// as rmpv encodes it. Anything inside the map only skips an entry or leaves a
    /// profile's params undescribed. Of a key sent more than once, the first occurrence is
    /// the value, as in every wire map outside the envelope and `fields`. A nil reads as
    /// the key's absence, so a nil required key is missing.
    pub(crate) fn from_value(work: &Value) -> Option<Self> {
        let Some(fields) = MapReader::of(work, Dupes::FirstWins) else {
            debug!("Mesh status card `work` is not a map; read as absent");
            return None;
        };
        if packed_len(work) > WORK_CARD_MAX_BYTES {
            debug!("Mesh status card `work` is over {WORK_CARD_MAX_BYTES} bytes; read as absent");
            return None;
        }
        let profiles = match fields.array("profiles") {
            None => Vec::new(),
            Some(Err(_)) => {
                debug!("Mesh status card `work.profiles` is not a list; read as empty");
                Vec::new()
            }
            Some(Ok(entries)) => read_profiles(entries),
        };
        Some(Self { profiles })
    }
}

fn read_profiles(entries: &[Value]) -> Vec<ProfileDescriptor> {
    let mut profiles: Vec<ProfileDescriptor> = Vec::new();
    for entry in entries.iter().take(WORK_PROFILES_MAX) {
        let Some(profile) = read_profile(entry) else {
            debug!("Mesh status card `work.profiles` entry is not a valid profile; skipped");
            continue;
        };
        if profiles.iter().any(|kept| kept.name == profile.name) {
            debug!("Mesh status card `work.profiles` entry repeats an earlier name; skipped");
            continue;
        }
        profiles.push(profile);
    }
    if profiles.iter().filter(|profile| profile.default).count() > 1 {
        debug!("Mesh status card `work.profiles` marks more than one default; none kept");
        for profile in &mut profiles {
            profile.default = false;
        }
    }
    profiles
}

fn read_profile(entry: &Value) -> Option<ProfileDescriptor> {
    let fields = MapReader::of(entry, Dupes::FirstWins)?;
    let name = fields
        .str("name")?
        .ok()
        .filter(|name| shows_as_written(name, WORK_PROFILE_MAX_CHARS))?;
    let params = match fields.array("params") {
        None => None,
        Some(params) => {
            let params = params.ok().and_then(read_params);
            if params.is_none() {
                debug!("Mesh status card `work.profiles` entry params are not valid; undescribed");
            }
            params
        }
    };
    Some(ProfileDescriptor {
        name: name.to_string(),
        default: fields.bool("default") == Some(Ok(true)),
        params,
    })
}

/// `None` unless every entry is a valid param descriptor with a name of its own.
fn read_params(entries: &[Value]) -> Option<Vec<ParamDescriptor>> {
    if entries.len() > WORK_PARAMS_MAX {
        return None;
    }
    let mut params: Vec<ParamDescriptor> = Vec::with_capacity(entries.len());
    for entry in entries {
        let param = read_param(entry)?;
        if params.iter().any(|earlier| earlier.name == param.name) {
            return None;
        }
        params.push(param);
    }
    Some(params)
}

fn read_param(entry: &Value) -> Option<ParamDescriptor> {
    let fields = MapReader::of(entry, Dupes::FirstWins)?;
    let name = fields
        .str("name")?
        .ok()
        .filter(|name| shows_as_written(name, WORK_PARAM_NAME_MAX_CHARS))?;
    let kind = param_type(fields.str("type")?.ok()?)?;
    let required = fields.bool("required").transpose().ok()?;
    let max_chars = fields.u64("max_chars").transpose().ok()?;
    let values = match fields.array("values").transpose().ok()? {
        None => None,
        Some(values) => Some(read_values(values)?),
    };
    let pattern = fields.bool("pattern").transpose().ok()?;
    if kind != ParamType::Str && (max_chars.is_some() || values.is_some() || pattern.is_some()) {
        return None;
    }
    Some(ParamDescriptor {
        name: name.to_string(),
        kind,
        required: required.unwrap_or(false),
        max_chars,
        values,
        pattern: pattern.unwrap_or(false),
    })
}

fn read_values(entries: &[Value]) -> Option<Vec<String>> {
    if entries.is_empty() || entries.len() > WORK_PARAM_VALUES_MAX {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .filter(|value| shows_as_written(value, WORK_PARAM_VALUE_MAX_CHARS))
                .map(str::to_string)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::non_utf8_str;
    use crate::source_scan;
    use std::path::Path;

    fn map(entries: Vec<(&str, Value)>) -> Value {
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (Value::from(key), value))
                .collect(),
        )
    }

    fn work(profiles: Vec<Value>) -> Value {
        map(vec![("profiles", Value::Array(profiles))])
    }

    fn profiles_of(entries: Vec<Value>) -> Vec<ProfileDescriptor> {
        WorkOffer::from_value(&work(entries)).unwrap().profiles
    }

    fn named(name: &str) -> Value {
        map(vec![("name", Value::from(name))])
    }

    /// The params of a lone profile `p` that lists `params`.
    fn params_of(params: Value) -> Option<Vec<ParamDescriptor>> {
        let mut profiles = profiles_of(vec![map(vec![
            ("name", Value::from("p")),
            ("params", params),
        ])]);
        assert_eq!(profiles.len(), 1, "the profile is kept");
        profiles.remove(0).params
    }

    fn param_of(entries: Vec<(&str, Value)>) -> Option<Vec<ParamDescriptor>> {
        params_of(Value::Array(vec![map(entries)]))
    }

    fn profile(name: &str, params: Option<Vec<ParamDescriptor>>) -> ProfileDescriptor {
        ProfileDescriptor {
            name: name.to_string(),
            default: false,
            params,
        }
    }

    fn param(name: &str, kind: ParamType) -> ParamDescriptor {
        ParamDescriptor {
            name: name.to_string(),
            kind,
            required: false,
            max_chars: None,
            values: None,
            pattern: false,
        }
    }

    fn appendix_d_work() -> Value {
        work(vec![map(vec![
            ("name", Value::from("coding")),
            ("default", Value::from(true)),
            (
                "params",
                Value::Array(vec![
                    map(vec![
                        ("name", Value::from("repo")),
                        ("type", Value::from("str")),
                        ("required", Value::from(true)),
                        ("max_chars", Value::from(200u64)),
                        ("pattern", Value::from(true)),
                    ]),
                    map(vec![
                        ("name", Value::from("ref")),
                        ("type", Value::from("str")),
                        ("max_chars", Value::from(64u64)),
                    ]),
                ]),
            ),
        ])])
    }

    fn appendix_d_profiles() -> Vec<ProfileDescriptor> {
        vec![ProfileDescriptor {
            name: "coding".to_string(),
            default: true,
            params: Some(vec![
                ParamDescriptor {
                    required: true,
                    max_chars: Some(200),
                    pattern: true,
                    ..param("repo", ParamType::Str)
                },
                ParamDescriptor {
                    max_chars: Some(64),
                    ..param("ref", ParamType::Str)
                },
            ]),
        }]
    }

    #[test]
    fn the_appendix_d_card_parses_and_re_emits_to_an_equal_value() {
        let offer = WorkOffer::from_value(&appendix_d_work()).unwrap();
        assert_eq!(offer.profiles, appendix_d_profiles());
        let (key, value) = work_card_field(&offer.profiles).unwrap();
        assert_eq!(key, "work");
        assert_eq!(value, appendix_d_work());
    }

    #[test]
    fn an_empty_list_has_no_work_field() {
        assert_eq!(work_card_field(&[]), None);
        assert_eq!(card_preview(&[]), WorkCardPreview::default());
    }

    #[test]
    fn type_names_match_the_serde_spelling() {
        for kind in [ParamType::Str, ParamType::Uint, ParamType::Bool] {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::from(type_name(kind))
            );
            assert_eq!(param_type(type_name(kind)), Some(kind));
        }
    }

    /// Profiles with values strings padded so the map with every param kept packs to
    /// exactly `target` bytes; each char added to a value under 31 chars adds one byte.
    fn padded(target: usize) -> Vec<ProfileDescriptor> {
        let mut profiles: Vec<ProfileDescriptor> = (0..WORK_PROFILES_MAX)
            .map(|at| {
                let params = (0..2)
                    .map(|n| ParamDescriptor {
                        values: Some(vec!["a".to_string(); WORK_PARAM_VALUES_MAX]),
                        ..param(&format!("q{n}"), ParamType::Str)
                    })
                    .collect();
                profile(&format!("p{at}"), Some(params))
            })
            .collect();
        let mut short = target - full_len(&profiles);
        for value in profiles
            .iter_mut()
            .flat_map(|profile| profile.params.iter_mut().flatten())
            .flat_map(|param| param.values.iter_mut().flatten())
        {
            let grow = short.min(30);
            value.push_str(&"a".repeat(grow));
            short -= grow;
        }
        assert_eq!(short, 0, "target {target} is out of reach");
        assert_eq!(full_len(&profiles), target);
        profiles
    }

    fn full_len(profiles: &[ProfileDescriptor]) -> usize {
        let listed: Vec<&ProfileDescriptor> = profiles.iter().collect();
        packed_len(&work_map(&listed, &vec![true; listed.len()]))
    }

    fn emitted(profiles: &[ProfileDescriptor]) -> Value {
        work_card_field(profiles).unwrap().1
    }

    #[test]
    fn a_map_at_or_just_under_the_cap_keeps_every_param() {
        for target in [WORK_CARD_MAX_BYTES, WORK_CARD_MAX_BYTES - 1] {
            let profiles = padded(target);
            let preview = card_preview(&profiles);
            assert!(preview.params_dropped.is_empty(), "{target}");
            assert_eq!(packed_len(preview.work.as_ref().unwrap()), target);
            assert_eq!(
                WorkOffer::from_value(&emitted(&profiles)).unwrap().profiles,
                profiles
            );
        }
    }

    #[test]
    fn a_map_one_byte_over_the_cap_drops_the_last_profiles_params() {
        let profiles = padded(WORK_CARD_MAX_BYTES + 1);
        let preview = card_preview(&profiles);
        assert_eq!(preview.params_dropped, ["p15"]);
        let work = preview.work.unwrap();
        assert!(packed_len(&work) <= WORK_CARD_MAX_BYTES);
        let mut expected = profiles.clone();
        expected[15].params = None;
        assert_eq!(WorkOffer::from_value(&work).unwrap().profiles, expected);
    }

    #[test]
    fn params_go_from_the_last_listed_profile_backward_only_until_the_map_fits() {
        let profiles = padded(2 * WORK_CARD_MAX_BYTES);
        let preview = card_preview(&profiles);
        let dropped = preview.params_dropped.len();
        assert!(dropped > 1 && dropped < profiles.len(), "{dropped}");
        let suffix: Vec<String> = profiles[profiles.len() - dropped..]
            .iter()
            .map(|profile| profile.name.clone())
            .collect();
        assert_eq!(preview.params_dropped, suffix);
        assert!(packed_len(preview.work.as_ref().unwrap()) <= WORK_CARD_MAX_BYTES);

        let listed: Vec<&ProfileDescriptor> = profiles.iter().collect();
        let mut one_more = vec![true; profiles.len()];
        one_more[profiles.len() - dropped + 1..].fill(false);
        assert!(packed_len(&work_map(&listed, &one_more)) > WORK_CARD_MAX_BYTES);
    }

    #[test]
    fn the_longest_names_alone_always_fit() {
        let name = "\u{20000}".repeat(WORK_PROFILE_MAX_CHARS);
        assert!(shows_as_written(&name, WORK_PROFILE_MAX_CHARS));
        let heavy: Vec<ParamDescriptor> = (0..WORK_PARAMS_MAX)
            .map(|at| ParamDescriptor {
                values: Some(vec![name.clone(); WORK_PARAM_VALUES_MAX]),
                ..param(&format!("{at:x}{}", &name[4..]), ParamType::Str)
            })
            .collect();
        let profiles: Vec<ProfileDescriptor> = (0..WORK_PROFILES_MAX)
            .map(|at| ProfileDescriptor {
                name: format!("{at:x}{}", &name[4..]),
                default: at == 0,
                params: Some(heavy.clone()),
            })
            .collect();
        let preview = card_preview(&profiles);
        assert_eq!(preview.params_dropped.len(), WORK_PROFILES_MAX);
        let work = preview.work.unwrap();
        assert!(packed_len(&work) <= WORK_CARD_MAX_BYTES);
        assert_eq!(
            WorkOffer::from_value(&work).unwrap().profiles.len(),
            WORK_PROFILES_MAX
        );
    }

    #[test]
    fn a_profile_offered_without_params_is_not_reported_as_dropped() {
        let mut profiles = padded(WORK_CARD_MAX_BYTES + 1);
        profiles[3].params = None;
        let preview = card_preview(&profiles);
        assert!(preview.params_dropped.is_empty(), "p3 no longer takes room");
        assert_eq!(preview.work, Some(emitted(&profiles)));
    }

    #[test]
    fn a_name_cleaning_would_change_is_not_listed_and_at_most_sixteen_are() {
        let mut profiles = vec![ProfileDescriptor {
            default: true,
            ..profile("bad\u{7}name", Some(Vec::new()))
        }];
        profiles.extend((0..20).map(|at| profile(&format!("p{at}"), None)));
        let listed = WorkOffer::from_value(&emitted(&profiles)).unwrap().profiles;
        assert_eq!(listed, profiles[1..=WORK_PROFILES_MAX]);
        assert!(listed.iter().all(|profile| !profile.default));
        assert_eq!(work_card_field(&profiles[..1]), None);
    }

    #[test]
    fn a_work_value_that_is_not_a_map_is_absent() {
        for value in [
            Value::from("work"),
            Value::from(1u64),
            Value::Array(vec![appendix_d_work()]),
            Value::Binary(vec![1]),
        ] {
            assert_eq!(WorkOffer::from_value(&value), None, "{value}");
        }
    }

    #[test]
    fn a_nil_work_value_is_absent() {
        assert_eq!(WorkOffer::from_value(&Value::Nil), None);
    }

    #[test]
    fn a_work_value_over_the_cap_is_absent_and_one_at_it_is_read() {
        let with_pad = |pad: usize| {
            map(vec![
                ("profiles", Value::Array(vec![named("a")])),
                ("pad", Value::Binary(vec![0; pad])),
            ])
        };
        let at_cap = (0..WORK_CARD_MAX_BYTES)
            .find(|pad| packed_len(&with_pad(*pad)) == WORK_CARD_MAX_BYTES)
            .unwrap();
        assert_eq!(
            WorkOffer::from_value(&with_pad(at_cap)).unwrap().profiles,
            [profile("a", None)]
        );
        assert_eq!(WorkOffer::from_value(&with_pad(at_cap + 1)), None);
    }

    #[test]
    fn absent_profiles_offer_none() {
        assert_eq!(
            WorkOffer::from_value(&map(Vec::new())),
            Some(WorkOffer::default())
        );
    }

    #[test]
    fn nil_profiles_offer_none() {
        assert_eq!(
            WorkOffer::from_value(&map(vec![("profiles", Value::Nil)])),
            Some(WorkOffer::default())
        );
    }

    #[test]
    fn non_array_profiles_offer_none() {
        for value in [
            map(vec![("profiles", named("a"))]),
            map(vec![("profiles", Value::from("a"))]),
        ] {
            assert_eq!(
                WorkOffer::from_value(&value),
                Some(WorkOffer::default()),
                "{value}"
            );
        }
    }

    #[test]
    fn a_profile_entry_that_is_not_a_map_is_skipped_and_the_others_kept() {
        assert_eq!(
            profiles_of(vec![
                Value::from("x"),
                named("a"),
                Value::Array(vec![named("b")]),
                named("c"),
            ]),
            [profile("a", None), profile("c", None)]
        );
    }

    #[test]
    fn a_nil_profile_entry_is_skipped_and_the_others_kept() {
        assert_eq!(
            profiles_of(vec![named("a"), Value::Nil, named("c")]),
            [profile("a", None), profile("c", None)]
        );
    }

    #[test]
    fn entries_past_the_sixteenth_are_ignored_counting_skipped_ones() {
        let mut entries = vec![Value::from(0u64)];
        entries.extend((1..20).map(|at| named(&format!("p{at}"))));
        let names: Vec<String> = profiles_of(entries)
            .into_iter()
            .map(|profile| profile.name)
            .collect();
        let expected: Vec<String> = (1..WORK_PROFILES_MAX).map(|at| format!("p{at}")).collect();
        assert_eq!(names, expected);
    }

    /// A default profile entry with `name` (or none) ahead of a valid one is skipped,
    /// the valid one kept.
    fn assert_profile_name_ignored(name: Option<Value>) {
        let mut entry = vec![("default", Value::from(true))];
        entry.extend(name.clone().map(|name| ("name", name)));
        assert_eq!(
            profiles_of(vec![map(entry), named("ok")]),
            [profile("ok", None)],
            "{name:?}"
        );
    }

    #[test]
    fn a_profile_without_a_name_is_ignored() {
        assert_profile_name_ignored(None);
    }

    #[test]
    fn a_profile_whose_name_is_not_a_str_is_ignored() {
        for name in [
            Value::from(1u64),
            Value::Binary(b"a".to_vec()),
            non_utf8_str(&[0xff, b'a']),
        ] {
            assert_profile_name_ignored(Some(name));
        }
    }

    #[test]
    fn a_profile_whose_name_is_blank_is_ignored() {
        for name in ["", "  "] {
            assert_profile_name_ignored(Some(Value::from(name)));
        }
    }

    #[test]
    fn a_profile_whose_name_is_over_the_cap_is_ignored_and_one_at_it_is_kept() {
        let long = "a".repeat(WORK_PROFILE_MAX_CHARS + 1);
        assert_profile_name_ignored(Some(Value::from(long.as_str())));
        let longest = "a".repeat(WORK_PROFILE_MAX_CHARS);
        assert_eq!(
            profiles_of(vec![named(&longest)]),
            [profile(&longest, None)]
        );
    }

    #[test]
    fn a_profile_whose_name_cleaning_would_change_is_ignored() {
        for name in [" a", "a\u{7}", "a\u{200b}b"] {
            assert_profile_name_ignored(Some(Value::from(name)));
        }
    }

    #[test]
    fn a_profile_repeating_an_earlier_name_is_ignored() {
        let later = map(vec![
            ("name", Value::from("a")),
            ("default", Value::from(true)),
        ]);
        assert_eq!(
            profiles_of(vec![named("a"), later, named("b")]),
            [profile("a", None), profile("b", None)]
        );
    }

    #[test]
    fn a_default_that_is_not_a_bool_reads_as_absent() {
        for default in [Value::from("true"), Value::from(1u64)] {
            let entry = map(vec![
                ("name", Value::from("a")),
                ("default", default.clone()),
            ]);
            assert_eq!(profiles_of(vec![entry]), [profile("a", None)], "{default}");
        }
    }

    #[test]
    fn a_nil_default_reads_as_absent() {
        let entry = map(vec![("name", Value::from("a")), ("default", Value::Nil)]);
        assert_eq!(profiles_of(vec![entry]), [profile("a", None)]);
    }

    #[test]
    fn more_than_one_kept_default_leaves_no_default() {
        let default = |name: &str| {
            map(vec![
                ("name", Value::from(name)),
                ("default", Value::from(true)),
            ])
        };
        assert_eq!(
            profiles_of(vec![default("a"), named("b"), default("c")]),
            [profile("a", None), profile("b", None), profile("c", None)]
        );
        let kept = profiles_of(vec![default("a"), default("a"), default("")]);
        assert!(kept[0].default, "only kept entries count");
    }

    #[test]
    fn absent_params_are_undescribed() {
        assert_eq!(profiles_of(vec![named("a")])[0].params, None);
    }

    #[test]
    fn an_empty_params_list_declares_none() {
        assert_eq!(params_of(Value::Array(Vec::new())), Some(Vec::new()));
    }

    #[test]
    fn params_that_are_not_an_array_are_undescribed() {
        for params in [Value::from("repo"), named("repo"), Value::from(true)] {
            assert_eq!(params_of(params.clone()), None, "{params}");
        }
    }

    #[test]
    fn more_params_than_the_cap_are_undescribed_and_as_many_as_it_are_read() {
        let entries = |count: usize| {
            Value::Array(
                (0..count)
                    .map(|at| {
                        map(vec![
                            ("name", Value::from(format!("q{at}"))),
                            ("type", Value::from("bool")),
                        ])
                    })
                    .collect(),
            )
        };
        assert_eq!(
            params_of(entries(WORK_PARAMS_MAX)).unwrap().len(),
            WORK_PARAMS_MAX
        );
        assert_eq!(params_of(entries(WORK_PARAMS_MAX + 1)), None);
    }

    /// A profile whose params list a valid `uint` descriptor followed by `bad` keeps
    /// its name and has its params undescribed.
    fn assert_params_undescribed_by(bad: Value) {
        let good = map(vec![
            ("name", Value::from("a")),
            ("type", Value::from("uint")),
        ]);
        let entry = map(vec![
            ("name", Value::from("p")),
            ("params", Value::Array(vec![good, bad.clone()])),
        ]);
        assert_eq!(profiles_of(vec![entry]), [profile("p", None)], "{bad}");
    }

    #[test]
    fn a_param_entry_that_is_not_a_map_leaves_every_param_undescribed() {
        assert_params_undescribed_by(Value::from("b"));
    }

    #[test]
    fn a_nil_param_entry_leaves_every_param_undescribed() {
        assert_params_undescribed_by(Value::Nil);
    }

    #[test]
    fn a_param_entry_that_is_not_a_valid_descriptor_leaves_every_param_undescribed() {
        assert_params_undescribed_by(map(vec![("name", Value::from("b"))]));
    }

    /// A `bool` param descriptor with `name` (or none) is not a valid descriptor.
    fn assert_param_name_invalid(name: Option<Value>) {
        let mut entry = vec![("type", Value::from("bool"))];
        entry.extend(name.clone().map(|name| ("name", name)));
        assert_eq!(param_of(entry), None, "{name:?}");
    }

    #[test]
    fn a_param_without_a_name_is_invalid() {
        assert_param_name_invalid(None);
    }

    #[test]
    fn a_param_whose_name_is_not_a_str_is_invalid() {
        for name in [Value::from(1u64), non_utf8_str(&[0xff])] {
            assert_param_name_invalid(Some(name));
        }
    }

    #[test]
    fn a_param_whose_name_is_blank_is_invalid() {
        assert_param_name_invalid(Some(Value::from(" ")));
    }

    #[test]
    fn a_param_whose_name_is_over_the_cap_is_invalid_and_one_at_it_is_read() {
        let long = "a".repeat(WORK_PARAM_NAME_MAX_CHARS + 1);
        assert_param_name_invalid(Some(Value::from(long.as_str())));
        let longest = "a".repeat(WORK_PARAM_NAME_MAX_CHARS);
        assert_eq!(
            param_of(vec![
                ("name", Value::from(longest.as_str())),
                ("type", Value::from("bool"))
            ]),
            Some(vec![param(&longest, ParamType::Bool)])
        );
    }

    #[test]
    fn a_param_whose_name_cleaning_would_change_is_invalid() {
        assert_param_name_invalid(Some(Value::from("a\n")));
    }

    #[test]
    fn a_param_repeating_an_earlier_name_is_invalid() {
        let entry = || {
            map(vec![
                ("name", Value::from("a")),
                ("type", Value::from("bool")),
            ])
        };
        assert_eq!(params_of(Value::Array(vec![entry(), entry()])), None);
    }

    /// A param descriptor named `a` with `kind` (or none) as its `type` is not valid.
    fn assert_param_type_invalid(kind: Option<Value>) {
        let mut entry = vec![("name", Value::from("a"))];
        entry.extend(kind.clone().map(|kind| ("type", kind)));
        assert_eq!(param_of(entry), None, "{kind:?}");
    }

    #[test]
    fn a_param_without_a_type_is_invalid() {
        assert_param_type_invalid(None);
    }

    #[test]
    fn a_param_type_that_is_not_a_str_is_invalid() {
        assert_param_type_invalid(Some(Value::from(0u64)));
    }

    #[test]
    fn a_param_type_outside_the_registered_names_is_invalid() {
        for kind in ["Str", "string", " str"] {
            assert_param_type_invalid(Some(Value::from(kind)));
        }
    }

    #[test]
    fn a_required_that_is_not_a_bool_is_invalid() {
        for required in [Value::from("true"), Value::from(1u64)] {
            assert_eq!(
                param_of(vec![
                    ("name", Value::from("a")),
                    ("type", Value::from("bool")),
                    ("required", required.clone()),
                ]),
                None,
                "{required}"
            );
        }
    }

    /// Nil reads as absent across the card, so a nil `required` is an optional param,
    /// not an invalid descriptor.
    #[test]
    fn a_nil_param_key_reads_as_absent() {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("str")),
                ("required", Value::Nil),
                ("max_chars", Value::Nil),
                ("pattern", Value::Nil),
            ]),
            Some(vec![param("a", ParamType::Str)])
        );
    }

    #[test]
    fn a_max_chars_that_is_not_a_uint_is_invalid() {
        for max_chars in [Value::from(-1i64), Value::F64(5.0), Value::from("5")] {
            assert_eq!(
                param_of(vec![
                    ("name", Value::from("a")),
                    ("type", Value::from("str")),
                    ("max_chars", max_chars.clone()),
                ]),
                None,
                "{max_chars}"
            );
        }
    }

    #[test]
    fn a_max_chars_on_a_type_other_than_str_is_invalid() {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("uint")),
                ("max_chars", Value::from(5u64)),
            ]),
            None
        );
    }

    fn strs(values: Vec<String>) -> Value {
        Value::Array(values.into_iter().map(Value::from).collect())
    }

    /// A `str` param descriptor named `a` carrying `values` is not a valid descriptor.
    fn assert_str_values_invalid(values: Value) {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("str")),
                ("values", values.clone()),
            ]),
            None,
            "{values}"
        );
    }

    #[test]
    fn values_that_are_not_an_array_are_invalid() {
        assert_str_values_invalid(Value::from("main"));
    }

    #[test]
    fn values_that_are_empty_are_invalid() {
        assert_str_values_invalid(Value::Array(Vec::new()));
    }

    #[test]
    fn more_values_than_the_cap_are_invalid() {
        assert_str_values_invalid(strs(vec!["v".to_string(); WORK_PARAM_VALUES_MAX + 1]));
    }

    #[test]
    fn a_values_entry_that_is_not_a_str_is_invalid() {
        for values in [
            Value::Array(vec![Value::from("main"), Value::from(1u64)]),
            Value::Array(vec![non_utf8_str(&[0xff])]),
        ] {
            assert_str_values_invalid(values);
        }
    }

    #[test]
    fn a_values_entry_over_the_cap_is_invalid() {
        assert_str_values_invalid(strs(vec!["v".repeat(WORK_PARAM_VALUE_MAX_CHARS + 1)]));
    }

    #[test]
    fn a_values_entry_cleaning_would_change_is_invalid() {
        assert_str_values_invalid(strs(vec!["main".to_string(), " dev".to_string()]));
    }

    #[test]
    fn a_blank_values_entry_is_invalid() {
        assert_str_values_invalid(strs(vec![String::new()]));
    }

    #[test]
    fn values_on_a_type_other_than_str_are_invalid() {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("bool")),
                ("values", strs(vec!["main".to_string()])),
            ]),
            None
        );
    }

    #[test]
    fn values_at_both_caps_are_read() {
        let full = vec!["v".repeat(WORK_PARAM_VALUE_MAX_CHARS); WORK_PARAM_VALUES_MAX];
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("str")),
                ("values", strs(full.clone())),
            ]),
            Some(vec![ParamDescriptor {
                values: Some(full),
                ..param("a", ParamType::Str)
            }])
        );
    }

    #[test]
    fn a_pattern_that_is_not_a_bool_is_invalid() {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("a")),
                ("type", Value::from("str")),
                ("pattern", Value::from("yes")),
            ]),
            None
        );
    }

    #[test]
    fn a_pattern_on_a_type_other_than_str_is_invalid() {
        for pattern in [true, false] {
            assert_eq!(
                param_of(vec![
                    ("name", Value::from("a")),
                    ("type", Value::from("uint")),
                    ("pattern", Value::from(pattern)),
                ]),
                None,
                "{pattern}"
            );
        }
    }

    #[test]
    fn unknown_work_keys_are_ignored() {
        let value = Value::Map(vec![
            (Value::from(1u64), Value::from("x")),
            (Value::from("colour"), Value::from("red")),
            (Value::from("profiles"), Value::Array(vec![named("a")])),
        ]);
        assert_eq!(
            WorkOffer::from_value(&value).unwrap().profiles,
            [profile("a", None)]
        );
    }

    #[test]
    fn unknown_profile_keys_are_ignored() {
        let entry = map(vec![
            ("name", Value::from("a")),
            ("extra", Value::from(1u64)),
        ]);
        assert_eq!(profiles_of(vec![entry]), [profile("a", None)]);
    }

    #[test]
    fn unknown_param_keys_are_ignored() {
        assert_eq!(
            param_of(vec![
                ("name", Value::from("q")),
                ("type", Value::from("uint")),
                ("hint", Value::from("x")),
            ]),
            Some(vec![param("q", ParamType::Uint)])
        );
    }

    #[test]
    fn the_first_of_a_repeated_key_wins() {
        let value = map(vec![
            (
                "profiles",
                Value::Array(vec![map(vec![
                    ("name", Value::from("a")),
                    ("name", Value::from("b")),
                    (
                        "params",
                        Value::Array(vec![map(vec![
                            ("name", Value::from("q")),
                            ("type", Value::from("uint")),
                            ("type", Value::from("str")),
                        ])]),
                    ),
                ])]),
            ),
            ("profiles", Value::Nil),
        ]);
        assert_eq!(
            WorkOffer::from_value(&value).unwrap().profiles,
            [profile("a", Some(vec![param("q", ParamType::Uint)]))]
        );
    }

    struct Rng(u64);

    impl Rng {
        fn step(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.step() % bound as u64) as usize
        }

        fn chance(&mut self) -> bool {
            self.step() & 1 == 1
        }
    }

    fn expressible_param(rng: &mut Rng, name: String) -> ParamDescriptor {
        let kind = [ParamType::Str, ParamType::Uint, ParamType::Bool][rng.below(3)];
        let is_str = kind == ParamType::Str;
        ParamDescriptor {
            required: rng.chance(),
            max_chars: (is_str && rng.chance()).then(|| rng.step() % 1000),
            values: (is_str && rng.chance()).then(|| {
                (0..=rng.below(WORK_PARAM_VALUES_MAX - 1))
                    .map(|at| format!("v{at}-{}", "x".repeat(rng.below(20))))
                    .collect()
            }),
            pattern: is_str && rng.chance(),
            ..param(&name, kind)
        }
    }

    fn expressible_profiles(rng: &mut Rng) -> Vec<ProfileDescriptor> {
        let default = rng.below(WORK_PROFILES_MAX + 1);
        (0..=rng.below(WORK_PROFILES_MAX - 1))
            .map(|at| ProfileDescriptor {
                name: format!("profile {at}"),
                default: at == default,
                params: (rng.below(4) != 0).then(|| {
                    (0..rng.below(WORK_PARAMS_MAX + 1))
                        .map(|n| expressible_param(rng, format!("param{n}")))
                        .collect()
                }),
            })
            .collect()
    }

    #[test]
    fn every_expressible_list_round_trips_less_the_params_the_fit_dropped() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let profiles = expressible_profiles(&mut rng);
            let preview = card_preview(&profiles);
            let work = preview.work.unwrap();
            assert!(packed_len(&work) <= WORK_CARD_MAX_BYTES);
            let mut expected = profiles.clone();
            for profile in &mut expected {
                if preview.params_dropped.contains(&profile.name) {
                    profile.params = None;
                }
            }
            assert_eq!(WorkOffer::from_value(&work).unwrap().profiles, expected);
        }
    }

    const WORDS: [&str; 18] = [
        "profiles",
        "name",
        "default",
        "params",
        "type",
        "required",
        "max_chars",
        "values",
        "pattern",
        "str",
        "uint",
        "bool",
        "coding",
        "",
        " ",
        "a\u{7}",
        "\u{200b}x",
        "a-name-that-runs-well-past-thirty-two-chars",
    ];

    fn arbitrary(rng: &mut Rng, depth: u32) -> Value {
        let kinds = if depth == 0 { 10 } else { 12 };
        match rng.below(kinds) {
            0 => Value::Nil,
            1 => Value::Boolean(rng.chance()),
            2 => Value::from(rng.step() >> rng.below(64)),
            3 => Value::from(-1 - rng.below(1000) as i64),
            4 => Value::F64(f64::from_bits(rng.step())),
            5 => Value::F32(0.5),
            6 => Value::from(WORDS[rng.below(WORDS.len())]),
            7 => Value::Binary(vec![0xff; rng.below(8)]),
            8 => non_utf8_str(&[0xff, b'a']),
            9 => Value::Ext(1, vec![1, 2]),
            10 => Value::Array(
                (0..rng.below(20))
                    .map(|_| arbitrary(rng, depth - 1))
                    .collect(),
            ),
            _ => Value::Map(
                (0..rng.below(10))
                    .map(|_| {
                        let key = if rng.below(5) == 0 {
                            arbitrary(rng, 0)
                        } else {
                            Value::from(WORDS[rng.below(12)])
                        };
                        (key, arbitrary(rng, depth - 1))
                    })
                    .collect(),
            ),
        }
    }

    /// A field from the descriptor tables, valid or not.
    fn field_value(rng: &mut Rng, key: &str) -> Value {
        if rng.below(3) == 0 {
            return arbitrary(rng, 1);
        }
        match key {
            "name" => Value::from(["a", "b", "c", "q"][rng.below(4)]),
            "type" => Value::from(["str", "uint", "bool"][rng.below(3)]),
            "max_chars" => Value::from(rng.step() % 100),
            "values" => Value::Array(vec![Value::from("main"), Value::from("dev")]),
            _ => Value::Boolean(rng.chance()),
        }
    }

    fn shaped(rng: &mut Rng, keys: &[&str], nested: impl Fn(&mut Rng) -> Value) -> Value {
        if rng.below(10) == 0 {
            return arbitrary(rng, 2);
        }
        let mut map = MapBuilder::default();
        for key in keys {
            if rng.below(5) == 0 {
                continue;
            }
            let value = match *key {
                "params" => nested(rng),
                key => field_value(rng, key),
            };
            map.push(key, value);
        }
        map.finish()
    }

    fn shaped_work(rng: &mut Rng) -> Value {
        let param = |rng: &mut Rng| {
            shaped(
                rng,
                &["name", "type", "required", "max_chars", "values", "pattern"],
                |rng| arbitrary(rng, 1),
            )
        };
        let profile = |rng: &mut Rng| {
            shaped(rng, &["name", "default", "params"], |rng| {
                Value::Array((0..rng.below(4)).map(|_| param(rng)).collect())
            })
        };
        map(vec![(
            "profiles",
            Value::Array((0..rng.below(20)).map(|_| profile(rng)).collect()),
        )])
    }

    fn assert_well_formed(offer: &WorkOffer) {
        let profiles = &offer.profiles;
        assert!(profiles.len() <= WORK_PROFILES_MAX);
        assert!(profiles.iter().filter(|profile| profile.default).count() <= 1);
        for (at, profile) in profiles.iter().enumerate() {
            assert!(shows_as_written(&profile.name, WORK_PROFILE_MAX_CHARS));
            assert!(
                profiles[..at]
                    .iter()
                    .all(|earlier| earlier.name != profile.name)
            );
            for param in profile.params.iter().flatten() {
                assert!(shows_as_written(&param.name, WORK_PARAM_NAME_MAX_CHARS));
                if param.kind != ParamType::Str {
                    assert!(param.max_chars.is_none() && param.values.is_none() && !param.pattern);
                }
            }
            assert!(
                profile
                    .params
                    .as_ref()
                    .is_none_or(|params| params.len() <= WORK_PARAMS_MAX)
            );
        }
        if let Some((_, work)) = work_card_field(profiles) {
            assert_eq!(&WorkOffer::from_value(&work).unwrap(), offer);
        }
    }

    #[test]
    fn from_value_is_total_over_arbitrary_values() {
        let mut nested = Value::from("leaf");
        for _ in 0..500 {
            nested = Value::Array(vec![nested]);
        }
        let mut table = vec![
            Value::Map(vec![(Value::from("profiles"), nested.clone())]),
            Value::Map(vec![(nested, Value::Nil)]),
            work(vec![Value::from(0u64); 100_000]),
            work(vec![named("a"); 300]),
            map(vec![(
                "profiles",
                Value::Array(vec![non_utf8_str(&[0xff])]),
            )]),
            Value::Map(vec![
                (Value::Nil, Value::Nil),
                (Value::F64(f64::NAN), Value::Nil),
            ]),
        ];
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..2000 {
            table.push(arbitrary(&mut rng, 4));
            table.push(shaped_work(&mut rng));
        }
        let mut read = 0;
        for value in &table {
            if let Some(offer) = WorkOffer::from_value(value) {
                assert_well_formed(&offer);
                read += usize::from(!offer.profiles.is_empty());
            }
        }
        assert!(
            read > 100,
            "the shaped values reach the profile readers: {read}"
        );
    }

    #[test]
    fn the_card_module_reads_no_trust_runs_or_sandbox_code() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh")
            .join("work")
            .join("card.rs");
        let forbidden = ["trust", "crate::runs", "crate::sandbox"];
        for line in source_scan::production_code(&path) {
            assert!(
                !forbidden.iter().any(|needle| line.contains(needle)),
                "{line}"
            );
        }
    }
}
