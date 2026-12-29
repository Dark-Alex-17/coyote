//! Steers: a trusted peer's proposal, answered by the model in any turn or by the owner.

pub(crate) mod answer;
mod eligibility;
pub(crate) mod handoff;
mod notice;
pub(crate) mod review;
mod turn;

pub(crate) use eligibility::{Eligibility, Policy, SteerRef};
pub(crate) use notice::SteerNotice;
pub(crate) use turn::NotedStep;

use crate::mesh::canonical_hash;
use crate::mesh::message::PEER_ID_MAX_CHARS;
use crate::mesh::pending::SteerMark;
use crate::mesh::trust::SteeringGrant;

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

const PREFIX: &str = "steer";

pub(crate) const PENDING_STEER_LEAD: &str = " . steer . ";
pub(crate) const PENDING_STEER_TURN_BEGUN: &str = " . steer . turn begun";
pub(crate) const PENDING_STEER_HANDED: &str = " . steer . handed to your model";
pub(crate) const PENDING_STEER_NO_TURN_YET: &str = " . steer . no turn yet";

/// How far an open steer got, read from its mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SteerProgress {
    TurnBegun,
    /// Handed to the model on some turn other than its own.
    Handed,
    NoTurnYet,
}

impl SteerProgress {
    pub(crate) fn of(mark: &SteerMark) -> Self {
        if mark.turn_begun {
            SteerProgress::TurnBegun
        } else if mark.delivered {
            SteerProgress::Handed
        } else {
            SteerProgress::NoTurnYet
        }
    }

    /// `turn begun`, `handed to your model` or `no turn yet`: the pending list's steer
    /// segment without its lead.
    pub(crate) fn text(&self) -> &'static str {
        let pending = match self {
            SteerProgress::TurnBegun => PENDING_STEER_TURN_BEGUN,
            SteerProgress::Handed => PENDING_STEER_HANDED,
            SteerProgress::NoTurnYet => PENDING_STEER_NO_TURN_YET,
        };
        &pending[PENDING_STEER_LEAD.len()..]
    }
}

/// `6 per hour` or `unlimited`, the grant's own bound or else `default`, the
/// `mesh.steering.max_per_hour` setting, which is then named as yours.
pub(crate) fn grant_bound_text(grant: &SteeringGrant, default: u32) -> String {
    let bound = match grant.max_per_hour_or(default) {
        0 => "unlimited".to_string(),
        n => format!("{n} per hour"),
    };
    match grant.max_per_hour {
        Some(_) => bound,
        None => format!("{bound} (your default)"),
    }
}

/// A node-minted, opaque handle naming one filed steer: the sender's identity and
/// destination hashes and the peer's message id. Its text form is
/// `steer:<identity>:<destination>:<message id>`, the message id base64url-encoded
/// without padding so a peer id holding `:` stays unambiguous.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SteerHandle {
    identity: String,
    destination: String,
    correlation_id: String,
}

impl SteerHandle {
    /// Refuses a hash that is not 32 hex characters and a message id that is empty or
    /// longer than `PEER_ID_MAX_CHARS`; hashes are stored lower-cased.
    pub(crate) fn mint(identity: &str, destination: &str, correlation_id: &str) -> Result<Self> {
        let Some(identity) = canonical_hash(identity) else {
            bail!("A steer's sender user ID is not 32 hex characters; refusing to file it.");
        };
        let Some(destination) = canonical_hash(destination) else {
            bail!(
                "A steer's sender session address is not 32 hex characters; refusing to file it."
            );
        };
        if !valid_correlation_id(correlation_id) {
            bail!(
                "A steer's message id is empty or longer than {PEER_ID_MAX_CHARS} characters; refusing to file it."
            );
        }
        Ok(Self {
            identity,
            destination,
            correlation_id: correlation_id.to_string(),
        })
    }

