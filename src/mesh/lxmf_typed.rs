//! The typed envelope a knock, an access request and a peer message share on the
//! store-and-forward route: a custom type string and a custom data map naming the
//! sender's origin.

use crate::mesh::propagation::OutboundMessage;
use crate::mesh::propagation_fetch::InboundMessage;
use crate::mesh::request::NAME_HASH_LEN;

use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
use rmpv::Value;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Typed<'a> {
    NotThisType,
    /// Typed as `ty` but not laid out as a typed payload.
    Malformed(&'static str),
    Payload {
        name_hash: [u8; NAME_HASH_LEN],
        data: &'a [(Value, Value)],
    },
}

/// Reads a fetched message as a payload of custom type `ty`. The custom type is accepted
/// as a string or as its UTF-8 bytes, since msgpack encoders differ on which they emit.
pub(crate) fn decode_typed<'a>(message: &'a InboundMessage, ty: &str) -> Typed<'a> {
    let Some(Value::Map(fields)) = &message.fields else {
        return Typed::NotThisType;
    };
    let field = |key: u8| {
        fields
            .iter()
            .find(|(field, _)| field.as_u64() == Some(u64::from(key)))
            .map(|(_, value)| value)
    };
    let Some(kind) = field(FIELD_CUSTOM_TYPE) else {
        return Typed::NotThisType;
    };
    let is_type = match kind {
        Value::String(text) => text.as_str() == Some(ty),
        Value::Binary(bytes) => bytes == ty.as_bytes(),
        _ => false,
    };
    if !is_type {
        return Typed::NotThisType;
    }
    let Some(Value::Map(data)) = field(FIELD_CUSTOM_DATA) else {
        return Typed::Malformed("custom data is missing or not a map");
    };
    let name_hash = data
        .iter()
        .find(|(key, _)| key.as_str() == Some("name_hash"))
        .map(|(_, value)| value);
    let Some(Value::Binary(bytes)) = name_hash else {
        return Typed::Malformed("name_hash is missing or not binary");
    };
    let Ok(name_hash) = <[u8; NAME_HASH_LEN]>::try_from(bytes.as_slice()) else {
        return Typed::Malformed("name_hash is not 10 bytes");
    };
    Typed::Payload {
        name_hash,
        data: data.as_slice(),
    }
}

/// An outbound message carrying `ty` and `data` in the custom fields, `data` as given.
pub(crate) fn typed_message(
    title: Option<Vec<u8>>,
    content: Vec<u8>,
    ty: &str,
    data: Vec<(Value, Value)>,
) -> OutboundMessage {
    OutboundMessage {
        title,
        content,
        fields: Some(Value::Map(vec![
            (Value::from(FIELD_CUSTOM_TYPE), Value::from(ty)),
            (Value::from(FIELD_CUSTOM_DATA), Value::Map(data)),
        ])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TY: &str = "test.typed/1";

    fn inbound(fields: Option<Value>) -> InboundMessage {
        InboundMessage {
            transient_id: [1u8; 32],
            message_id: [2u8; 32],
            source_identity_hash: "a".repeat(32),
            source_delivery_hash: "b".repeat(32),
            timestamp: 1_700_000_000.0,
            title: None,
            content: None,
            fields,
            raw_fields: None,
            stamp_value: None,
        }
    }

    fn typed(kind: Value, data: Option<Value>) -> Value {
        let mut fields = vec![(Value::from(FIELD_CUSTOM_TYPE), kind)];
        if let Some(data) = data {
            fields.push((Value::from(FIELD_CUSTOM_DATA), data));
        }
        Value::Map(fields)
    }

    fn with_name_hash(name_hash: Value) -> Value {
        Value::Map(vec![(Value::from("name_hash"), name_hash)])
    }

    #[test]
    fn the_gates_run_in_order_and_name_what_failed() {
        let valid = || Some(with_name_hash(Value::Binary(vec![7; NAME_HASH_LEN])));
        let non_utf8 = rmpv::decode::read_value(&mut &[0xa2, 0xff, 0xfe][..]).unwrap();
        for (fields, expected) in [
            (None, Typed::NotThisType),
            (Some(Value::from(1)), Typed::NotThisType),
            (Some(Value::Map(vec![])), Typed::NotThisType),
            (
                Some(typed(Value::from("test.other/1"), valid())),
                Typed::NotThisType,
            ),
            (Some(typed(Value::from(7), valid())), Typed::NotThisType),
            (Some(typed(Value::Nil, valid())), Typed::NotThisType),
            (Some(typed(non_utf8, valid())), Typed::NotThisType),
            (
                Some(typed(Value::from("test.other/1"), None)),
                Typed::NotThisType,
            ),
            (
                Some(typed(Value::from(TY), None)),
                Typed::Malformed("custom data is missing or not a map"),
            ),
            (
                Some(typed(Value::from(TY), Some(Value::Nil))),
                Typed::Malformed("custom data is missing or not a map"),
            ),
            (
                Some(typed(Value::from(TY), Some(Value::Map(vec![])))),
                Typed::Malformed("name_hash is missing or not binary"),
            ),
            (
                Some(typed(Value::from(TY), Some(with_name_hash(Value::Nil)))),
                Typed::Malformed("name_hash is missing or not binary"),
            ),
            (
                Some(typed(
                    Value::from(TY),
                    Some(with_name_hash(Value::from("hash"))),
                )),
                Typed::Malformed("name_hash is missing or not binary"),
            ),
            (
                Some(typed(
                    Value::from(TY),
                    Some(with_name_hash(Value::Binary(vec![7; 9]))),
                )),
                Typed::Malformed("name_hash is not 10 bytes"),
            ),
            (
                Some(typed(
                    Value::from(TY),
                    Some(with_name_hash(Value::Binary(vec![7; 11]))),
                )),
                Typed::Malformed("name_hash is not 10 bytes"),
            ),
        ] {
            assert_eq!(
                decode_typed(&inbound(fields.clone()), TY),
                expected,
                "{fields:?}"
            );
        }
    }

    #[test]
    fn a_payload_typed_as_str_or_bin_lends_its_data() {
        let data = vec![
            (Value::from("extra"), Value::from(1)),
            (
                Value::from("name_hash"),
                Value::Binary(vec![7; NAME_HASH_LEN]),
            ),
        ];
        for kind in [Value::from(TY), Value::Binary(TY.as_bytes().to_vec())] {
            let message = inbound(Some(typed(kind, Some(Value::Map(data.clone())))));
            assert_eq!(
                decode_typed(&message, TY),
                Typed::Payload {
                    name_hash: [7; NAME_HASH_LEN],
                    data: data.as_slice(),
                }
            );
        }
    }

    #[test]
    fn the_envelope_puts_a_str_type_before_the_data_as_given() {
        let data = vec![
            (Value::from("z"), Value::from(1)),
            (Value::from("a"), Value::from(2)),
            (Value::from("z"), Value::from(3)),
        ];
        let message = typed_message(
            Some(b"title".to_vec()),
            b"content".to_vec(),
            TY,
            data.clone(),
        );
        assert_eq!(message.title, Some(b"title".to_vec()));
        assert_eq!(message.content, b"content".to_vec());
        assert_eq!(
            message.fields,
            Some(Value::Map(vec![
                (Value::from(FIELD_CUSTOM_TYPE), Value::String(TY.into())),
                (Value::from(FIELD_CUSTOM_DATA), Value::Map(data)),
            ]))
        );
    }
}
