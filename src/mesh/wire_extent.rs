//! Where a msgpack value starts and ends inside bytes that have already been decoded, so a
//! cap is judged on the bytes a peer sent rather than on a re-encoding of what was read.
//!
//! Nothing here decodes a value: the walk reads headers only and trusts that the decoder
//! has read the same bytes. Malformed or truncated input reads as `None`.

use crate::mesh::wire::Dupes;

const NIL: u8 = 0xc0;

/// A value's layout as its first bytes give it: the header's length, the length of the
/// payload after it, and how many values follow as its children.
struct Header {
    len: usize,
    payload: usize,
    children: usize,
}

impl Header {
    fn scalar(len: usize) -> Self {
        Self {
            len,
            payload: 0,
            children: 0,
        }
    }

    fn sized(len: usize, payload: usize) -> Self {
        Self {
            len,
            payload,
            children: 0,
        }
    }

    fn nested(len: usize, children: usize) -> Self {
        Self {
            len,
            payload: 0,
            children,
        }
    }
}

/// The big-endian length of `width` bytes right after the marker at `at`.
fn length_at(buf: &[u8], at: usize, width: usize) -> Option<usize> {
    let bytes = buf.get(at.checked_add(1)?..at.checked_add(1 + width)?)?;
    Some(
        bytes
            .iter()
            .fold(0usize, |len, byte| (len << 8) | usize::from(*byte)),
    )
}

fn header_at(buf: &[u8], at: usize) -> Option<Header> {
    let marker = *buf.get(at)?;
    let len = |width| length_at(buf, at, width);
    Some(match marker {
        0x00..=0x7f | 0xe0..=0xff | NIL | 0xc2 | 0xc3 => Header::scalar(1),
        0x80..=0x8f => Header::nested(1, 2 * usize::from(marker & 0x0f)),
        0x90..=0x9f => Header::nested(1, usize::from(marker & 0x0f)),
        0xa0..=0xbf => Header::sized(1, usize::from(marker & 0x1f)),
        0xc4 | 0xd9 => Header::sized(2, len(1)?),
        0xc5 | 0xda => Header::sized(3, len(2)?),
        0xc6 | 0xdb => Header::sized(5, len(4)?),
        0xc7 => Header::sized(3, len(1)?),
        0xc8 => Header::sized(4, len(2)?),
        0xc9 => Header::sized(6, len(4)?),
        0xcc | 0xd0 => Header::scalar(2),
        0xcd | 0xd1 => Header::scalar(3),
        0xca | 0xce | 0xd2 => Header::scalar(5),
        0xcb | 0xcf | 0xd3 => Header::scalar(9),
        0xd4 => Header::scalar(3),
        0xd5 => Header::scalar(4),
        0xd6 => Header::scalar(6),
        0xd7 => Header::scalar(10),
        0xd8 => Header::scalar(18),
        0xdc => Header::nested(3, len(2)?),
        0xdd => Header::nested(5, len(4)?),
        0xde => Header::nested(3, len(2)?.checked_mul(2)?),
        0xdf => Header::nested(5, len(4)?.checked_mul(2)?),
        // `rmpv` reads the reserved marker as a one-byte nil.
        0xc1 => Header::scalar(1),
    })
}

/// The offset just past the value that starts at `at`. Iterative, so nesting depth costs
/// no stack; every pending value takes at least one byte, so a header claiming more
/// children than bytes remain is refused before it is walked.
pub(crate) fn value_end(buf: &[u8], at: usize) -> Option<usize> {
    let mut pos = at;
    let mut pending = 1usize;
    while pending > 0 {
        pending -= 1;
        let header = header_at(buf, pos)?;
        pos = pos.checked_add(header.len)?.checked_add(header.payload)?;
        let remaining = buf.len().checked_sub(pos)?;
        pending = pending.checked_add(header.children)?;
        if pending > remaining {
            return None;
        }
    }
    Some(pos)
}

/// The length of the header of the value `raw` starts with: the marker and any length
/// bytes, never the payload or the children.
pub(crate) fn header_len(raw: &[u8]) -> Option<usize> {
    header_at(raw, 0).map(|header| header.len)
}

