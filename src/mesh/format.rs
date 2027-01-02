use std::time::{Duration, SystemTime};

/// RFC 3339 UTC to the second, the timestamp form every human-readable mesh file uses.
/// A time past either end of the calendar renders as that end rather than failing,
/// since some of the times shown were a peer's to choose.
pub(crate) fn rfc3339_utc(time: SystemTime) -> String {
    let (whole_seconds, clamp) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => (
            i64::try_from(since.as_secs()).ok(),
            chrono::DateTime::<chrono::Utc>::MAX_UTC,
        ),
        Err(before) => {
            let before = before.duration();
            let secs = before.as_secs() + u64::from(before.subsec_nanos() > 0);
            (
                i64::try_from(secs).ok().map(|secs| -secs),
                chrono::DateTime::<chrono::Utc>::MIN_UTC,
            )
        }
    };
    whole_seconds
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .unwrap_or(clamp)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub(crate) fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(SystemTime::from)
}

/// How long ago `then` was, in the coarsest unit that fits: `12s ago`, `3m ago`, `2h ago`,
/// `5d ago`. A `then` in the future reads as `0s ago`.
pub(crate) fn age_text(now: SystemTime, then: SystemTime) -> String {
    elapsed_text(now.duration_since(then).unwrap_or_default())
}

/// `age_text` for a span already in hand, as from an `Instant`.
pub(crate) fn elapsed_text(elapsed: Duration) -> String {
    format!("{} ago", span_text(elapsed))
}

/// A span in the coarsest unit that fits: `45s`, `12m`, `1h`, `2d`.
pub(crate) fn span_text(span: Duration) -> String {
    match span.as_secs() {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `span_text` rounded to the nearest whole unit rather than down, so a span just short
/// of two hours reads `2h`; a span that rounds up to the next unit reads in that unit.
pub(crate) fn span_text_nearest(span: Duration) -> String {
    let secs = span.as_secs() + u64::from(span.subsec_millis() >= 500);
    let unit = match secs {
        s if s < 60 => 1,
        s if s < 3600 => 60,
        s if s < 86_400 => 3600,
        _ => 86_400,
    };
    span_text(Duration::from_secs((secs + unit / 2) / unit * unit))
}

/// `0 bytes`, `1 byte`, `512 bytes`, then decimal units: one decimal below ten of a unit
/// (`1.2 KB`), whole above (`16 KB`, `3 MB`), with a `.0` dropped (`2 KB`).
pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: [(&str, f64); 3] = [("GB", 1e9), ("MB", 1e6), ("KB", 1e3)];
    let size = bytes as f64;
    match UNITS.iter().find(|(_, unit)| size >= *unit) {
        None if bytes == 1 => "1 byte".to_string(),
        None => format!("{bytes} bytes"),
        Some((name, unit)) => {
            let scaled = size / unit;
            let shown = if scaled < 10.0 {
                format!("{scaled:.1}")
            } else {
                format!("{scaled:.0}")
            };
            format!("{} {name}", shown.strip_suffix(".0").unwrap_or(&shown))
        }
    }
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn decode_hex(text: &str) -> Option<Vec<u8>> {
    // `from_str_radix` would take a sign, so the digits are checked first.
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// `'a'`, `'a' and 'b'`, `'a', 'b' and 'c'`.
pub(crate) fn quoted_names(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_in_bytes_then_decimal_units() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1), "1 byte");
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(999), "999 bytes");
        assert_eq!(human_size(1_200), "1.2 KB");
        assert_eq!(human_size(2_048), "2 KB");
        assert_eq!(human_size(16_384), "16 KB");
        assert_eq!(human_size(3_000_000), "3 MB");
        assert_eq!(human_size(2_500_000_000), "2.5 GB");
    }

    #[test]
    fn a_span_rounds_to_the_nearest_unit_and_carries_into_the_next() {
        let secs = Duration::from_secs;
        for (span, shown) in [
            (secs(0), "0s"),
            (Duration::from_millis(59_600), "1m"),
            (secs(89), "1m"),
            (secs(90), "2m"),
            (secs(59 * 60 + 29), "59m"),
            (secs(59 * 60 + 30), "1h"),
            (secs(2 * 3600 - 1), "2h"),
            (secs(3600 + 29 * 60), "1h"),
            (secs(23 * 3600 + 30 * 60), "1d"),
            (secs(86_400 + 11 * 3600), "1d"),
            (secs(86_400 + 12 * 3600), "2d"),
        ] {
            assert_eq!(span_text_nearest(span), shown, "{span:?}");
        }
        assert_eq!(
            span_text(secs(2 * 3600 - 1)),
            "1h",
            "span_text still floors"
        );
    }

    #[test]
    fn rfc3339_round_trips_to_the_second() {
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        let text = rfc3339_utc(time);
        assert_eq!(text, "2026-09-21T14:13:20Z");
        assert_eq!(parse_rfc3339(&text), Some(time));
        assert_eq!(parse_rfc3339("yesterday"), None);
    }

    #[test]
    fn rfc3339_renders_every_system_time_without_failing() {
        use std::time::Duration;
        // SystemTime's range is platform-specific (Windows holds 100 ns ticks in an
        // i64), so the far legs only run where the input itself is representable.
        let far_future = [u64::MAX / 2, 9_000_000_000_000]
            .into_iter()
            .filter_map(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)));
        for time in far_future {
            assert_eq!(
                rfc3339_utc(time),
                "+262142-12-31T23:59:59Z",
                "a time past the calendar's end reads as that end"
            );
        }
        assert_eq!(
            rfc3339_utc(SystemTime::UNIX_EPOCH - Duration::from_millis(1_500)),
            "1969-12-31T23:59:58Z",
            "a time before the epoch is floored to its second"
        );
        if let Some(far_past) =
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(u64::MAX / 2))
        {
            assert_eq!(rfc3339_utc(far_past), "-262143-01-01T00:00:00Z");
        }
    }

    #[test]
    fn hex_lower_is_lowercase_zero_padded() {
        assert_eq!(hex_lower(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(hex_lower(&[]), "");
    }

    #[test]
    fn decode_hex_takes_hex_digit_pairs_and_nothing_else() {
        assert_eq!(decode_hex("00abFF"), Some(vec![0x00, 0xab, 0xff]));
        assert_eq!(decode_hex(""), Some(vec![]));
        for text in ["abc", "+1", "-1", "0x", "zz", "a b", "é1"] {
            assert_eq!(decode_hex(text), None, "{text:?}");
        }
    }
}
