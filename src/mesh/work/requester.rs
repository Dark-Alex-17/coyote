//! What a requester sends a worker: a task checked against the worker's last status card
//! (spec sections 5 and 6), and the notice that asks for a task to be stopped (spec
//! section 7.6).

use super::constants::{WORK_PARAMS_MAX, WORK_PROFILE_MAX_CHARS};
use super::fields::{CancelNotice, ParamDescriptor, ParamType, ParamViolation, TaskFields};
use crate::mesh::card::StatusCard;
use crate::mesh::message::{OutboundPeer, PartLimits, PeerKind, RawPart, SendError};

use serde_json::{Map, Value};
use std::fmt;

/// The capability a worker's card lists when it takes tasks from this identity.
pub(crate) const WORK_CAP: &str = "work";

/// A cancel notice's text when the caller gives none.
pub(crate) const CANCEL_TEXT: &str = "cancel";

/// A task as the caller asked for it, before the card has been consulted.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskDraft<'a> {
    /// `None` asks for the worker's default profile.
    pub profile: Option<&'a str>,
    pub params: Map<String, Value>,
    /// `None` never expires.
    pub expires_in_secs: Option<u64>,
    pub thread: Option<String>,
    pub files: Vec<RawPart>,
    pub title: Option<&'a str>,
    pub text: &'a str,
}

impl<'a> TaskDraft<'a> {
    /// The task for the worker whose last card is `card`, at `now` Unix seconds. A worker
    /// whose card is unknown or lacks the `work` cap is refused, as spec section 5 has a
    /// requester never send such a worker a task. The params are checked against the
    /// profile's descriptor only when the card describes them; otherwise the worker is
    /// left to judge them.
    pub(crate) fn build(
        self,
        card: Option<&StatusCard>,
        now: u64,
    ) -> Result<OutboundPeer, DraftError> {
        let card = card
            .filter(|card| card.caps.iter().any(|cap| cap == WORK_CAP))
            .ok_or(DraftError::NoWorkCap)?;
        if let Some(profile) = self.profile {
            let chars = profile.chars().count();
            if chars > WORK_PROFILE_MAX_CHARS {
                return Err(DraftError::ProfileTooLong { chars });
            }
        }
        if self.params.len() > WORK_PARAMS_MAX {
            return Err(DraftError::TooManyParams {
                count: self.params.len(),
            });
        }
        if let Some((name, _)) = self.params.iter().find(|(_, value)| !is_scalar(value)) {
            return Err(DraftError::ParamNotScalar(name.clone()));
        }
        let expires_at_secs = match self.expires_in_secs {
            None => None,
            Some(0) => return Err(DraftError::BadExpiry),
            Some(secs) => Some(now.saturating_add(secs)),
        };
        if let Some(declared) = described_params(card, self.profile) {
            check_params(declared, &self.params)?;
        }
        let fields = TaskFields {
            profile: self.profile.map(str::to_string),
            params: self.params,
            expires_at_secs,
        }
        .to_fields();
        OutboundPeer::with_parts(
            PeerKind::Task,
            self.text,
            self.title,
            None,
            Some(fields),
            self.files,
            &PartLimits::default(),
        )
        .and_then(|out| out.with_thread(self.thread))
        .map_err(DraftError::Outbound)
    }
}

fn is_scalar(value: &Value) -> bool {
    match value {
        Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => number.is_i64() || number.is_u64(),
        _ => false,
    }
}

/// The params the card declares for the profile the task names, or for its default
/// profile when it names none. `None` when the card leaves them undescribed, marks no
/// default, or does not list the named profile: a receiver skips some card entries
/// (spec section 5), so a missing name is no proof the worker lacks the profile.
pub(crate) fn described_params<'c>(
    card: &'c StatusCard,
    profile: Option<&str>,
) -> Option<&'c [ParamDescriptor]> {
    let profiles = &card.work.as_ref()?.profiles;
    let descriptor = match profile {
        Some(name) => profiles.iter().find(|descriptor| descriptor.name == name),
        None => profiles.iter().find(|descriptor| descriptor.default),
    }?;
    descriptor.params.as_deref()
}

/// A described profile lists every param it takes and no other (spec section 5), so a
/// param it does not list, or a required one left out, would only draw `invalid_params`.
fn check_params(
    declared: &[ParamDescriptor],
    params: &Map<String, Value>,
) -> Result<(), DraftError> {
    for (name, value) in params {
        let descriptor = declared
            .iter()
            .find(|descriptor| descriptor.name == *name)
            .ok_or_else(|| DraftError::UndeclaredParam(name.clone()))?;
        descriptor
            .check(value)
            .map_err(|violation| DraftError::InvalidParam {
                name: name.clone(),
                violation,
            })?;
    }
    match declared
        .iter()
        .find(|descriptor| descriptor.required && !params.contains_key(&descriptor.name))
    {
        Some(missing) => Err(DraftError::MissingParam(missing.name.clone())),
        None => Ok(()),
    }
}

