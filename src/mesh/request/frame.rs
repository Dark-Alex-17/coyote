use crate::mesh::protocol::{MESH_PROTOCOL_VERSION, protocol_supported};
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::wire_extent::map_get;

use rmpv::Value;
pub(crate) use rns_transport::destination::request::{PathHash, RequestId};
use rns_transport::destination::{DestinationName, NAME_HASH_LENGTH};

/// Bytes of a destination name hash, the prefix of the full name hash Reticulum uses to
/// derive a destination address.
pub(crate) const NAME_HASH_LEN: usize = NAME_HASH_LENGTH;

const NAME_HASH_KEY: &str = "name_hash";
const BODY_KEY: &str = "body";
const VERSION_KEY: &str = "v";
const ENVELOPE_DUPES: Dupes = Dupes::LastWins;

/// The name hash of the instance a requester speaks for. It names nothing on its own: the
/// dispatcher derives the destination from it and the identity proven on the link, so a
/// peer can only ever claim an instance of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OriginName(pub [u8; NAME_HASH_LEN]);

impl OriginName {
    pub(crate) fn of(name: &DestinationName) -> Self {
        let mut bytes = [0; NAME_HASH_LEN];
        bytes.copy_from_slice(name.as_name_hash_slice());
        Self(bytes)
    }
}

/// A msgpack map with `v`, `name_hash` and `body` keys; every request body travels in one.
#[derive(Clone)]
pub(crate) struct Envelope {
    pub version: u16,
    pub origin: OriginName,
    pub body: Value,
}

/// Why a value is not an envelope this node will read. The version is judged first, so a
/// peer on another version hears that and never a verdict on a body it may have shaped
/// differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnvelopeError {
    /// `found` is `None` when the key is missing or not an unsigned 16-bit integer.
    UnsupportedVersion {
        found: Option<u16>,
    },
    Malformed,
}

impl Envelope {
    /// An envelope at the protocol version this node speaks; production code builds no other.
    pub(crate) fn new(origin: OriginName, body: Value) -> Self {
        Self {
            version: MESH_PROTOCOL_VERSION,
            origin,
            body,
        }
    }

    pub(crate) fn into_value(self) -> Value {
        Value::Map(vec![
            (Value::from(VERSION_KEY), Value::from(self.version)),
            (
                Value::from(NAME_HASH_KEY),
                Value::Binary(self.origin.0.to_vec()),
            ),
            (Value::from(BODY_KEY), self.body),
        ])
    }

    /// Keys this version does not know are ignored. A missing `v` is refused, not read as
    /// version 1: this is the version-1 rule, and pre-release nothing older exists to be
    /// lenient toward.
    pub(crate) fn from_value(value: Value) -> Result<Self, EnvelopeError> {
        let Value::Map(mut entries) = value else {
            return Err(EnvelopeError::Malformed);
        };
        let (version, origin, body_at) = {
            let reader = MapReader::new(&entries, ENVELOPE_DUPES);
            let version = reader
                .u64(VERSION_KEY)
                .and_then(Result::ok)
                .and_then(|v| u16::try_from(v).ok());
            let version = match version {
                Some(version) if protocol_supported(version) => version,
                found => return Err(EnvelopeError::UnsupportedVersion { found }),
            };
            let origin = match reader.bin_exact::<NAME_HASH_LEN>(NAME_HASH_KEY) {
                Some(Ok(bytes)) => OriginName(bytes),
                _ => return Err(EnvelopeError::Malformed),
            };
            let body_at = reader.position(BODY_KEY).ok_or(EnvelopeError::Malformed)?;
            (version, origin, body_at)
        };
        Ok(Self {
            version,
            origin,
            body: entries.swap_remove(body_at).1,
        })
    }