/// The values right after the header of the container `raw` starts with, at most `max`.
fn children(raw: &[u8], max: usize) -> Option<Vec<&[u8]>> {
    let header = header_at(raw, 0)?;
    let mut at = header.len;
    let mut values = Vec::new();
    for _ in 0..header.children.min(max) {
        let end = value_end(raw, at)?;
        values.push(&raw[at..end]);
        at = end;
    }
    Some(values)
}

fn is_map(raw: &[u8]) -> bool {
    matches!(raw.first(), Some(0x80..=0x8f | 0xde | 0xdf))
}

fn is_array(raw: &[u8]) -> bool {
    matches!(raw.first(), Some(0x90..=0x9f | 0xdc | 0xdd))
}

fn map_pairs(raw: &[u8]) -> Option<impl DoubleEndedIterator<Item = (&[u8], &[u8])>> {
    if !is_map(raw) {
        return None;
    }
    let values = children(raw, usize::MAX)?;
    let (pairs, _) = values.as_chunks::<2>();
    let pairs: Vec<_> = pairs.iter().map(|[key, value]| (*key, *value)).collect();
    Some(pairs.into_iter())
}

/// The bytes of a `str` key, `None` for a key of any other type.
fn str_bytes(raw: &[u8]) -> Option<&[u8]> {
    if !matches!(raw.first(), Some(0xa0..=0xbf | 0xd9 | 0xda | 0xdb)) {
        return None;
    }
    raw.get(header_len(raw)?..)
}

/// A non-negative integer of any msgpack int format, as `rmpv`'s `as_u64` reads it.
fn uint_of(raw: &[u8]) -> Option<u64> {
    let (&marker, rest) = raw.split_first()?;
    let unsigned = |width: usize| {
        rest.get(..width).map(|bytes| {
            bytes
                .iter()
                .fold(0u64, |n, byte| (n << 8) | u64::from(*byte))
        })
    };
    let signed = |width: usize| {
        let bytes = rest.get(..width)?;
        let fill = if bytes[0] & 0x80 != 0 { -1i64 } else { 0 };
        let value = bytes
            .iter()
            .fold(fill, |n, byte| (n << 8) | i64::from(*byte));
        u64::try_from(value).ok()
    };
    match marker {
        0x00..=0x7f => Some(u64::from(marker)),
        0xcc => unsigned(1),
        0xcd => unsigned(2),
        0xce => unsigned(4),
        0xcf => unsigned(8),
        0xd0 => signed(1),
        0xd1 => signed(2),
        0xd2 => signed(4),
        0xd3 => signed(8),
        _ => None,
    }
}

/// The value of `key` in the map `raw` starts with, picked as `MapReader::position`
/// picks it: only UTF-8 `str` keys name anything, the occurrence `dupes` picks is the
/// value, and a nil there is still that occurrence.
pub(crate) fn map_get<'a>(raw: &'a [u8], key: &str, dupes: Dupes) -> Option<&'a [u8]> {
    let mut pairs = map_pairs(raw)?;
    let named = |(name, _): &(&[u8], &[u8])| str_bytes(name) == Some(key.as_bytes());
    let pair = match dupes {
        Dupes::FirstWins => pairs.find(named),
        Dupes::LastWins => pairs.rfind(named),
    };
    pair.map(|(_, value)| value)
}

/// The value of the first integer key equal to `key` in the map `raw` starts with,
/// whatever int format carried the key, as `decode_typed` finds an LXMF field.
pub(crate) fn map_get_uint(raw: &[u8], key: u64) -> Option<&[u8]> {
    map_pairs(raw)?
        .find(|(name, _)| uint_of(name) == Some(key))
        .map(|(_, value)| value)
}

/// The first `max` elements of the array `raw` starts with.
pub(crate) fn array_items(raw: &[u8], max: usize) -> Option<Vec<&[u8]>> {
    if !is_array(raw) {
        return None;
    }
    children(raw, max)
}

