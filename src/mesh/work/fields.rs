//! Every `fields.work` key a task and its replies carry, read by the receiver rules of spec
//! sections 6.2 and 7.1 and built for sending, plus the profile descriptors a card lists.

use super::constants::WORK_PROFILE_MAX_CHARS;
use crate::mesh::text::display_text;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// A message's whole `fields` value: the map that holds `work`.
pub(crate) type Fields = Value;

const WORK_KEY: &str = "work";

/// The value under `key` in `fields.work`. A `fields` or `work` that is not a map reads as
/// an empty `work`, and a nil value reads as the key's absence.
fn work_value<'a>(fields: &'a Fields, key: &str) -> Option<&'a Value> {
    fields
        .get(WORK_KEY)?
        .as_object()?
        .get(key)
        .filter(|value| !value.is_null())
}

fn wrap(work: Map<String, Value>) -> Fields {
    Value::Object(Map::from_iter([(
        WORK_KEY.to_string(),
        Value::Object(work),
    )]))
}

/// What a task asks of a worker, as the receiver rules of spec section 6.2 read it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TaskFields {
    /// Cleaned for display; `None` asks for the default profile.
    pub profile: Option<String>,
    /// As received; the profile the task names validates them.
    pub params: Map<String, Value>,
    /// `None` never expires.
    pub expires_at_secs: Option<u64>,
}

impl TaskFields {
    /// Refuses a `profile` that is not a str, is longer than `WORK_PROFILE_MAX_CHARS`
    /// before cleaning or cleans to nothing, a `params` that is not a map and an
    /// `expires_at_secs` that is not a uint. Other keys are ignored.
    pub(crate) fn read(fields: &Fields) -> Result<Self, FieldsRefusal> {
        let profile = match work_value(fields, "profile") {
            None => None,
            Some(Value::String(text)) if text.chars().count() <= WORK_PROFILE_MAX_CHARS => {
                Some(display_text(text, WORK_PROFILE_MAX_CHARS).ok_or(FieldsRefusal::NoProfile)?)
            }
            Some(_) => return Err(FieldsRefusal::NoProfile),
        };
        let params = match work_value(fields, "params") {
            None => Map::new(),
            Some(Value::Object(params)) => params.clone(),
            Some(_) => return Err(FieldsRefusal::InvalidParams),
        };
        let expires_at_secs = match work_value(fields, "expires_at_secs") {
            None => None,
            Some(value) => Some(value.as_u64().ok_or(FieldsRefusal::InvalidParams)?),
        };
        Ok(Self {
            profile,
            params,
            expires_at_secs,
        })
    }

    /// Empty `params` are left out, as an absent `params` reads as empty.
    pub(crate) fn to_fields(&self) -> Fields {
        let mut work = Map::new();
        if let Some(profile) = &self.profile {
            work.insert("profile".to_string(), Value::from(profile.as_str()));
        }
        if !self.params.is_empty() {
            work.insert("params".to_string(), Value::Object(self.params.clone()));
        }
        if let Some(expires_at_secs) = self.expires_at_secs {
            work.insert("expires_at_secs".to_string(), Value::from(expires_at_secs));
        }
        wrap(work)
    }
}

/// Why a task's `fields.work` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldsRefusal {
    NoProfile,
    InvalidParams,
}

impl FieldsRefusal {
    /// The refusal reason on the wire.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoProfile => "no_profile",
            Self::InvalidParams => "invalid_params",
        }
    }

    /// The refusal a reply's top-level `refusal` names, when it is one of these; a worker
    /// may refuse for other reasons, which read as `None`.
    pub(crate) fn from_wire(text: &str) -> Option<Self> {
        [Self::NoProfile, Self::InvalidParams]
            .into_iter()
            .find(|refusal| refusal.as_str() == text)
    }
}

/// Whether the worker resumed a session the requester named or started a fresh one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionFlag {
    #[default]
    Fresh,
    Resumed,
}

impl SessionFlag {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Resumed => "resumed",
        }
    }
}

/// The `fields.work` of an accepted reply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AcceptedFields {
    pub session: SessionFlag,
    pub queue_position: Option<u64>,
}

impl AcceptedFields {
    /// A missing or unknown `session` reads as fresh and a `queue_position` that is not a
    /// uint as absent.
    pub(crate) fn read(fields: &Fields) -> Self {
        let session = match work_value(fields, "session").and_then(Value::as_str) {
            Some("resumed") => SessionFlag::Resumed,
            _ => SessionFlag::Fresh,
        };
        Self {
            session,
            queue_position: work_value(fields, "queue_position").and_then(Value::as_u64),
        }
    }