    /// `from_value` over a request as received, with the bytes its `body` arrived as,
    /// picked as `from_value` picks the body.
    pub(crate) fn from_received(
        value: Value,
        bytes: &[u8],
    ) -> Result<(Self, Vec<u8>), EnvelopeError> {
        let envelope = Self::from_value(value)?;
        let body = map_get(bytes, BODY_KEY, ENVELOPE_DUPES).ok_or(EnvelopeError::Malformed)?;
        Ok((envelope, body.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(value: Value) -> (Value, Value) {
        (Value::from(VERSION_KEY), value)
    }

    fn current() -> (Value, Value) {
        version(Value::from(MESH_PROTOCOL_VERSION))
    }

    fn name_hash(value: Value) -> (Value, Value) {
        (Value::from(NAME_HASH_KEY), value)
    }

    fn origin(byte: u8, len: usize) -> (Value, Value) {
        name_hash(Value::Binary(vec![byte; len]))
    }

    fn body(value: Value) -> (Value, Value) {
        (Value::from(BODY_KEY), value)
    }

    fn decode(entries: Vec<(Value, Value)>) -> Result<Envelope, EnvelopeError> {
        Envelope::from_value(Value::Map(entries))
    }

    fn decoded(entries: Vec<(Value, Value)>) -> Envelope {
        match decode(entries.clone()) {
            Ok(envelope) => envelope,
            Err(err) => panic!("{entries:?} must read as an envelope: {err:?}"),
        }
    }

    #[test]
    fn a_later_unreadable_version_replaces_an_earlier_supported_one() {
        for unreadable in [Value::from("1"), Value::from(70_000u32), Value::Nil] {
            let entries = vec![
                current(),
                version(unreadable),
                origin(7, NAME_HASH_LEN),
                body(Value::Nil),
            ];
            assert_eq!(
                decode(entries.clone()).err(),
                Some(EnvelopeError::UnsupportedVersion { found: None }),
                "{entries:?}"
            );
        }
    }

    #[test]
    fn a_later_supported_version_replaces_an_earlier_unreadable_or_unsupported_one() {
        for earlier in [
            Value::from("1"),
            Value::from(70_000u32),
            Value::Nil,
            Value::from(MESH_PROTOCOL_VERSION + 1),
        ] {
            let entries = vec![
                version(earlier),
                current(),
                origin(7, NAME_HASH_LEN),
                body(Value::Nil),
            ];
            assert_eq!(decoded(entries).version, MESH_PROTOCOL_VERSION);
        }
    }

    #[test]
    fn the_last_name_hash_is_the_one_judged() {
        let malformed = [
            vec![origin(7, NAME_HASH_LEN), name_hash(Value::Nil)],
            vec![origin(7, NAME_HASH_LEN), origin(8, NAME_HASH_LEN - 1)],
        ];
        for hashes in malformed {
            let mut entries = vec![current(), body(Value::Nil)];
            entries.extend(hashes);
            assert_eq!(
                decode(entries.clone()).err(),
                Some(EnvelopeError::Malformed),
                "{entries:?}"
            );
        }

        for hashes in [
            vec![origin(7, NAME_HASH_LEN - 1), origin(8, NAME_HASH_LEN)],
            vec![origin(7, NAME_HASH_LEN), origin(8, NAME_HASH_LEN)],
        ] {
            let mut entries = vec![current(), body(Value::Nil)];
            entries.extend(hashes);
            assert_eq!(decoded(entries).origin, OriginName([8; NAME_HASH_LEN]));
        }
    }

    #[test]
    fn the_last_body_is_the_one_kept_even_when_it_is_nil() {
        let head = || vec![current(), origin(7, NAME_HASH_LEN)];
        let mut two_bodies = head();
        two_bodies.extend([body(Value::from("first")), body(Value::from("second"))]);
        assert_eq!(decoded(two_bodies).body, Value::from("second"));

        let mut then_nil = head();
        then_nil.extend([body(Value::from("first")), body(Value::Nil)]);
        assert_eq!(decoded(then_nil).body, Value::Nil);
    }

    #[test]
    fn a_bad_name_hash_or_a_missing_body_is_malformed() {
        assert_eq!(
            decode(vec![current(), origin(7, NAME_HASH_LEN - 1)]).err(),
            Some(EnvelopeError::Malformed)
        );
        assert_eq!(
            decode(vec![current(), origin(7, NAME_HASH_LEN)]).err(),
            Some(EnvelopeError::Malformed)
        );
    }

    #[test]
    fn a_version_under_a_non_str_key_is_ignored() {
        let rest = || [origin(7, NAME_HASH_LEN), body(Value::Nil)];
        let mut only_non_str = vec![
            (
                Value::Binary(b"v".to_vec()),
                Value::from(MESH_PROTOCOL_VERSION),
            ),
            (Value::from(0), Value::from(MESH_PROTOCOL_VERSION)),
        ];
        only_non_str.extend(rest());
        assert_eq!(
            decode(only_non_str).err(),
            Some(EnvelopeError::UnsupportedVersion { found: None })
        );

        let mut after_current = vec![
            current(),
            (Value::Binary(b"v".to_vec()), Value::Nil),
            (Value::from(0), Value::from("x")),
        ];
        after_current.extend([origin(7, NAME_HASH_LEN), body(Value::from("kept"))]);
        let envelope = decoded(after_current);
        assert_eq!(envelope.version, MESH_PROTOCOL_VERSION);
        assert_eq!(envelope.body, Value::from("kept"));
    }

    fn packed(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    #[test]
    fn from_received_returns_the_last_body_as_it_arrived() {
        let bin32_body = [0xc6, 0, 0, 0, 3, 1, 2, 3];
        let mut bytes = vec![0x84];
        for (key, value) in [
            current(),
            origin(7, NAME_HASH_LEN),
            body(Value::from("first")),
        ] {
            bytes.extend(packed(&key));
            bytes.extend(packed(&value));
        }
        bytes.extend(packed(&Value::from(BODY_KEY)));
        bytes.extend(bin32_body);
        let value = rmpv::decode::read_value(&mut &bytes[..]).unwrap();

        let (envelope, body_bytes) = Envelope::from_received(value, &bytes).unwrap();
        assert_eq!(body_bytes, bin32_body);
        assert_eq!(
            rmpv::decode::read_value(&mut &body_bytes[..]).unwrap(),
            envelope.body
        );
        assert_eq!(envelope.body, Value::Binary(vec![1, 2, 3]));
    }
}