/// Whether `raw` is exactly a msgpack nil.
pub(crate) fn is_nil(raw: &[u8]) -> bool {
    raw == [NIL]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::wire::MapReader;
    use rmpv::Value;

    fn packed(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    fn joined(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn every_value_rmpv_writes_ends_where_rmpv_says_it_does() {
        let values = vec![
            Value::Nil,
            Value::Boolean(true),
            Value::from(0u64),
            Value::from(127u64),
            Value::from(128u64),
            Value::from(70_000u64),
            Value::from(u64::MAX),
            Value::from(-1i64),
            Value::from(-33i64),
            Value::from(-40_000i64),
            Value::from(i64::MIN),
            Value::F32(1.5),
            Value::F64(2.5),
            Value::from(""),
            Value::from("a".repeat(31)),
            Value::from("a".repeat(32)),
            Value::from("a".repeat(256)),
            Value::from("a".repeat(70_000)),
            Value::Binary(vec![]),
            Value::Binary(vec![1; 256]),
            Value::Binary(vec![1; 70_000]),
            Value::Ext(1, vec![1]),
            Value::Ext(1, vec![1; 2]),
            Value::Ext(1, vec![1; 4]),
            Value::Ext(1, vec![1; 8]),
            Value::Ext(1, vec![1; 16]),
            Value::Ext(1, vec![1; 3]),
            Value::Ext(1, vec![1; 300]),
            Value::Ext(1, vec![1; 70_000]),
            Value::Array(vec![Value::from(1u64); 15]),
            Value::Array(vec![Value::from(1u64); 16]),
            Value::Array(vec![Value::Nil; 70_000]),
            Value::Map(vec![(Value::from("k"), Value::from(1u64)); 15]),
            Value::Map(vec![(Value::from("k"), Value::from(1u64)); 16]),
            Value::Map(vec![(Value::Nil, Value::Nil); 70_000]),
            Value::Array(vec![Value::Map(vec![(
                Value::from("deep"),
                Value::Array(vec![Value::from("x"), Value::Binary(vec![9; 3])]),
            )])]),
        ];
        for value in values {
            let bytes = packed(&value);
            let mut trailing = bytes.clone();
            trailing.extend_from_slice(&[0xc3, 0xc3]);
            assert_eq!(value_end(&bytes, 0), Some(bytes.len()), "{value:?}");
            assert_eq!(value_end(&trailing, 0), Some(bytes.len()), "{value:?}");
        }
    }

    #[test]
    fn a_non_minimal_encoding_ends_at_the_size_the_sender_spent() {
        for bytes in [
            vec![0xcf, 0, 0, 0, 0, 0, 0, 0, 5],
            vec![0xce, 0, 0, 0, 5],
            vec![0xd3, 0, 0, 0, 0, 0, 0, 0, 5],
            vec![0xd9, 2, b'h', b'i'],
            vec![0xdb, 0, 0, 0, 2, b'h', b'i'],
            vec![0xc6, 0, 0, 0, 1, 7],
            vec![0xdc, 0, 1, 0xce, 0, 0, 0, 5],
            vec![0xdf, 0, 0, 0, 1, 0xd9, 1, b'k', 0xc0],
        ] {
            assert_eq!(value_end(&bytes, 0), Some(bytes.len()), "{bytes:02x?}");
        }
    }

    #[test]
    fn truncated_reserved_and_oversized_headers_read_as_none() {
        for bytes in [
            vec![],
            vec![0xcd, 1],
            vec![0xd9],
            vec![0xa3, b'a', b'b'],
            vec![0xc6, 0, 0, 0, 9, 1],
            vec![0x92, 0x01],
            vec![0x81, 0x01],
            vec![0xdd, 0xff, 0xff, 0xff, 0xff],
            vec![0xdf, 0xff, 0xff, 0xff, 0xff, 0x01],
        ] {
            assert_eq!(value_end(&bytes, 0), None, "{bytes:02x?}");
        }
    }

    #[test]
    fn deep_nesting_is_walked_without_recursion() {
        let depth = 200_000;
        let mut bytes = vec![0x91; depth];
        bytes.push(0xc0);
        assert_eq!(value_end(&bytes, 0), Some(depth + 1));
    }

    #[test]
    fn header_len_counts_the_marker_and_length_bytes_only() {
        assert_eq!(header_len(&[0x93, 1, 2, 3]), Some(1));
        assert_eq!(header_len(&[0xdc, 0, 3, 1, 2, 3]), Some(3));
        assert_eq!(header_len(&[0xdd, 0, 0, 0, 3, 1, 2, 3]), Some(5));
        assert_eq!(header_len(&[0xc4, 2, 1, 2]), Some(2));
        assert_eq!(header_len(&[0xc6, 0, 0, 0, 2, 1, 2]), Some(5));
        assert_eq!(header_len(&[0xcf, 0, 0, 0, 0, 0, 0, 0, 1]), Some(9));
        assert_eq!(header_len(&[]), None);
    }

    #[test]
    fn map_get_picks_the_occurrence_map_reader_picks_and_keeps_a_nil() {
        let map = packed(&Value::Map(vec![
            (Value::from(0u64), Value::from("int key")),
            (Value::from("k"), Value::Nil),
            (Value::Binary(b"k".to_vec()), Value::from("bin key")),
            (Value::from("k"), Value::from(2u64)),
            (Value::from("other"), Value::from(9u64)),
            (Value::from("k"), Value::from(3u64)),
        ]));
        assert_eq!(map_get(&map, "k", Dupes::FirstWins), Some(&[0xc0][..]));
        assert_eq!(map_get(&map, "k", Dupes::LastWins), Some(&[0x03][..]));
        assert_eq!(map_get(&map, "other", Dupes::FirstWins), Some(&[0x09][..]));
        assert_eq!(map_get(&map, "0", Dupes::FirstWins), None);
        assert_eq!(map_get(&map, "missing", Dupes::LastWins), None);
        assert_eq!(
            map_get(&packed(&Value::from(1u64)), "k", Dupes::FirstWins),
            None
        );
    }

    #[test]
    fn map_get_matches_a_key_whatever_str_header_carried_it() {
        let map = joined(&[
            &[0x82],
            &[0xdb, 0, 0, 0, 1, b'a'],
            &[0xce, 0, 0, 0, 1],
            &[0xd9, 1, b'b'],
            &[0xd9, 2, b'h', b'i'],
        ]);
        assert_eq!(
            map_get(&map, "a", Dupes::FirstWins),
            Some(&[0xce, 0, 0, 0, 1][..])
        );
        assert_eq!(
            map_get(&map, "b", Dupes::FirstWins),
            Some(&[0xd9, 2, b'h', b'i'][..])
        );
    }

    #[test]
    fn map_get_uint_takes_the_first_key_of_that_value_in_any_int_format() {
        let map = joined(&[
            &[0x85],
            &[0xa1, b'x', 0x01],
            &[0xd0, 0xfc, 0x02],
            &[0xd1, 0x00, 0xfc, 0x03],
            &[0xcc, 0xfc, 0x04],
            &[0xfc, 0x05],
        ]);
        assert_eq!(map_get_uint(&map, 0xfc), Some(&[0x03][..]));
        assert_eq!(map_get_uint(&map, 0xfb), None);
        let minimal = packed(&Value::Map(vec![
            (Value::from(0xfbu64), Value::from("t")),
            (Value::from(0xfcu64), Value::from(1u64)),
            (Value::from(0xfcu64), Value::from(2u64)),
        ]));
        assert_eq!(map_get_uint(&minimal, 0xfc), Some(&[0x01][..]));
        assert_eq!(uint_of(&[0xcf, 0, 0, 0, 0, 0, 0, 0, 0xfc]), Some(0xfc));
        assert_eq!(uint_of(&[0xd3, 0, 0, 0, 0, 0, 0, 0, 0xfc]), Some(0xfc));
        assert_eq!(uint_of(&[0xe0]), None);
        assert_eq!(uint_of(&[0xd0, 0xff]), None);
        assert_eq!(uint_of(&[0xcb, 0, 0, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn array_items_returns_each_element_as_sent_up_to_max() {
        let array = joined(&[&[0xdc, 0, 3], &[0xce, 0, 0, 0, 1], &[0xc0], &[0xa1, b'z']]);
        let items = array_items(&array, usize::MAX).unwrap();
        assert_eq!(
            items,
            vec![&[0xce, 0, 0, 0, 1][..], &[0xc0][..], &[0xa1, b'z'][..]]
        );
        assert_eq!(array_items(&array, 2).unwrap().len(), 2);
        assert!(is_nil(items[1]));
        assert!(!is_nil(items[2]));
        assert_eq!(array_items(&packed(&Value::Map(vec![])), 8), None);
        assert_eq!(array_items(&[0x92, 0xc0], 8), None);
    }

    #[test]
    fn every_marker_has_the_layout_rmpv_reads() {
        for marker in 0u8..=0xff {
            let mut bytes = vec![marker];
            bytes.extend([0; 40]);
            let mut rest = &bytes[..];
            rmpv::decode::read_value(&mut rest).unwrap();
            let consumed = bytes.len() - rest.len();
            assert_eq!(value_end(&bytes, 0), Some(consumed), "{marker:#04x}");
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
        }
    }

    const STR_KEYS: [&str; 4] = ["a", "b", "fields", "parts"];
    const UINT_KEYS: [u64; 2] = [0xfb, 0xfc];

    fn random_key(rng: &mut Rng) -> Value {
        match rng.below(4) {
            0 => Value::from(UINT_KEYS[rng.below(2)]),
            1 => Value::Binary(b"a".to_vec()),
            _ => Value::from(STR_KEYS[rng.below(4)]),
        }
    }

    fn random_value(rng: &mut Rng, depth: usize) -> Value {
        let pick = if depth == 0 {
            rng.below(6)
        } else {
            rng.below(8)
        };
        match pick {
            0 => Value::Nil,
            1 => Value::from(rng.next() >> rng.below(64)),
            2 => Value::from(-i64::try_from(rng.next() >> (1 + rng.below(63))).unwrap() - 1),
            3 => Value::from("s".repeat([0, 5, 31, 32, 300][rng.below(5)])),
            4 => Value::Binary(vec![7; [0, 3, 300][rng.below(3)]]),
            5 => Value::F64(1.5),
            6 => Value::Array(
                (0..rng.below(12))
                    .map(|_| random_value(rng, depth - 1))
                    .collect(),
            ),
            _ => Value::Map(
                (0..rng.below(8))
                    .map(|_| (random_key(rng), random_value(rng, depth - 1)))
                    .collect(),
            ),
        }
    }

    /// Writes the low `width` bytes of `n` after `marker`, the header form the rng picked
    /// from `forms`: every `(marker, width)` able to hold `n`, width 0 for a fix form whose
    /// marker already carries it.
    fn any_form(out: &mut Vec<u8>, rng: &mut Rng, n: u64, forms: &[(u8, usize)]) {
        let (marker, width) = forms[rng.below(forms.len())];
        out.push(marker);
        out.extend(&n.to_be_bytes()[8 - width..]);
    }

    fn length_forms(n: usize, fix: Option<u8>, wide: &[(u8, usize)]) -> Vec<(u8, usize)> {
        let fits = |&&(_, width): &&(u8, usize)| width >= 4 || n < 1 << (8 * width);
        fix.map(|marker| (marker, 0))
            .into_iter()
            .chain(wide.iter().filter(fits).copied())
            .collect()
    }

    fn int_forms(value: i128) -> Vec<(u8, usize)> {
        let unsigned = [(0xcc, 1), (0xcd, 2), (0xce, 4), (0xcf, 8)];
        let signed = [(0xd0, 1), (0xd1, 2), (0xd2, 4), (0xd3, 8)];
        let mut forms = Vec::new();
        if (-32..=127).contains(&value) {
            forms.push((value as u8, 0));
        }
        for (marker, width) in unsigned {
            if (0..1i128 << (8 * width)).contains(&value) {
                forms.push((marker, width));
            }
        }
        for (marker, width) in signed {
            let half = 1i128 << (8 * width - 1);
            if (-half..half).contains(&value) {
                forms.push((marker, width));
            }
        }
        forms
    }

    /// `value` with every int, length and count header in a form the rng picks among those
    /// able to hold it, so most values come out non-minimal.
    fn write_any_width(out: &mut Vec<u8>, rng: &mut Rng, value: &Value) {
        let fix = |base: u8, n: usize, below: usize| (n < below).then_some(base | n as u8);
        match value {
            Value::Integer(int) => {
                let n = int
                    .as_u64()
                    .map(i128::from)
                    .or(int.as_i64().map(i128::from))
                    .unwrap();
                any_form(out, rng, n as u64, &int_forms(n));
            }
            Value::String(text) => {
                let bytes = text.as_bytes();
                let wide = [(0xd9, 1), (0xda, 2), (0xdb, 4)];
                let forms = length_forms(bytes.len(), fix(0xa0, bytes.len(), 32), &wide);
                any_form(out, rng, bytes.len() as u64, &forms);
                out.extend(bytes);
            }
            Value::Binary(bytes) => {
                let forms = length_forms(bytes.len(), None, &[(0xc4, 1), (0xc5, 2), (0xc6, 4)]);
                any_form(out, rng, bytes.len() as u64, &forms);
                out.extend(bytes);
            }
            Value::Array(items) => {
                let forms = length_forms(
                    items.len(),
                    fix(0x90, items.len(), 16),
                    &[(0xdc, 2), (0xdd, 4)],
                );
                any_form(out, rng, items.len() as u64, &forms);
                for item in items {
                    write_any_width(out, rng, item);
                }
            }
            Value::Map(entries) => {
                let forms = length_forms(
                    entries.len(),
                    fix(0x80, entries.len(), 16),
                    &[(0xde, 2), (0xdf, 4)],
                );
                any_form(out, rng, entries.len() as u64, &forms);
                for (key, value) in entries {
                    write_any_width(out, rng, key);
                    write_any_width(out, rng, value);
                }
            }
            _ => rmpv::encode::write_value(out, value).unwrap(),
        }
    }

    fn decoded(raw: &[u8]) -> Value {
        rmpv::decode::read_value(&mut &raw[..]).unwrap()
    }

    /// The walk over `raw` finds every extent where the decoder put the value: a map's
    /// keys as `MapReader` and `decode_typed` pick them, an array's elements in order.
    fn assert_walk_lines_up(raw: &[u8], value: &Value) {
        assert_eq!(value_end(raw, 0), Some(raw.len()), "{raw:02x?}");
        match value {
            Value::Map(entries) => {
                let pairs: Vec<_> = map_pairs(raw).unwrap().collect();
                assert_eq!(pairs.len(), entries.len());
                for dupes in [Dupes::FirstWins, Dupes::LastWins] {
                    let reader = MapReader::new(entries, dupes);
                    for key in STR_KEYS {
                        assert_eq!(
                            map_get(raw, key, dupes).map(decoded).as_ref(),
                            reader.raw_or_nil(key),
                            "{key} in {raw:02x?}"
                        );
                    }
                }
                for key in UINT_KEYS {
                    let first = entries.iter().find(|(name, _)| name.as_u64() == Some(key));
                    assert_eq!(
                        map_get_uint(raw, key).map(decoded).as_ref(),
                        first.map(|(_, value)| value),
                        "{key} in {raw:02x?}"
                    );
                }
                for ((raw_key, raw_value), (key, value)) in pairs.into_iter().zip(entries) {
                    assert_walk_lines_up(raw_key, key);
                    assert_walk_lines_up(raw_value, value);
                }
            }
            Value::Array(items) => {
                let raw_items = array_items(raw, usize::MAX).unwrap();
                assert_eq!(raw_items.len(), items.len());
                assert_eq!(
                    array_items(raw, 3).unwrap(),
                    raw_items[..items.len().min(3)]
                );
                for (raw_item, item) in raw_items.into_iter().zip(items) {
                    assert_walk_lines_up(raw_item, item);
                }
            }
            _ => {}
        }
    }

    /// Whatever widths the sender chose, bytes `rmpv` decoded line up with the walk, so the
    /// caps never need a re-encoding of a value that was received.
    #[test]
    fn the_walk_lines_up_with_whatever_rmpv_decoded_from_any_encoding() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3_000 {
            let value = random_value(&mut rng, 4);
            let mut raw = Vec::new();
            write_any_width(&mut raw, &mut rng, &value);
            let read = decoded(&raw);
            assert_eq!(read, value);
            assert_walk_lines_up(&raw, &read);
        }
    }
}