/// `check_params` with the refusal in words, for a form checked as it is typed.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2001: the task send dialog calls it")
)]
pub(crate) fn check_task_params(
    declared: &[ParamDescriptor],
    params: &Map<String, Value>,
) -> Result<(), String> {
    check_params(declared, params).map_err(|err| err.to_string())
}

/// A request that a task be stopped, sent as an interim notice on it.
#[derive(Debug, Clone)]
pub(crate) struct CancelDraft<'a> {
    pub task_id: &'a str,
    pub text: &'a str,
    pub title: Option<&'a str>,
    pub thread: Option<String>,
}

impl CancelDraft<'_> {
    pub(crate) fn build(self) -> Result<OutboundPeer, SendError> {
        OutboundPeer::new(
            PeerKind::Message,
            self.text,
            self.title,
            Some(self.task_id),
            Some(CancelNotice.to_fields()),
        )?
        .with_thread(self.thread)
    }
}

/// Why a task was not sent. Nothing reached the wire for any of them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DraftError {
    /// The worker's last card is unknown or does not list the `work` cap.
    NoWorkCap,
    ProfileTooLong {
        chars: usize,
    },
    TooManyParams {
        count: usize,
    },
    ParamsNotAMap,
    ParamNotScalar(String),
    UndeclaredParam(String),
    MissingParam(String),
    InvalidParam {
        name: String,
        violation: ParamViolation,
    },
    BadExpiry,
    /// The message itself broke a cap, such as content over `PEER_CONTENT_MAX_CHARS`.
    Outbound(SendError),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWorkCap => write!(
                f,
                "that session's last status card does not list `work` in its caps, or no card from it is known, so it is not known to take tasks from you. Read its card with mesh__peers with_status: true; send a task only to a session whose card lists `work`"
            ),
            Self::ProfileTooLong { chars } => write!(
                f,
                "profile is {chars} characters, above the {WORK_PROFILE_MAX_CHARS}-character limit"
            ),
            Self::TooManyParams { count } => write!(
                f,
                "params has {count} keys, above the limit of {WORK_PARAMS_MAX}"
            ),
            Self::ParamsNotAMap => write!(
                f,
                "params must be an object of string, integer or boolean values"
            ),
            Self::ParamNotScalar(name) => {
                write!(f, "param \"{name}\" is not a string, integer or boolean")
            }
            Self::UndeclaredParam(name) => write!(
                f,
                "the profile does not declare param \"{name}\"; its card lists every param it takes"
            ),
            Self::MissingParam(name) => write!(f, "the profile requires param \"{name}\""),
            Self::InvalidParam { name, violation } => match violation {
                ParamViolation::WrongType { expected } => {
                    write!(f, "param \"{name}\" must be {}", type_words(*expected))
                }
                ParamViolation::TooLong { max_chars } => write!(
                    f,
                    "param \"{name}\" is longer than its {max_chars}-character limit"
                ),
                ParamViolation::NotAllowed => write!(
                    f,
                    "param \"{name}\" is not one of the values the profile allows"
                ),
            },
            Self::BadExpiry => write!(
                f,
                "expires_in_secs must be a whole number of seconds, at least 1"
            ),
            Self::Outbound(err) => write!(f, "{err}"),
        }
    }
}

fn type_words(kind: ParamType) -> &'static str {
    match kind {
        ParamType::Str => "a string",
        ParamType::Uint => "a whole number of at least 0",
        ParamType::Bool => "true or false",
    }
}