    pub(crate) fn to_fields(self) -> Fields {
        let mut work = Map::new();
        work.insert("session".to_string(), Value::from(self.session.as_str()));
        if let Some(queue_position) = self.queue_position {
            work.insert("queue_position".to_string(), Value::from(queue_position));
        }
        wrap(work)
    }
}

/// Why a task failed (spec A.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureReason {
    RunTimeout,
    Cancelled,
    Truncated,
    Undecodable,
    Expired,
    Interrupted,
    Error,
}

impl FailureReason {
    /// Every reason in spec order; the wiki lists the same.
    pub(crate) const ALL: [FailureReason; 7] = [
        Self::RunTimeout,
        Self::Cancelled,
        Self::Truncated,
        Self::Undecodable,
        Self::Expired,
        Self::Interrupted,
        Self::Error,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RunTimeout => "run_timeout",
            Self::Cancelled => "cancelled",
            Self::Truncated => "truncated",
            Self::Undecodable => "undecodable",
            Self::Expired => "expired",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
        }
    }

    /// The `failure` of a failed reply; missing or unknown reads as `Error`.
    pub(crate) fn read(fields: &Fields) -> Self {
        work_value(fields, "failure")
            .and_then(Value::as_str)
            .and_then(|text| Self::ALL.into_iter().find(|reason| reason.as_str() == text))
            .unwrap_or(Self::Error)
    }

    pub(crate) fn to_fields(self) -> Fields {
        wrap(Map::from_iter([(
            "failure".to_string(),
            Value::from(self.as_str()),
        )]))
    }
}

/// The `fields.work` of a progress notice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProgressFields {
    /// At most 100.
    pub percent: Option<u8>,
}

impl ProgressFields {
    /// A `percent` that is not a uint or is over 100 reads as absent.
    pub(crate) fn read(fields: &Fields) -> Self {
        Self {
            percent: work_value(fields, "percent")
                .and_then(Value::as_u64)
                .and_then(|percent| u8::try_from(percent).ok())
                .filter(|percent| *percent <= 100),
        }
    }

    pub(crate) fn to_fields(self) -> Fields {
        let mut work = Map::new();
        if let Some(percent) = self.percent {
            work.insert("percent".to_string(), Value::from(percent));
        }
        wrap(work)
    }
}

/// A requester's reply to a task asking that it be stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CancelNotice;

impl CancelNotice {
    /// `Some` only for `cancel: true`; any other value is an ordinary notice.
    pub(crate) fn read(fields: &Fields) -> Option<Self> {
        (work_value(fields, "cancel") == Some(&Value::Bool(true))).then_some(Self)
    }

    pub(crate) fn to_fields(self) -> Fields {
        wrap(Map::from_iter([("cancel".to_string(), Value::Bool(true))]))
    }
}

/// Whether a task is past its `expires_at_secs` at `now`, both whole Unix seconds. A task
/// expires once `now` is later than the deadline, not at it.
pub(crate) fn is_expired(expires_at_secs: Option<u64>, now: u64) -> bool {
    expires_at_secs.is_some_and(|deadline| now > deadline)
}

/// `time` as whole Unix seconds, 0 for a time before the epoch.
pub(crate) fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A profile as a card describes it (spec A.5). Unknown keys are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub default: bool,
    /// `None` leaves the params undescribed; an empty list declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Vec<ParamDescriptor>>,
}

/// One param a profile declares (spec A.5). Unknown keys are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ParamDescriptor {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ParamType,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    /// The worker checks the value against a pattern it keeps to itself.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pattern: bool,
}

impl ParamDescriptor {
    /// Refuses a value of the wrong type, a str longer than `max_chars` Unicode scalar
    /// values and a str not among `values`. Whether the param is required, and the
    /// pattern, are judged elsewhere.
    pub(crate) fn check(&self, value: &Value) -> Result<(), ParamViolation> {
        match (self.kind, value) {
            (ParamType::Str, Value::String(text)) => self.check_str(text),
            (ParamType::Uint, Value::Number(number)) if number.is_u64() => Ok(()),
            (ParamType::Bool, Value::Bool(_)) => Ok(()),
            _ => Err(ParamViolation::WrongType {
                expected: self.kind,
            }),
        }
    }

