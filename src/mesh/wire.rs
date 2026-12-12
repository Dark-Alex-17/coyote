//! Reading and building the msgpack maps the mesh puts on the wire.
//!
//! The reader only finds and types values. What a missing or mistyped value means, an
//! error, an absent field or a skipped entry, and any clamping of what was read, stay
//! with each caller.

use rmpv::Value;

/// Which occurrence of a key sent more than once a reader takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dupes {
    FirstWins,
    /// The last occurrence of a repeated key is the value.
    LastWins,
}

/// Why a value that is present could not be read as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mismatch {
    WrongType,
    /// A `bin` of the wrong length for `MapReader::bin_exact`.
    WrongLength,
}

/// A msgpack map read by string key. Only keys that are UTF-8 `str`s name anything; a
/// key of any other type is skipped. Of a repeated key, the one occurrence `Dupes`
/// picks is the value, and a nil there reads as absent without looking at the others.
///
/// Each typed getter is `None` when the key is absent or nil and `Some(Err(_))` when the
/// value is there but not of the type asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MapReader<'a> {
    entries: &'a [(Value, Value)],
    dupes: Dupes,
}

impl<'a> MapReader<'a> {
    pub(crate) fn new(entries: &'a [(Value, Value)], dupes: Dupes) -> Self {
        Self { entries, dupes }
    }

    /// `None` when `value` is not a map.
    pub(crate) fn of(value: &'a Value, dupes: Dupes) -> Option<Self> {
        value.as_map().map(|entries| Self::new(entries, dupes))
    }

    pub(crate) fn entries(&self) -> &'a [(Value, Value)] {
        self.entries
    }

    /// The index in this reader's own `entries` of the occurrence `Dupes` picks for `key`,
    /// a nil kept as present. It means nothing against any other map, a parent or a
    /// sub-map included.
    pub(crate) fn position(&self, key: &str) -> Option<usize> {
        let mut named = self.entries.iter();
        let is_key = |(name, _): &(Value, Value)| name.as_str() == Some(key);
        match self.dupes {
            Dupes::FirstWins => named.position(is_key),
            Dupes::LastWins => named.rposition(is_key),
        }
    }

    /// The value `Dupes` picks for `key`, a nil kept as present.
    pub(crate) fn raw_or_nil(&self, key: &str) -> Option<&'a Value> {
        self.position(key).map(|at| &self.entries[at].1)
    }

    /// `raw_or_nil` with a nil read as absent.
    pub(crate) fn get(&self, key: &str) -> Option<&'a Value> {
        self.raw_or_nil(key).filter(|value| !value.is_nil())
    }

    fn typed<T>(
        &self,
        key: &str,
        read: impl FnOnce(&'a Value) -> Option<T>,
    ) -> Option<Result<T, Mismatch>> {
        self.get(key)
            .map(|value| read(value).ok_or(Mismatch::WrongType))
    }

    /// A `str` holding UTF-8; a `bin`, or a `str` whose bytes are not UTF-8, is the
    /// wrong type.
    pub(crate) fn str(&self, key: &str) -> Option<Result<&'a str, Mismatch>> {
        self.typed(key, Value::as_str)
    }

    /// A `str` or a `bin`, since msgpack encoders differ on which they emit; bytes that
    /// are not UTF-8 are read lossily.
    pub(crate) fn text_lossy(&self, key: &str) -> Option<Result<String, Mismatch>> {
        self.typed(key, |value| match value {
            Value::String(text) => Some(String::from_utf8_lossy(text.as_bytes()).into_owned()),
            Value::Binary(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        })
    }

    /// A non-negative integer from any msgpack int format; a float is the wrong type.
    pub(crate) fn u64(&self, key: &str) -> Option<Result<u64, Mismatch>> {
        self.typed(key, Value::as_u64)
    }

    /// Any number, an integer included, NaN and the infinities included.
    pub(crate) fn f64(&self, key: &str) -> Option<Result<f64, Mismatch>> {
        self.typed(key, Value::as_f64)
    }

    pub(crate) fn bool(&self, key: &str) -> Option<Result<bool, Mismatch>> {
        self.typed(key, Value::as_bool)
    }

    pub(crate) fn array(&self, key: &str) -> Option<Result<&'a [Value], Mismatch>> {
        self.typed(key, |value| value.as_array().map(Vec::as_slice))
    }

    /// Only a msgpack `bin`; `Value::as_slice` would take a string as well.
    pub(crate) fn bin(&self, key: &str) -> Option<Result<&'a [u8], Mismatch>> {
        self.typed(key, |value| match value {
            Value::Binary(bytes) => Some(bytes.as_slice()),
            _ => None,
        })
    }

    /// A `bin` of exactly `N` bytes; one of another length is `WrongLength`.
    pub(crate) fn bin_exact<const N: usize>(&self, key: &str) -> Option<Result<[u8; N], Mismatch>> {
        self.bin(key).map(|bytes| {
            bytes.and_then(|bytes| <[u8; N]>::try_from(bytes).map_err(|_| Mismatch::WrongLength))
        })
    }

    /// The map at `key`, read with this reader's `Dupes`.
    pub(crate) fn map(&self, key: &str) -> Option<Result<MapReader<'a>, Mismatch>> {
        let dupes = self.dupes;
        self.typed(key, |value| Self::of(value, dupes))
    }
}

