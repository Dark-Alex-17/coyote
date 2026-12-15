//! How the runs flags print: aligned text tables and their `--json` forms,
//! and the cell text every runs surface shares.

use super::model::{RunRecord, RunStatus};
use chrono::{DateTime, TimeZone, Utc};
use std::fmt::Display;
use std::time::Duration;

/// The status word, with the exit code of a failed run: `failed (1)`.
#[cfg_attr(not(test), expect(dead_code))] // removed once run listing uses it
pub(crate) fn status_text(record: &RunRecord) -> String {
    match (record.status, record.exit_code) {
        (RunStatus::Failed, Some(code)) => format!("failed ({code})"),
        (status, _) => status.as_str().to_string(),
    }
}

/// `0m43s`, `12m02s`, or `1h05m09s` from an hour on.
#[cfg_attr(not(test), expect(dead_code))] // removed once run listing uses it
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
#[cfg_attr(not(test), expect(dead_code))] // removed once run listing uses it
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

/// What a run is about: its label, else the first line of its prompt,
/// else its arguments.
#[cfg_attr(not(test), expect(dead_code))] // removed once run listing uses it
pub(crate) fn task_text(record: &RunRecord) -> String {
    if let Some(label) = &record.label {
        return label.clone();
    }
    match &record.prompt {
        Some(prompt) => prompt.lines().next().unwrap_or_default().to_string(),
        None => record.argv.join(" "),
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
}