impl From<DraftError> for SendError {
    fn from(err: DraftError) -> Self {
        match err {
            DraftError::Outbound(err) => err,
            other => SendError::InvalidWork(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::card::build_card;
    use crate::mesh::message::PEER_CONTENT_MAX_CHARS;
    use crate::mesh::work::card::WorkOffer;
    use crate::mesh::work::fields::ProfileDescriptor;
    use serde_json::json;
    use std::time::SystemTime;

    const NOW: u64 = 1_700_000_000;

    fn card(caps: &[&str], work: Option<WorkOffer>) -> StatusCard {
        let caps: Vec<String> = caps.iter().map(|cap| cap.to_string()).collect();
        let mut card = build_card(None, None, None, None, None, &caps, SystemTime::now());
        card.caps = caps;
        card.work = work;
        card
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

    fn coding_offer() -> WorkOffer {
        WorkOffer {
            profiles: vec![
                ProfileDescriptor {
                    name: "coding".to_string(),
                    default: true,
                    params: Some(vec![
                        ParamDescriptor {
                            required: true,
                            max_chars: Some(8),
                            pattern: true,
                            ..param("repo", ParamType::Str)
                        },
                        ParamDescriptor {
                            values: Some(vec!["main".to_string(), "dev".to_string()]),
                            ..param("ref", ParamType::Str)
                        },
                        param("depth", ParamType::Uint),
                        param("dry", ParamType::Bool),
                    ]),
                },
                ProfileDescriptor {
                    name: "review".to_string(),
                    default: false,
                    params: None,
                },
            ],
        }
    }

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn draft(profile: Option<&str>, params: Map<String, Value>) -> TaskDraft<'_> {
        TaskDraft {
            profile,
            params,
            text: "fix the build",
            ..TaskDraft::default()
        }
    }

    #[test]
    fn a_task_built_against_a_card_offer_carries_its_work_fields() {
        let card = card(&["message", "work"], Some(coding_offer()));
        let out = TaskDraft {
            expires_in_secs: Some(60),
            thread: Some("t-1".to_string()),
            title: Some("build"),
            ..draft(
                Some("coding"),
                params(json!({"repo": "coyote", "ref": "dev", "depth": 3, "dry": true})),
            )
        }
        .build(Some(&card), NOW)
        .unwrap();

        assert_eq!(out.kind, PeerKind::Task);
        assert_eq!(out.in_reply_to, None);
        assert_eq!(out.content, "fix the build");
        assert_eq!(out.title.as_deref(), Some("build"));
        assert_eq!(out.thread.as_deref(), Some("t-1"));
        assert_eq!(
            out.fields,
            Some(json!({"work": {
                "profile": "coding",
                "params": {"repo": "coyote", "ref": "dev", "depth": 3, "dry": true},
                "expires_at_secs": NOW + 60,
            }}))
        );
        assert_eq!(
            TaskFields::read(out.fields.as_ref().unwrap()).unwrap(),
            TaskFields {
                profile: Some("coding".to_string()),
                params: params(json!({"repo": "coyote", "ref": "dev", "depth": 3, "dry": true})),
                expires_at_secs: Some(NOW + 60),
            }
        );
    }

    #[test]
    fn a_task_with_nothing_but_text_carries_an_empty_work_map() {
        let card = card(&["work"], None);
        let out = draft(None, Map::new()).build(Some(&card), NOW).unwrap();
        assert_eq!(out.fields, Some(json!({"work": {}})));
    }

    #[test]
    fn a_task_is_refused_without_the_work_cap_or_without_a_card() {
        let no_cap = card(&["message"], Some(coding_offer()));
        for card in [None, Some(&no_cap)] {
            assert_eq!(
                draft(Some("coding"), Map::new()).build(card, NOW),
                Err(DraftError::NoWorkCap),
                "{card:?}"
            );
        }
        let near_miss = card(&["Work", "works"], None);
        assert_eq!(
            draft(None, Map::new()).build(Some(&near_miss), NOW),
            Err(DraftError::NoWorkCap)
        );
    }

    #[test]
    fn the_pre_check_accepts_params_that_fit_the_descriptor() {
        let card = card(&["work"], Some(coding_offer()));
        for given in [
            json!({"repo": "coyote"}),
            json!({"repo": "any/path", "ref": "main", "depth": 0, "dry": false}),
        ] {
            assert!(
                draft(Some("coding"), params(given.clone()))
                    .build(Some(&card), NOW)
                    .is_ok(),
                "{given}"
            );
        }
    }

    #[test]
    fn the_pre_check_refuses_a_param_that_breaks_the_descriptor_and_names_it() {
        let card = card(&["work"], Some(coding_offer()));
        let cases = [
            (
                json!({"repo": "coyote", "depth": -1}),
                DraftError::InvalidParam {
                    name: "depth".to_string(),
                    violation: ParamViolation::WrongType {
                        expected: ParamType::Uint,
                    },
                },
                "param \"depth\" must be a whole number of at least 0",
            ),
            (
                json!({"repo": "coyote", "dry": "yes"}),
                DraftError::InvalidParam {
                    name: "dry".to_string(),
                    violation: ParamViolation::WrongType {
                        expected: ParamType::Bool,
                    },
                },
                "param \"dry\" must be true or false",
            ),
            (
                json!({"repo": "far-too-long"}),
                DraftError::InvalidParam {
                    name: "repo".to_string(),
                    violation: ParamViolation::TooLong { max_chars: 8 },
                },
                "param \"repo\" is longer than its 8-character limit",
            ),
            (
                json!({"repo": "coyote", "ref": "Main"}),
                DraftError::InvalidParam {
                    name: "ref".to_string(),
                    violation: ParamViolation::NotAllowed,
                },
                "param \"ref\" is not one of the values the profile allows",
            ),
            (
                json!({"repo": "coyote", "colour": "red"}),
                DraftError::UndeclaredParam("colour".to_string()),
                "the profile does not declare param \"colour\"; its card lists every param it takes",
            ),
            (
                json!({"ref": "dev"}),
                DraftError::MissingParam("repo".to_string()),
                "the profile requires param \"repo\"",
            ),
        ];
        for (given, expected, text) in cases {
            let err = draft(Some("coding"), params(given.clone()))
                .build(Some(&card), NOW)
                .unwrap_err();
            assert_eq!(err, expected, "{given}");
            assert_eq!(err.to_string(), text, "{given}");
        }
    }

    #[test]
    fn the_live_param_check_words_each_refusal_as_the_draft_does() {
        let declared = [
            param("pr", ParamType::Uint),
            param("x", ParamType::Str),
            param("b", ParamType::Bool),
            ParamDescriptor {
                max_chars: Some(4),
                ..param("short", ParamType::Str)
            },
            ParamDescriptor {
                values: Some(vec!["main".to_string()]),
                ..param("ref", ParamType::Str)
            },
            ParamDescriptor {
                required: true,
                ..param("repo", ParamType::Str)
            },
        ];
        let cases = [
            (
                json!({"repo": "r", "pr": "7"}),
                "param \"pr\" must be a whole number of at least 0",
            ),
            (json!({"repo": "r", "x": 7}), "param \"x\" must be a string"),
            (
                json!({"repo": "r", "b": "yes"}),
                "param \"b\" must be true or false",
            ),
            (
                json!({"repo": "r", "short": "longer"}),
                "param \"short\" is longer than its 4-character limit",
            ),
            (
                json!({"repo": "r", "ref": "dev"}),
                "param \"ref\" is not one of the values the profile allows",
            ),
            (json!({"pr": 7}), "the profile requires param \"repo\""),
            (
                json!({"repo": "r", "nope": 1}),
                "the profile does not declare param \"nope\"; its card lists every param it takes",
            ),
        ];
        for (given, text) in cases {
            assert_eq!(
                check_task_params(&declared, &params(given.clone())),
                Err(text.to_string()),
                "{given}"
            );
        }
        assert_eq!(
            check_task_params(
                &[param("x", ParamType::Bool)],
                &params(json!({"x": "true"}))
            ),
            Err("param \"x\" must be true or false".to_string())
        );
        assert_eq!(
            check_task_params(
                &declared,
                &params(
                    json!({"repo": "r", "pr": 7, "x": "y", "b": true, "short": "abcd", "ref": "main"})
                )
            ),
            Ok(())
        );
    }

    #[test]
    fn an_omitted_profile_is_checked_against_the_default_descriptor() {
        let card = card(&["work"], Some(coding_offer()));
        assert_eq!(
            draft(None, Map::new()).build(Some(&card), NOW),
            Err(DraftError::MissingParam("repo".to_string()))
        );
        let mut no_default = coding_offer();
        no_default.profiles[0].default = false;
        let card = self::card(&["work"], Some(no_default));
        assert!(draft(None, Map::new()).build(Some(&card), NOW).is_ok());
    }

    #[test]
    fn an_undescribed_profile_or_card_sends_the_params_unchecked() {
        let unchecked = params(json!({"anything": "goes", "depth": -4}));
        let described = card(&["work"], Some(coding_offer()));
        let undescribed = card(&["work"], None);
        for (card, profile) in [
            (&described, Some("review")),
            (&undescribed, Some("coding")),
            (&undescribed, Some("unlisted")),
            (&undescribed, None),
        ] {
            let out = draft(profile, unchecked.clone())
                .build(Some(card), NOW)
                .unwrap();
            assert_eq!(
                out.fields.unwrap()["work"]["params"],
                json!({"anything": "goes", "depth": -4}),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn a_profile_the_card_does_not_list_is_sent_with_its_params_unchecked() {
        let card = card(&["work"], Some(coding_offer()));
        let out = draft(Some("deploy"), params(json!({"colour": "red"})))
            .build(Some(&card), NOW)
            .unwrap();
        let fields = out.fields.unwrap();
        assert_eq!(fields["work"]["profile"], json!("deploy"));
        assert_eq!(fields["work"]["params"], json!({"colour": "red"}));
    }

    #[test]
    fn a_task_breaking_a_shape_rule_is_refused_at_each_cap() {
        let card = card(&["work"], None);
        let long_profile = "p".repeat(WORK_PROFILE_MAX_CHARS + 1);
        let at_cap = "p".repeat(WORK_PROFILE_MAX_CHARS);
        assert_eq!(
            draft(Some(&long_profile), Map::new()).build(Some(&card), NOW),
            Err(DraftError::ProfileTooLong {
                chars: WORK_PROFILE_MAX_CHARS + 1
            })
        );
        assert!(
            draft(Some(&at_cap), Map::new())
                .build(Some(&card), NOW)
                .is_ok()
        );

        let nine: Map<String, Value> = (0..=WORK_PARAMS_MAX)
            .map(|n| (format!("p{n}"), json!(n)))
            .collect();
        assert_eq!(
            draft(None, nine).build(Some(&card), NOW),
            Err(DraftError::TooManyParams { count: 9 })
        );
        let eight: Map<String, Value> = (0..WORK_PARAMS_MAX)
            .map(|n| (format!("p{n}"), json!(n)))
            .collect();
        assert!(draft(None, eight).build(Some(&card), NOW).is_ok());

        for value in [json!(1.5), json!(null), json!([1]), json!({"a": 1})] {
            assert_eq!(
                draft(None, params(json!({ "p": value }))).build(Some(&card), NOW),
                Err(DraftError::ParamNotScalar("p".to_string())),
                "{value}"
            );
        }

        assert_eq!(
            TaskDraft {
                expires_in_secs: Some(0),
                ..draft(None, Map::new())
            }
            .build(Some(&card), NOW),
            Err(DraftError::BadExpiry)
        );
        let out = TaskDraft {
            expires_in_secs: Some(u64::MAX),
            ..draft(None, Map::new())
        }
        .build(Some(&card), NOW)
        .unwrap();
        assert_eq!(
            out.fields.unwrap()["work"]["expires_at_secs"],
            json!(u64::MAX)
        );

        let long_text = "x".repeat(PEER_CONTENT_MAX_CHARS + 1);
        assert_eq!(
            TaskDraft {
                text: &long_text,
                ..draft(None, Map::new())
            }
            .build(Some(&card), NOW),
            Err(DraftError::Outbound(SendError::ContentTooLong {
                chars: PEER_CONTENT_MAX_CHARS + 1,
                max: PEER_CONTENT_MAX_CHARS,
            }))
        );
    }

    #[test]
    fn a_draft_error_becomes_an_invalid_work_send_error_unless_the_message_broke_a_cap() {
        assert_eq!(
            SendError::from(DraftError::BadExpiry),
            SendError::InvalidWork(DraftError::BadExpiry.to_string())
        );
        let too_long = SendError::ContentTooLong { chars: 2, max: 1 };
        assert_eq!(
            SendError::from(DraftError::Outbound(too_long.clone())),
            too_long
        );
    }

    #[test]
    fn a_cancel_notice_is_a_message_on_the_task_with_cancel_true() {
        let out = CancelDraft {
            task_id: "t-1",
            text: CANCEL_TEXT,
            title: None,
            thread: Some("t-root".to_string()),
        }
        .build()
        .unwrap();
        assert_eq!(out.kind, PeerKind::Message);
        assert_eq!(out.in_reply_to.as_deref(), Some("t-1"));
        assert_eq!(out.content, CANCEL_TEXT);
        assert_eq!(out.thread.as_deref(), Some("t-root"));
        assert_eq!(out.fields, Some(json!({"work": {"cancel": true}})));
        assert_eq!(
            CancelNotice::read(out.fields.as_ref().unwrap()),
            Some(CancelNotice)
        );

        let worded = CancelDraft {
            task_id: "t-1",
            text: "no longer needed",
            title: None,
            thread: None,
        }
        .build()
        .unwrap();
        assert_eq!(worded.content, "no longer needed");
        assert_eq!(worded.thread, None);

        assert_eq!(
            CancelDraft {
                task_id: "not an id",
                text: CANCEL_TEXT,
                title: None,
                thread: None,
            }
            .build(),
            Err(SendError::InvalidFields("in_reply_to is not a message id"))
        );
    }
}