    /// The exact inverse of `Display`: only the text a handle displays as parses.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let fields: Vec<&str> = text.split(':').collect();
        let [PREFIX, identity, destination, encoded] = fields.as_slice() else {
            bail!("'{text}' is not a steer handle.");
        };
        for hash in [identity, destination] {
            if canonical_hash(hash).as_deref() != Some(*hash) {
                bail!("'{text}' is not a steer handle: a hash is not 32 lowercase hex characters.");
            }
        }
        let correlation_id = URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|id| valid_correlation_id(id) && URL_SAFE_NO_PAD.encode(id) == *encoded);
        let Some(correlation_id) = correlation_id else {
            bail!("'{text}' is not a steer handle: the message id is not a valid encoding.");
        };
        Ok(Self {
            identity: identity.to_string(),
            destination: destination.to_string(),
            correlation_id,
        })
    }

    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    pub(crate) fn destination(&self) -> &str {
        &self.destination
    }

    pub(crate) fn correlation_id(&self) -> &str {
        &self.correlation_id
    }
}

fn valid_correlation_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= PEER_ID_MAX_CHARS
}

impl fmt::Display for SteerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{PREFIX}:{}:{}:{}",
            self.identity,
            self.destination,
            URL_SAFE_NO_PAD.encode(&self.correlation_id)
        )
    }
}

impl Serialize for SteerHandle {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SteerHandle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> String {
        "ab".repeat(16)
    }

    fn destination() -> String {
        "cd".repeat(16)
    }

    fn handle(correlation_id: &str) -> SteerHandle {
        SteerHandle::mint(&identity(), &destination(), correlation_id).unwrap()
    }

    #[test]
    fn a_handle_round_trips_through_its_text_and_json() {
        let longest = "z".repeat(PEER_ID_MAX_CHARS);
        for id in ["m-1", "a:b:c", "x", &longest, "\u{65e5}\u{672c}"] {
            let minted = handle(id);
            assert_eq!(minted.identity(), identity());
            assert_eq!(minted.destination(), destination());
            assert_eq!(minted.correlation_id(), id);
            let text = minted.to_string();
            assert_eq!(SteerHandle::parse(&text).unwrap(), minted);
            assert_eq!(SteerHandle::parse(&text).unwrap().to_string(), text);
            let json = serde_json::to_string(&minted).unwrap();
            assert_eq!(json, format!("\"{text}\""));
            assert_eq!(serde_json::from_str::<SteerHandle>(&json).unwrap(), minted);
        }
    }

    #[test]
    fn mint_lower_cases_the_hashes() {
        let minted = SteerHandle::mint(&"AB".repeat(16), &"CD".repeat(16), "m").unwrap();
        assert_eq!(minted, handle("m"));
    }

    #[test]
    fn each_progress_text_is_its_pending_segment_after_the_lead() {
        let cases = [
            (SteerProgress::TurnBegun, PENDING_STEER_TURN_BEGUN),
            (SteerProgress::Handed, PENDING_STEER_HANDED),
            (SteerProgress::NoTurnYet, PENDING_STEER_NO_TURN_YET),
        ];
        for (progress, pending) in cases {
            assert!(pending.starts_with(PENDING_STEER_LEAD), "{pending:?}");
            assert_eq!(format!("{PENDING_STEER_LEAD}{}", progress.text()), pending);
        }
    }

    #[test]
    fn two_message_ids_give_two_handles() {
        assert_ne!(handle("m-1"), handle("m-2"));
        assert_ne!(handle("m-1").to_string(), handle("m-2").to_string());
    }

    #[test]
    fn mint_refuses_a_bad_hash_or_message_id() {
        let (i, d) = (identity(), destination());
        let long = "z".repeat(PEER_ID_MAX_CHARS + 1);
        let short_hash = "a".repeat(31);
        let non_hex = "g".repeat(32);
        let cases = [
            (short_hash.as_str(), d.as_str(), "m"),
            (non_hex.as_str(), d.as_str(), "m"),
            ("", d.as_str(), "m"),
            (i.as_str(), short_hash.as_str(), "m"),
            (i.as_str(), d.as_str(), ""),
            (i.as_str(), d.as_str(), long.as_str()),
        ];
        for (identity, destination, id) in cases {
            assert!(
                SteerHandle::mint(identity, destination, id).is_err(),
                "{identity} {destination} {id}"
            );
        }
    }