/// A msgpack map with string keys, written in the order the keys are pushed.
#[derive(Debug, Default)]
pub(crate) struct MapBuilder {
    entries: Vec<(Value, Value)>,
}

impl MapBuilder {
    /// Pushes `value` as given, so an explicit `Value::Nil` is written as a nil.
    pub(crate) fn push(&mut self, key: &str, value: impl Into<Value>) {
        self.entries.push((Value::from(key), value.into()));
    }

    /// Pushes nothing at all for `None`, not a nil.
    pub(crate) fn push_opt(&mut self, key: &str, value: Option<impl Into<Value>>) {
        if let Some(value) = value {
            self.push(key, value);
        }
    }

    pub(crate) fn finish(self) -> Value {
        Value::Map(self.entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::non_utf8_str;

    fn pairs(entries: Vec<(&str, Value)>) -> Vec<(Value, Value)> {
        entries
            .into_iter()
            .map(|(key, value)| (Value::from(key), value))
            .collect()
    }

    #[test]
    fn first_wins_takes_the_first_occurrence_and_last_wins_the_last() {
        let entries = pairs(vec![
            ("k", Value::from(1u64)),
            ("other", Value::from(9u64)),
            ("k", Value::from(2u64)),
            ("k", Value::from(3u64)),
        ]);
        let first = MapReader::new(&entries, Dupes::FirstWins);
        let last = MapReader::new(&entries, Dupes::LastWins);
        assert_eq!(first.u64("k"), Some(Ok(1)));
        assert_eq!(last.u64("k"), Some(Ok(3)));
        assert_eq!(first.u64("other"), Some(Ok(9)));
        assert_eq!(last.u64("other"), Some(Ok(9)));
        assert_eq!(first.get("missing"), None);
        assert_eq!(first.entries(), entries.as_slice());
    }

    #[test]
    fn position_is_the_index_of_the_picked_occurrence_among_all_entries() {
        let entries = vec![
            (Value::from(0u64), Value::from("int key")),
            (Value::from("k"), Value::Nil),
            (Value::Binary(b"k".to_vec()), Value::from("bin key")),
            (Value::from("k"), Value::from(2u64)),
            (Value::from("other"), Value::from(9u64)),
            (Value::from("k"), Value::Nil),
            (Value::Nil, Value::from("nil key")),
        ];
        let first = MapReader::new(&entries, Dupes::FirstWins);
        let last = MapReader::new(&entries, Dupes::LastWins);
        assert_eq!(first.position("k"), Some(1));
        assert_eq!(last.position("k"), Some(5));
        assert_eq!(first.position("other"), Some(4));
        assert_eq!(last.position("other"), Some(4));
        assert_eq!(first.position("0"), None);
        assert_eq!(last.position("missing"), None);
    }

    /// The nil filter runs after the occurrence is picked, so a nil there hides every
    /// other occurrence under either policy; `raw_or_nil` keeps it.
    #[test]
    fn a_nil_picked_occurrence_hides_the_others_and_raw_or_nil_keeps_it() {
        let nil_first = pairs(vec![("k", Value::Nil), ("k", Value::from("later"))]);
        let reader = MapReader::new(&nil_first, Dupes::FirstWins);
        assert_eq!(reader.get("k"), None);
        assert_eq!(reader.str("k"), None);
        assert_eq!(reader.raw_or_nil("k"), Some(&Value::Nil));
        assert_eq!(
            MapReader::new(&nil_first, Dupes::LastWins).str("k"),
            Some(Ok("later"))
        );

        let nil_last = pairs(vec![("k", Value::from("earlier")), ("k", Value::Nil)]);
        let reader = MapReader::new(&nil_last, Dupes::LastWins);
        assert_eq!(reader.get("k"), None);
        assert_eq!(reader.raw_or_nil("k"), Some(&Value::Nil));
        assert_eq!(
            MapReader::new(&nil_last, Dupes::FirstWins).str("k"),
            Some(Ok("earlier"))
        );
    }

    /// A map whose repeated key's last occurrence is the one meant reads as such under
    /// `LastWins`, sub-maps included.
    #[test]
    fn last_wins_takes_the_last_occurrence_in_sub_maps_too() {
        let frame = Value::Map(pairs(vec![
            ("op", Value::from("hello")),
            (
                "body",
                Value::Map(pairs(vec![
                    ("n", Value::from(1u64)),
                    ("n", Value::from(2u64)),
                ])),
            ),
            ("op", Value::from("bye")),
        ]));
        let reader = MapReader::of(&frame, Dupes::LastWins).unwrap();
        assert_eq!(reader.str("op"), Some(Ok("bye")));
        let body = reader.map("body").unwrap().unwrap();
        assert_eq!(body.u64("n"), Some(Ok(2)));
        let first = MapReader::of(&frame, Dupes::FirstWins).unwrap();
        assert_eq!(first.map("body").unwrap().unwrap().u64("n"), Some(Ok(1)));
        assert!(MapReader::of(&Value::from("not a map"), Dupes::FirstWins).is_none());
    }

    #[test]
    fn keys_that_are_not_utf8_strs_name_nothing() {
        let entries = vec![
            (Value::from(0u64), Value::from("zero")),
            (Value::Binary(b"k".to_vec()), Value::from("bin key")),
            (non_utf8_str(&[0xff, b'k']), Value::from("bad key")),
            (Value::Nil, Value::from("nil key")),
            (Value::from("k"), Value::from("str key")),
        ];
        let reader = MapReader::new(&entries, Dupes::FirstWins);
        assert_eq!(reader.str("k"), Some(Ok("str key")));
        assert_eq!(reader.str("0"), None);
        assert_eq!(reader.str(""), None);
    }

    #[test]
    fn str_is_strict_utf8_and_the_lossy_reader_takes_any_str_but_no_bin() {
        let entries = pairs(vec![
            ("str", Value::from("plain")),
            ("bin", Value::Binary(vec![b'b', 0xff])),
            ("bad", non_utf8_str(&[0xff, b'x'])),
            ("int", Value::from(7u64)),
        ]);
        let reader = MapReader::new(&entries, Dupes::FirstWins);
        assert_eq!(reader.str("str"), Some(Ok("plain")));
        assert_eq!(reader.str("bin"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.str("bad"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.str("int"), Some(Err(Mismatch::WrongType)));

        assert_eq!(reader.text_lossy("str"), Some(Ok("plain".to_string())));
        assert_eq!(reader.text_lossy("bin"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.text_lossy("bad"), Some(Ok("\u{FFFD}x".to_string())));
        assert_eq!(reader.text_lossy("int"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.text_lossy("missing"), None);
    }

    #[test]
    fn numbers_and_booleans_read_as_rmpv_reads_them() {
        let entries = pairs(vec![
            ("uint", Value::from(5u64)),
            ("neg", Value::from(-5i64)),
            ("float", Value::F64(1.5)),
            ("f32", Value::F32(0.5)),
            ("nan", Value::F64(f64::NAN)),
            ("bool", Value::Boolean(true)),
            ("text", Value::from("1")),
        ]);
        let reader = MapReader::new(&entries, Dupes::FirstWins);
        assert_eq!(reader.u64("uint"), Some(Ok(5)));
        assert_eq!(reader.u64("neg"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.u64("float"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.f64("uint"), Some(Ok(5.0)), "an integer is a number");
        assert_eq!(reader.f64("neg"), Some(Ok(-5.0)));
        assert_eq!(reader.f64("float"), Some(Ok(1.5)));
        assert_eq!(reader.f64("f32"), Some(Ok(0.5)));
        assert!(matches!(reader.f64("nan"), Some(Ok(nan)) if nan.is_nan()));
        assert_eq!(reader.f64("text"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.bool("bool"), Some(Ok(true)));
        assert_eq!(reader.bool("uint"), Some(Err(Mismatch::WrongType)));
    }

    #[test]
    fn bin_takes_only_bin_and_bin_exact_tells_the_type_from_the_length() {
        let entries = pairs(vec![
            ("four", Value::Binary(vec![1, 2, 3, 4])),
            ("three", Value::Binary(vec![1, 2, 3])),
            ("str", Value::from("abcd")),
            ("list", Value::Array(vec![Value::from(1u64)])),
        ]);
        let reader = MapReader::new(&entries, Dupes::FirstWins);
        assert_eq!(reader.bin("four"), Some(Ok(&[1u8, 2, 3, 4][..])));
        assert_eq!(reader.bin("str"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.bin_exact::<4>("four"), Some(Ok([1, 2, 3, 4])));
        assert_eq!(
            reader.bin_exact::<4>("three"),
            Some(Err(Mismatch::WrongLength))
        );
        assert_eq!(reader.bin_exact::<4>("str"), Some(Err(Mismatch::WrongType)));
        assert_eq!(reader.bin_exact::<4>("missing"), None);
        assert_eq!(reader.array("list"), Some(Ok(&[Value::from(1u64)][..])));
        assert_eq!(reader.array("four"), Some(Err(Mismatch::WrongType)));
        assert!(matches!(reader.map("four"), Some(Err(Mismatch::WrongType))));
    }

    #[test]
    fn the_builder_keeps_push_order_writes_an_explicit_nil_and_omits_none() {
        let mut map = MapBuilder::default();
        map.push("v", 1u64);
        map.push_opt("absent", None::<&str>);
        map.push("next", Value::Nil);
        map.push_opt("name", Some("n"));
        map.push("count", 7u32);
        assert_eq!(
            map.finish(),
            Value::Map(pairs(vec![
                ("v", Value::from(1u64)),
                ("next", Value::Nil),
                ("name", Value::from("n")),
                ("count", Value::from(7u32)),
            ]))
        );
        assert_eq!(MapBuilder::default().finish(), Value::Map(Vec::new()));
    }
}