    fn check_str(&self, text: &str) -> Result<(), ParamViolation> {
        if let Some(max_chars) = self.max_chars
            && text.chars().count() as u64 > max_chars
        {
            return Err(ParamViolation::TooLong { max_chars });
        }
        if let Some(values) = &self.values
            && !values.iter().any(|allowed| allowed == text)
        {
            return Err(ParamViolation::NotAllowed);
        }
        Ok(())
    }
}

/// A param's value type (spec A.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ParamType {
    Str,
    Uint,
    Bool,
}

/// Why `ParamDescriptor::check` refused a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParamViolation {
    WrongType { expected: ParamType },
    TooLong { max_chars: u64 },
    NotAllowed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_scan;
    use serde_json::json;
    use std::path::Path;

    fn work(work: Value) -> Fields {
        json!({ "work": work })
    }

    #[test]
    fn task_fields_round_trip() {
        let mut params = Map::new();
        params.insert("repo".to_string(), json!("coyote"));
        params.insert("depth".to_string(), json!(3));
        let task = TaskFields {
            profile: Some("coding".to_string()),
            params,
            expires_at_secs: Some(1_700_000_000),
        };
        assert_eq!(TaskFields::read(&task.to_fields()), Ok(task.clone()));
        assert_eq!(
            task.to_fields(),
            json!({"work": {"profile": "coding", "params": {"repo": "coyote", "depth": 3}, "expires_at_secs": 1_700_000_000}})
        );
        let empty = TaskFields::default();
        assert_eq!(empty.to_fields(), json!({"work": {}}));
        assert_eq!(TaskFields::read(&empty.to_fields()), Ok(empty));
    }

    #[test]
    fn absent_task_keys_read_as_defaults() {
        let defaults = Ok(TaskFields::default());
        assert_eq!(TaskFields::read(&work(json!({}))), defaults);
        assert_eq!(TaskFields::read(&json!({})), defaults);
        assert_eq!(TaskFields::read(&Value::Null), defaults);
        for not_a_map in [
            json!("coding"),
            json!(7),
            json!(["coding"]),
            json!(true),
            json!(null),
        ] {
            assert_eq!(
                TaskFields::read(&work(not_a_map.clone())),
                defaults,
                "{not_a_map}"
            );
        }
    }

    #[test]
    fn nil_task_keys_read_as_absent() {
        for key in ["profile", "params", "expires_at_secs"] {
            assert_eq!(
                TaskFields::read(&work(json!({ key: null }))),
                Ok(TaskFields::default()),
                "{key}"
            );
        }
        let all_nil = json!({"profile": null, "params": null, "expires_at_secs": null});
        assert_eq!(TaskFields::read(&work(all_nil)), Ok(TaskFields::default()));
    }

    #[test]
    fn unknown_task_keys_are_ignored() {
        let fields = json!({"other": 1, "work": {"profile": "coding", "colour": "red"}});
        let task = TaskFields::read(&fields).unwrap();
        assert_eq!(task.profile.as_deref(), Some("coding"));
        assert_eq!(task.to_fields(), work(json!({"profile": "coding"})));
    }

    #[test]
    fn a_profile_that_is_not_a_str_is_no_profile() {
        for profile in [json!(7), json!(true), json!(["coding"])] {
            assert_eq!(
                TaskFields::read(&work(json!({ "profile": profile }))),
                Err(FieldsRefusal::NoProfile),
                "{profile}"
            );
        }
    }

    #[test]
    fn a_profile_over_the_cap_before_cleaning_is_no_profile() {
        let at_cap = "p".repeat(WORK_PROFILE_MAX_CHARS);
        let task = TaskFields::read(&work(json!({ "profile": at_cap }))).unwrap();
        assert_eq!(task.profile, Some(at_cap));
        let wide = "\u{e9}".repeat(WORK_PROFILE_MAX_CHARS);
        let task = TaskFields::read(&work(json!({ "profile": wide }))).unwrap();
        assert_eq!(task.profile, Some(wide));

        let over = "p".repeat(WORK_PROFILE_MAX_CHARS + 1);
        assert_eq!(
            TaskFields::read(&work(json!({ "profile": over }))),
            Err(FieldsRefusal::NoProfile)
        );
        let padded = format!(" {}", "p".repeat(WORK_PROFILE_MAX_CHARS));
        assert_eq!(
            TaskFields::read(&work(json!({ "profile": padded }))),
            Err(FieldsRefusal::NoProfile)
        );
    }

    #[test]
    fn a_blank_profile_is_no_profile() {
        for profile in ["", "   ", "\u{7}"] {
            assert_eq!(
                TaskFields::read(&work(json!({ "profile": profile }))),
                Err(FieldsRefusal::NoProfile),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn a_profile_is_cleaned_for_display() {
        let task = TaskFields::read(&work(json!({"profile": " co\u{7}ding\u{200b}\n"}))).unwrap();
        assert_eq!(task.profile.as_deref(), Some("co ding"));
    }

    #[test]
    fn params_that_are_not_a_map_are_invalid_params() {
        for params in [json!("repo"), json!(["repo"]), json!(3)] {
            assert_eq!(
                TaskFields::read(&work(json!({ "params": params }))),
                Err(FieldsRefusal::InvalidParams),
                "{params}"
            );
        }
    }

    #[test]
    fn params_are_kept_as_received() {
        let params = json!({"repo": "\u{7}x", "nested": {"a": [1, 2.5]}, "n": -1});
        let task = TaskFields::read(&work(json!({ "params": params }))).unwrap();
        assert_eq!(Value::Object(task.params), params);
    }

    #[test]
    fn an_expiry_that_is_not_a_uint_is_invalid_params() {
        for expires in [json!(5.0), json!(-1), json!("5"), json!(true)] {
            assert_eq!(
                TaskFields::read(&work(json!({ "expires_at_secs": expires }))),
                Err(FieldsRefusal::InvalidParams),
                "{expires}"
            );
        }
        let task = TaskFields::read(&work(json!({"expires_at_secs": 0}))).unwrap();
        assert_eq!(task.expires_at_secs, Some(0));
    }

    #[test]
    fn refusals_spell_their_wire_reasons() {
        assert_eq!(FieldsRefusal::NoProfile.as_str(), "no_profile");
        assert_eq!(FieldsRefusal::InvalidParams.as_str(), "invalid_params");
        for refusal in [FieldsRefusal::NoProfile, FieldsRefusal::InvalidParams] {
            assert_eq!(FieldsRefusal::from_wire(refusal.as_str()), Some(refusal));
        }
        for other in ["not_trusted", "No_profile", ""] {
            assert_eq!(FieldsRefusal::from_wire(other), None, "{other}");
        }
    }

    #[test]
    fn accepted_fields_round_trip() {
        for accepted in [
            AcceptedFields {
                session: SessionFlag::Resumed,
                queue_position: Some(2),
            },
            AcceptedFields {
                session: SessionFlag::Fresh,
                queue_position: None,
            },
        ] {
            assert_eq!(AcceptedFields::read(&accepted.to_fields()), accepted);
        }
        assert_eq!(
            AcceptedFields::default().to_fields(),
            work(json!({"session": "fresh"}))
        );
        assert_eq!(SessionFlag::Fresh.as_str(), "fresh");
        assert_eq!(SessionFlag::Resumed.as_str(), "resumed");
    }

    #[test]
    fn a_missing_or_unknown_session_reads_as_fresh() {
        for fields in [
            work(json!({})),
            work(json!({"session": "Resumed"})),
            work(json!({"session": "stale"})),
            work(json!({"session": true})),
            work(json!({"session": 1})),
            json!(null),
        ] {
            assert_eq!(
                AcceptedFields::read(&fields).session,
                SessionFlag::Fresh,
                "{fields}"
            );
        }
    }

    #[test]
    fn a_queue_position_that_is_not_a_uint_reads_as_absent() {
        for position in [json!(1.0), json!(-1), json!("1"), json!(null)] {
            assert_eq!(
                AcceptedFields::read(&work(json!({ "queue_position": position }))).queue_position,
                None,
                "{position}"
            );
        }
        assert_eq!(
            AcceptedFields::read(&work(json!({"queue_position": 0}))).queue_position,
            Some(0)
        );
    }

    #[test]
    fn failure_reasons_are_the_spec_list_in_order() {
        let wire: Vec<&str> = FailureReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            wire,
            [
                "run_timeout",
                "cancelled",
                "truncated",
                "undecodable",
                "expired",
                "interrupted",
                "error",
            ]
        );
    }

    #[test]
    fn every_failure_reason_round_trips() {
        for reason in FailureReason::ALL {
            assert_eq!(FailureReason::read(&reason.to_fields()), reason);
            assert_eq!(
                reason.to_fields(),
                work(json!({ "failure": reason.as_str() }))
            );
        }
    }

    #[test]
    fn a_missing_or_unknown_failure_reads_as_error() {
        for fields in [
            work(json!({})),
            work(json!({"failure": "timeout"})),
            work(json!({"failure": "Cancelled"})),
            work(json!({"failure": 3})),
            work(json!({"failure": ["cancelled"]})),
            json!({}),
        ] {
            assert_eq!(
                FailureReason::read(&fields),
                FailureReason::Error,
                "{fields}"
            );
        }
    }

    #[test]
    fn progress_fields_round_trip() {
        for progress in [
            ProgressFields { percent: Some(0) },
            ProgressFields { percent: Some(100) },
            ProgressFields { percent: None },
        ] {
            assert_eq!(ProgressFields::read(&progress.to_fields()), progress);
        }
        assert_eq!(
            ProgressFields { percent: None }.to_fields(),
            work(json!({}))
        );
        assert_eq!(
            ProgressFields { percent: Some(40) }.to_fields(),
            work(json!({"percent": 40}))
        );
    }

    #[test]
    fn a_percent_over_100_or_not_a_uint_reads_as_absent() {
        for percent in [json!(101), json!(256), json!(50.0), json!(-1), json!("50")] {
            assert_eq!(
                ProgressFields::read(&work(json!({ "percent": percent }))).percent,
                None,
                "{percent}"
            );
        }
    }

    #[test]
    fn only_cancel_true_reads_as_a_cancel() {
        assert_eq!(
            CancelNotice::read(&work(json!({"cancel": true, "other": 1}))),
            Some(CancelNotice)
        );
        for fields in [
            work(json!({"cancel": false})),
            work(json!({"cancel": "true"})),
            work(json!({"cancel": 1})),
            work(json!({})),
            json!({"cancel": true}),
        ] {
            assert_eq!(CancelNotice::read(&fields), None, "{fields}");
        }
    }

    #[test]
    fn a_cancel_notice_round_trips() {
        assert_eq!(CancelNotice.to_fields(), work(json!({"cancel": true})));
        assert_eq!(
            CancelNotice::read(&CancelNotice.to_fields()),
            Some(CancelNotice)
        );
    }

    #[test]
    fn expiry_comes_only_after_the_deadline() {
        assert!(!is_expired(None, u64::MAX));
        assert!(is_expired(Some(99), 100));
        assert!(is_expired(Some(0), 1));
        assert!(!is_expired(Some(101), 100));
        assert!(!is_expired(Some(100), 100));
    }

    #[test]
    fn the_appendix_d_profile_round_trips_in_key_order() {
        let text = r#"{"name":"coding","default":true,"params":[{"name":"repo","type":"str","required":true,"max_chars":200,"pattern":true},{"name":"ref","type":"str","max_chars":64}]}"#;
        let profile: ProfileDescriptor = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&profile).unwrap(), text);
        let params = profile.params.as_deref().unwrap();
        assert!(profile.default);
        assert!(params[0].required && params[0].pattern);
        assert_eq!(params[1].max_chars, Some(64));
        assert!(!params[1].required && !params[1].pattern);
    }

    #[test]
    fn absent_descriptor_keys_read_as_false_or_none_and_unknown_keys_are_ignored() {
        let text = r#"{"name":"review","colour":"red","params":[{"name":"mode","type":"uint","extra":1},{"name":"tone","type":"str","values":["calm","terse"]}]}"#;
        let profile: ProfileDescriptor = serde_json::from_str(text).unwrap();
        assert!(!profile.default);
        let params = profile.params.as_deref().unwrap();
        assert_eq!(params[0].kind, ParamType::Uint);
        assert_eq!(params[0].max_chars, None);
        assert_eq!(params[0].values, None);
        assert_eq!(
            serde_json::to_string(&profile).unwrap(),
            r#"{"name":"review","params":[{"name":"mode","type":"uint"},{"name":"tone","type":"str","values":["calm","terse"]}]}"#
        );

        let undescribed: ProfileDescriptor = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert_eq!(undescribed.params, None);
        let none: ProfileDescriptor = serde_json::from_str(r#"{"name":"x","params":[]}"#).unwrap();
        assert_eq!(none.params, Some(Vec::new()));
        assert_eq!(
            serde_json::to_string(&none).unwrap(),
            r#"{"name":"x","params":[]}"#
        );
    }

    #[test]
    fn param_types_spell_their_wire_names() {
        for (kind, wire) in [
            (ParamType::Str, "\"str\""),
            (ParamType::Uint, "\"uint\""),
            (ParamType::Bool, "\"bool\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ParamType>(wire).unwrap(), kind);
        }
    }

    fn param(kind: ParamType) -> ParamDescriptor {
        ParamDescriptor {
            name: "p".to_string(),
            kind,
            required: false,
            max_chars: None,
            values: None,
            pattern: false,
        }
    }

    #[test]
    fn check_accepts_a_value_of_the_declared_type() {
        assert_eq!(param(ParamType::Str).check(&json!("anything")), Ok(()));
        assert_eq!(param(ParamType::Uint).check(&json!(0)), Ok(()));
        assert_eq!(param(ParamType::Uint).check(&json!(u64::MAX)), Ok(()));
        assert_eq!(param(ParamType::Bool).check(&json!(false)), Ok(()));
    }

    #[test]
    fn check_refuses_a_value_of_the_wrong_type() {
        let cases = [
            (ParamType::Str, json!(1)),
            (ParamType::Str, json!(null)),
            (ParamType::Uint, json!(1.0)),
            (ParamType::Uint, json!(-1)),
            (ParamType::Uint, json!("1")),
            (ParamType::Bool, json!("true")),
            (ParamType::Bool, json!(1)),
        ];
        for (kind, value) in cases {
            assert_eq!(
                param(kind).check(&value),
                Err(ParamViolation::WrongType { expected: kind }),
                "{value}"
            );
        }
    }

    #[test]
    fn check_counts_max_chars_in_unicode_scalar_values() {
        let capped = ParamDescriptor {
            max_chars: Some(3),
            ..param(ParamType::Str)
        };
        assert_eq!(capped.check(&json!("\u{e9}\u{e9}\u{e9}")), Ok(()));
        assert_eq!(
            capped.check(&json!("abcd")),
            Err(ParamViolation::TooLong { max_chars: 3 })
        );
    }

    #[test]
    fn check_refuses_a_str_outside_values() {
        let listed = ParamDescriptor {
            values: Some(vec!["main".to_string(), "dev".to_string()]),
            ..param(ParamType::Str)
        };
        assert_eq!(listed.check(&json!("dev")), Ok(()));
        assert_eq!(listed.check(&json!("Dev")), Err(ParamViolation::NotAllowed));
        assert_eq!(listed.check(&json!("")), Err(ParamViolation::NotAllowed));
    }

    /// The run protocol is the one part of `crate::worker_run` the work module may name.
    fn reaches_outside_the_protocol(line: &str) -> bool {
        const PROTOCOL: &str = "crate::worker_run::protocol";
        let mut rest = String::new();
        let mut tail = line;
        while let Some(at) = tail.find(PROTOCOL) {
            let after = &tail[at + PROTOCOL.len()..];
            let whole_name = !after.starts_with(|c: char| c.is_alphanumeric() || c == '_');
            let keep = if whole_name { at } else { at + PROTOCOL.len() };
            rest.push_str(&tail[..keep]);
            rest.push(' ');
            tail = after;
        }
        rest.push_str(tail);
        ["crate::runs", "crate::sandbox", "crate::worker"]
            .iter()
            .any(|needle| rest.contains(needle))
    }

    #[test]
    fn only_the_run_protocol_is_exempt_from_the_reach_check() {
        for allowed in [
            "use crate::worker_run::protocol::{RunPlan};",
            "use crate::worker_run::protocol;",
            "let v = crate::worker_run::protocol::PROTOCOL_VERSION;",
        ] {
            assert!(!reaches_outside_the_protocol(allowed), "{allowed}");
        }
        for refused in [
            "use crate::worker_run::launch;",
            "use crate::worker::runs_bridge;",
            "crate::worker;",
            "crate::runs::x",
            "crate::sandbox::x",
            "use crate::worker_run::protocolx;",
            "use crate::worker_run::protocol::Step; use crate::worker_run::launch;",
        ] {
            assert!(reaches_outside_the_protocol(refused), "{refused}");
        }
    }

    #[test]
    fn the_work_module_never_reaches_into_runs_sandbox_or_worker() {
        let work = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh")
            .join("work");
        let mut hits = Vec::new();
        for path in source_scan::rust_files(&[&work]) {
            for (index, line) in source_scan::production_code(&path).iter().enumerate() {
                if reaches_outside_the_protocol(line) {
                    hits.push(format!(
                        "{}:{}",
                        source_scan::crate_relative(&path),
                        index + 1
                    ));
                }
            }
        }
        assert!(
            hits.is_empty(),
            "mesh::work reaches outside the protocol: {hits:?}"
        );
    }
}
