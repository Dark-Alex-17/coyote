//! A timestamp field kept as the text it was read or written as, with its parse cached
//! so readers do not parse the same text again.

use crate::mesh::{parse_rfc3339, rfc3339_utc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::time::SystemTime;

/// Serializes, compares and debug-prints as its text alone, exactly as a `String` would.
/// Text that is not RFC 3339 still loads, with no time, so each store keeps its own
/// refusal for it. There is deliberately no ordering: a sort says whether it orders by
/// `raw` or by `time`, which disagree across offsets.
#[derive(Clone)]
pub(crate) struct Rfc3339 {
    raw: String,
    /// Always `parse_rfc3339(&raw)`.
    time: Option<SystemTime>,
}

impl Rfc3339 {
    fn new(raw: String) -> Self {
        let time = parse_rfc3339(&raw);
        Self { raw, time }
    }

    /// `time` as `rfc3339_utc` renders it, which drops sub-second precision and clamps
    /// at the calendar ends, so `time()` is the rendered time rather than `time`.
    pub(crate) fn at(time: SystemTime) -> Self {
        Self::new(rfc3339_utc(time))
    }

    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    pub(crate) fn time(&self) -> Option<SystemTime> {
        self.time
    }
}

impl From<String> for Rfc3339 {
    fn from(raw: String) -> Self {
        Self::new(raw)
    }
}

impl From<&str> for Rfc3339 {
    fn from(raw: &str) -> Self {
        Self::new(raw.to_string())
    }
}

impl PartialEq for Rfc3339 {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl Eq for Rfc3339 {}

impl PartialEq<str> for Rfc3339 {
    fn eq(&self, other: &str) -> bool {
        self.raw == other
    }
}

impl PartialEq<&str> for Rfc3339 {
    fn eq(&self, other: &&str) -> bool {
        self.raw == *other
    }
}

impl PartialEq<String> for Rfc3339 {
    fn eq(&self, other: &String) -> bool {
        self.raw == *other
    }
}

impl fmt::Debug for Rfc3339 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.raw.as_str(), f)
    }
}

impl Serialize for Rfc3339 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for Rfc3339 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const STAMPS: [(&str, bool); 5] = [
        ("2026-09-21T14:13:20Z", true),
        ("2026-09-21T16:13:20+02:00", true),
        ("2026-09-21T14:13:20.123456Z", true),
        ("yesterday", false),
        ("", false),
    ];

    #[test]
    fn serde_round_trips_the_text_byte_for_byte() {
        for (text, _) in STAMPS {
            let json = serde_json::to_string(text).unwrap();
            let stamp: Rfc3339 = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&stamp).unwrap(), json, "{text:?}");
            assert_eq!(stamp.raw(), text);
        }
    }

    #[test]
    fn any_text_deserializes_and_only_rfc3339_has_a_time() {
        for (text, parses) in STAMPS {
            let stamp: Rfc3339 = serde_json::from_str(&serde_json::to_string(text).unwrap())
                .unwrap_or_else(|err| panic!("{text:?}: {err}"));
            assert_eq!(stamp.time().is_some(), parses, "{text:?}");
            assert_eq!(stamp.time(), parse_rfc3339(text), "{text:?}");
        }
    }

    #[test]
    fn a_non_string_value_is_refused_as_a_string_field_would_be() {
        let as_string = serde_json::from_str::<String>("7").unwrap_err().to_string();
        let as_stamp = serde_json::from_str::<Rfc3339>("7")
            .unwrap_err()
            .to_string();
        assert_eq!(as_stamp, as_string);
    }

    #[test]
    fn debug_prints_as_the_text_would() {
        for (text, _) in STAMPS {
            let stamp = Rfc3339::from(text);
            assert_eq!(format!("{stamp:?}"), format!("{:?}", text.to_string()));
        }
    }

    #[test]
    fn equality_is_on_the_text_alone() {
        let utc = Rfc3339::from("2026-09-21T14:13:20Z");
        let offset = Rfc3339::from("2026-09-21T16:13:20+02:00");
        assert_eq!(utc.time(), offset.time());
        assert_ne!(utc, offset);
        assert_eq!(utc, Rfc3339::from("2026-09-21T14:13:20Z".to_string()));
        assert_eq!(utc, "2026-09-21T14:13:20Z");
        assert_eq!(utc, *"2026-09-21T14:13:20Z");
        assert_eq!(utc, "2026-09-21T14:13:20Z".to_string());
    }

    #[test]
    fn at_caches_the_time_its_text_parses_to() {
        let epoch = SystemTime::UNIX_EPOCH;
        let clamp = Duration::from_secs(u64::MAX / 4);
        // Windows holds SystemTime as FILETIME (years 1601 to 30828), so the fixed far legs
        // stay inside that range and the clamp legs only run where they are representable.
        let times = [
            epoch + Duration::new(1_790_000_000, 123_456_789),
            epoch + Duration::from_secs(900_000_000_000),
            epoch - Duration::from_secs(11_000_000_000),
        ]
        .into_iter()
        .chain(epoch.checked_add(clamp))
        .chain(epoch.checked_sub(clamp));
        for time in times {
            let stamp = Rfc3339::at(time);
            assert_eq!(stamp.raw(), rfc3339_utc(time));
            assert_eq!(stamp.time(), parse_rfc3339(&rfc3339_utc(time)));
        }
    }
}