    #[test]
    fn parse_refuses_malformed_handles() {
        let (i, d) = (identity(), destination());
        let good = URL_SAFE_NO_PAD.encode("m-1");
        let long = URL_SAFE_NO_PAD.encode("z".repeat(PEER_ID_MAX_CHARS + 1));
        let padded = URL_SAFE_NO_PAD.encode("ab") + "=";
        let upper = "AB".repeat(16);
        let short_hash = "a".repeat(31);
        let non_hex = "g".repeat(32);
        let not_utf8 = URL_SAFE_NO_PAD.encode([0xff, 0xfe]);
        let bad = [
            String::new(),
            format!("stear:{i}:{d}:{good}"),
            format!("Steer:{i}:{d}:{good}"),
            format!("steer:{i}:{good}"),
            format!("steer:{i}:{d}"),
            format!("steer:{i}:{d}:{good}:x"),
            format!("steer:{upper}:{d}:{good}"),
            format!("steer:{i}:{upper}:{good}"),
            format!("steer:{short_hash}:{d}:{good}"),
            format!("steer:{non_hex}:{d}:{good}"),
            format!("steer:{i}:{d}:!!!"),
            format!("steer:{i}:{d}:{}", URL_SAFE_NO_PAD.encode("m") + "+"),
            format!("steer:{i}:{d}:"),
            format!("steer:{i}:{d}:{long}"),
            format!("steer:{i}:{d}:{padded}"),
            format!("steer:{i}:{d}:{not_utf8}"),
            format!("steer:{i}:{d}:{good} "),
            format!(" steer:{i}:{d}:{good}"),
        ];
        for text in &bad {
            assert!(SteerHandle::parse(text).is_err(), "{text:?} parsed");
            let json = serde_json::to_string(text).unwrap();
            assert!(
                serde_json::from_str::<SteerHandle>(&json).is_err(),
                "{json} deserialized"
            );
        }
    }

    #[test]
    fn parse_refuses_a_non_canonical_encoding() {
        // "YR" decodes to the same byte as "YQ" only if trailing bits are ignored.
        let text = format!("steer:{}:{}:YR", identity(), destination());
        assert!(SteerHandle::parse(&text).is_err());
        assert_eq!(handle("a").to_string().rsplit(':').next(), Some("YQ"));
    }

    #[test]
    fn steer_progress_text_is_the_pending_segment_without_its_lead() {
        assert_eq!(SteerProgress::TurnBegun.text(), "turn begun");
        assert_eq!(SteerProgress::Handed.text(), "handed to your model");
        assert_eq!(SteerProgress::NoTurnYet.text(), "no turn yet");
    }

    fn grant(max_per_hour: Option<u32>) -> SteeringGrant {
        SteeringGrant {
            granted_at: std::time::SystemTime::UNIX_EPOCH,
            max_per_hour,
        }
    }

    #[test]
    fn a_grant_with_its_own_bound_names_only_that_bound() {
        assert_eq!(grant_bound_text(&grant(Some(3)), 6), "3 per hour");
    }

    #[test]
    fn a_grant_without_its_own_bound_names_the_default_as_yours() {
        assert_eq!(
            grant_bound_text(&grant(None), 6),
            "6 per hour (your default)"
        );
    }

    #[test]
    fn a_zero_bound_reads_unlimited() {
        assert_eq!(grant_bound_text(&grant(Some(0)), 6), "unlimited");
        assert_eq!(
            grant_bound_text(&grant(None), 0),
            "unlimited (your default)"
        );
    }
}
