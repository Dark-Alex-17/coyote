//! The cell text every runs surface shares: a run's status, times and task,
//! the glyphs between and after them, and the control-character stripping
//! every label, prompt and log line goes through before it prints.

use super::model::{RunRecord, RunStatus};
use super::records::WorkerRunTag;
use chrono::{DateTime, TimeZone, Utc};
use std::fmt::Display;
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Between the parts of a one-line summary: `running · parallel 3`. debris-exempt
pub(crate) const SEPARATOR: &str = " · "; // debris-exempt
/// Ends a cell cut to fit its column.
pub(crate) const ELLIPSIS: char = '…'; // debris-exempt
/// A field or cell with no value.
pub(crate) const MISSING: &str = "-";

/// `text` without control characters, bidi embeddings, overrides and
/// isolates, zero-width characters or line and paragraph separators, so a
/// label, prompt or log line cannot move the cursor, restyle the terminal, or
/// reorder or hide the text around it.
pub(crate) fn strip_control(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() && !is_invisible_format(c))
        .collect()
}

/// Whether `c` is in Unicode general category Cf (format: bidi marks,
/// zero-width and other invisible characters) or is U+2028 or U+2029.
/// The ranges are Cf as of Unicode 16; a test holds them to the regex
/// crate's tables.
pub(crate) fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{600}'..='\u{605}'
            | '\u{61C}'
            | '\u{6DD}'
            | '\u{70F}'
            | '\u{890}'..='\u{891}'
            | '\u{8E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// `text` cut to `width` columns, ending in an ellipsis when cut. A `width`
/// too narrow for the ellipsis still gets it.
pub(crate) fn fit_width(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let budget = width.saturating_sub(ELLIPSIS.width().unwrap_or(1));
    let mut fitted = String::new();
    let mut used = 0;
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > budget {
            break;
        }
        fitted.push(c);
    }
    fitted.push(ELLIPSIS);
    fitted
}

/// The status word, with the exit code of a failed run: `failed (1)`.
pub(crate) fn status_text(record: &RunRecord) -> String {
    match (record.status, record.exit_code) {
        (RunStatus::Failed, Some(code)) => format!("failed ({code})"),
        (status, _) => status.as_str().to_string(),
    }
}

/// `0m43s`, `12m02s`, or `1h05m09s` from an hour on.
pub(crate) fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m{seconds:02}s")
    } else {
        format!("{minutes}m{seconds:02}s")
    }
}

/// When a run started, in `now`'s time zone: `13:05:40` on `now`'s day,
/// `Dec 13 18:20` on any other.
pub(crate) fn started_text<Tz: TimeZone>(started: DateTime<Utc>, now: &DateTime<Tz>) -> String
where
    Tz::Offset: Display,
{
    let started = started.with_timezone(&now.timezone());
    if started.date_naive() == now.date_naive() {
        started.format("%H:%M:%S").to_string()
    } else {
        started.format("%b %e %H:%M").to_string()
    }
}

/// How long a run has been going while it is unfinished, and how long it
/// took once finished. `-` before it starts, and for a finished run with no
/// end time.
pub(crate) fn elapsed_text(record: &RunRecord, now: DateTime<Utc>) -> String {
    let Some(started) = record.started_at else {
        return MISSING.to_string();
    };
    let end = if record.status.is_finished() {
        record.ended_at
    } else {
        Some(now)
    };
    match end {
        Some(end) => duration_text((end - started).to_std().unwrap_or_default()),
        None => MISSING.to_string(),
    }
}

/// A worker run's marker, requester and task: `worker · <requester> · task <id>`,
/// with `-` in place of a requester that is empty once stripped.
pub(crate) fn worker_text(tag: &WorkerRunTag) -> String {
    let requester = strip_control(&tag.requester_label);
    let requester = if requester.is_empty() {
        MISSING
    } else {
        requester.as_str()
    };
    format!(
        "worker{SEPARATOR}{requester}{SEPARATOR}task {}",
        strip_control(&tag.task)
    )
}

/// The requester label of the newest worker run in `group`, stripped, or
/// `None` when no run in it carries a worker tag or the label strips to
/// nothing.
pub(crate) fn group_requester<'a>(
    runs: impl IntoIterator<Item = &'a RunRecord>,
    group: &str,
) -> Option<String> {
    runs.into_iter()
        .filter(|run| run.group == group)
        .filter_map(|run| Some((run.created_at, run.worker.as_ref()?)))
        .max_by_key(|(created_at, _)| *created_at)
        .map(|(_, tag)| strip_control(&tag.requester_label))
        .filter(|label| !label.is_empty())
}

/// What a run is about: its worker tag, else its label, else the first line
/// of its prompt, else its arguments, with control characters stripped.
pub(crate) fn task_text(record: &RunRecord) -> String {
    if let Some(tag) = &record.worker {
        return worker_text(tag);
    }
    if let Some(label) = &record.label {
        return strip_control(label);
    }
    match &record.prompt {
        Some(prompt) => strip_control(prompt.lines().next().unwrap_or_default()),
        None => strip_control(&record.argv.join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::test_support::record;
    use chrono::FixedOffset;

    #[test]
    fn a_failed_run_shows_its_exit_code_and_others_their_word() {
        let failed = RunRecord {
            exit_code: Some(1),
            ..record(49, "reviews", RunStatus::Failed)
        };
        let success = RunRecord {
            exit_code: Some(0),
            ..record(50, "reviews", RunStatus::Success)
        };

        assert_eq!(status_text(&failed), "failed (1)");
        assert_eq!(status_text(&success), "success");
        assert_eq!(
            status_text(&record(1, "default", RunStatus::DependencyFailed)),
            "dependency-failed"
        );
        assert_eq!(
            status_text(&record(2, "default", RunStatus::Queued)),
            "queued"
        );
    }

    #[test]
    fn durations_read_as_minutes_and_padded_seconds() {
        assert_eq!(duration_text(Duration::from_secs(43)), "0m43s");
        assert_eq!(duration_text(Duration::from_secs(252)), "4m12s");
        assert_eq!(duration_text(Duration::from_secs(722)), "12m02s");
        assert_eq!(duration_text(Duration::from_millis(5_999)), "0m05s");
        assert_eq!(duration_text(Duration::from_secs(3_909)), "1h05m09s");
    }

    #[test]
    fn a_start_today_shows_the_time_and_an_earlier_one_the_date() {
        let zone = FixedOffset::east_opt(2 * 3600).unwrap();
        let now = zone.with_ymd_and_hms(2026, 12, 15, 13, 6, 23).unwrap();
        let utc = |day, hour, minute, second| {
            Utc.with_ymd_and_hms(2026, 12, day, hour, minute, second)
                .unwrap()
        };

        assert_eq!(started_text(utc(15, 11, 5, 40), &now), "13:05:40");
        assert_eq!(started_text(utc(13, 16, 20, 9), &now), "Dec 13 18:20");
        assert_eq!(started_text(utc(3, 16, 20, 9), &now), "Dec  3 18:20");
        // 23:30 UTC on the 14th is already the 15th two hours east.
        assert_eq!(started_text(utc(14, 23, 30, 0), &now), "01:30:00");
    }

    #[test]
    fn the_task_is_the_label_else_the_first_prompt_line() {
        let labelled = RunRecord {
            label: Some("web-app/pr:812#jdoe@44ab01c9".to_string()),
            prompt: Some("Mode: REVIEW\nPR: 812".to_string()),
            ..record(52, "reviews", RunStatus::Running)
        };
        let prompted = RunRecord {
            prompt: Some("summarize what changed in ~/code/foo since monday\nbe brief".to_string()),
            ..record(54, "default", RunStatus::Queued)
        };
        let macro_only = RunRecord {
            argv: vec!["--macro".to_string(), "triage".to_string()],
            ..record(55, "triage", RunStatus::Queued)
        };

        assert_eq!(task_text(&labelled), "web-app/pr:812#jdoe@44ab01c9");
        assert_eq!(
            task_text(&prompted),
            "summarize what changed in ~/code/foo since monday"
        );
        assert_eq!(task_text(&macro_only), "--macro triage");
    }

    #[test]
    fn the_task_drops_control_characters() {
        let labelled = RunRecord {
            label: Some("pr\u{1b}[2J:812\u{7}".to_string()),
            ..record(52, "reviews", RunStatus::Running)
        };
        let prompted = RunRecord {
            prompt: Some("fix\u{1b}[31m it\tnow\nsecond line".to_string()),
            ..record(53, "reviews", RunStatus::Queued)
        };
        let macro_only = RunRecord {
            argv: vec!["--macro".to_string(), "tri\u{8}age\r".to_string()],
            ..record(54, "triage", RunStatus::Queued)
        };

        assert_eq!(task_text(&labelled), "pr[2J:812");
        assert_eq!(task_text(&prompted), "fix[31m itnow");
        assert_eq!(task_text(&macro_only), "--macro triage");
    }

    fn tagged(id: u64, group: &str, requester_label: &str, minute: u32) -> RunRecord {
        RunRecord {
            label: Some("work:dev 7f3a9c01".to_string()),
            prompt: Some("peer task text".to_string()),
            created_at: Utc.with_ymd_and_hms(2026, 12, 13, 18, minute, 0).unwrap(),
            worker: Some(WorkerRunTag {
                task: "task-7".to_string(),
                requester_label: requester_label.to_string(),
            }),
            ..record(id, group, RunStatus::Running)
        }
    }

    #[test]
    fn a_worker_run_is_its_tag_and_never_its_label_or_prompt() {
        let run = tagged(70, "work-ab12cd34", "alice", 0);

        assert_eq!(task_text(&run), "worker · alice · task task-7");
    }

    #[test]
    fn the_worker_tag_drops_control_characters() {
        let tag = WorkerRunTag {
            task: "task\u{1b}[2J-7\u{7}".to_string(),
            requester_label: "al\u{1b}[31mice\u{7}\r\n\u{202E}".to_string(),
        };

        assert_eq!(worker_text(&tag), "worker · al[31mice · task task[2J-7");
    }

    #[test]
    fn a_group_takes_the_requester_of_its_newest_worker_run() {
        let runs = [
            tagged(70, "work-ab12cd34", "alice", 5),
            tagged(71, "work-ab12cd34", "alice (laptop)", 9),
            tagged(72, "work-ab12cd34", "old name", 1),
            tagged(73, "work-ffff0000", "bob", 30),
            record(74, "reviews", RunStatus::Running),
        ];

        assert_eq!(
            group_requester(&runs, "work-ab12cd34").as_deref(),
            Some("alice (laptop)")
        );
        assert_eq!(group_requester(&runs, "reviews"), None);
        assert_eq!(group_requester(&runs, "missing"), None);
    }

    #[test]
    fn a_requester_that_strips_to_nothing_is_missing() {
        let runs = [tagged(70, "work-ab12cd34", "\u{1b}\u{7}\u{202E}", 0)];

        assert_eq!(task_text(&runs[0]), "worker · - · task task-7");
        assert_eq!(group_requester(&runs, "work-ab12cd34"), None);
    }

    #[test]
    fn stripping_drops_bidi_and_zero_width_characters() {
        assert_eq!(
            strip_control("a\u{202E}b\u{202A}c\u{2066}d\u{2069}e\u{200B}f\u{200F}g\u{FEFF}h"),
            "abcdefgh"
        );
        assert_eq!(strip_control("\u{2067}\u{202D}\u{200D}"), "");
        assert_eq!(
            strip_control("caf\u{e9} \u{2014} \u{2070}"),
            "caf\u{e9} \u{2014} \u{2070}"
        );
    }

    #[test]
    fn stripping_drops_every_format_character_and_the_line_separators() {
        let named = [
            '\u{202E}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{061C}',
            '\u{2028}',
            '\u{2029}',
            '\u{2060}',
            '\u{2061}',
            '\u{2062}',
            '\u{2063}',
            '\u{2064}',
            '\u{00AD}',
            '\u{200B}',
            '\u{200E}',
            '\u{FEFF}',
            '\u{E0041}',
        ];
        for c in named {
            assert_eq!(
                strip_control(&format!("a{c}b")),
                "ab",
                "U+{:04X}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn the_format_ranges_are_unicode_cf_and_the_two_separators() {
        let cf = fancy_regex::Regex::new(r"^[\p{Cf}\x{2028}\x{2029}]$").unwrap();
        let mut buf = [0; 4];
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            assert_eq!(
                is_invisible_format(c),
                cf.is_match(c.encode_utf8(&mut buf)).unwrap(),
                "U+{:04X}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn a_cell_wider_than_its_column_ends_in_an_ellipsis() {
        assert_eq!(fit_width("triage bug 4821", 15), "triage bug 4821");
        assert_eq!(
            fit_width("triage bug 4821", 10),
            format!("triage bu{ELLIPSIS}")
        );
        assert_eq!(fit_width("日本語のラベル", 6), format!("日本{ELLIPSIS}"));
        assert_eq!(fit_width("abc", 0), ELLIPSIS.to_string());
    }

    #[test]
    fn the_time_is_elapsed_while_running_and_total_once_finished() {
        let at = |hour, minute, second| {
            Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, second)
                .unwrap()
        };
        let now = at(13, 6, 23);
        let running = RunRecord {
            started_at: Some(at(13, 5, 40)),
            ..record(52, "reviews", RunStatus::Running)
        };
        let paused = RunRecord {
            started_at: Some(at(12, 58, 2)),
            ..record(55, "triage", RunStatus::Paused)
        };
        let failed = RunRecord {
            started_at: Some(at(9, 20, 3)),
            ended_at: Some(at(9, 32, 5)),
            ..record(49, "reviews", RunStatus::Failed)
        };
        let unended = RunRecord {
            started_at: Some(at(9, 20, 3)),
            ..record(48, "reviews", RunStatus::Killed)
        };

        assert_eq!(elapsed_text(&running, now), "0m43s");
        assert_eq!(elapsed_text(&paused, now), "8m21s");
        assert_eq!(elapsed_text(&failed, now), "12m02s");
        assert_eq!(elapsed_text(&unended, now), "-");
        assert_eq!(
            elapsed_text(&record(53, "reviews", RunStatus::Queued), now),
            "-"
        );
    }
}
