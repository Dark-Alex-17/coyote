//! How the runs flags print: aligned text tables and their `--json` forms,
//! and the cell text every runs surface shares.

use super::model::{GroupStatus, GroupSummary, RunRecord, RunStatus};
use chrono::{DateTime, TimeZone, Utc};
use nu_ansi_term::{Color, Style};
use serde::Serialize;
use std::fmt::Display;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

const GROUP_HEADER: [&str; 6] = [
    "GROUP", "STATUS", "PARALLEL", "RUNNING", "QUEUED", "FINISHED",
];
const STATUS_COLUMN: usize = 1;
const COLUMN_GAP: &str = "  ";

/// The groups as a table: left-aligned columns, each as wide as its widest
/// cell, two spaces apart. With `colour`, the header is dim and the status
/// coloured.
pub(crate) fn groups_table(groups: &[GroupSummary], colour: bool) -> String {
    let rows: Vec<[String; 6]> = groups
        .iter()
        .map(|group| {
            [
                group.name.clone(),
                group.status.as_str().to_string(),
                group.parallel.to_string(),
                group.running.to_string(),
                group.queued.to_string(),
                group.finished.to_string(),
            ]
        })
        .collect();
    let mut widths = GROUP_HEADER.map(UnicodeWidthStr::width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    let header_style = colour.then(|| Style::new().dimmed());
    let mut lines = vec![table_line(&GROUP_HEADER, &widths, |_| header_style)];
    for (row, group) in rows.iter().zip(groups) {
        let status_style = colour.then(|| status_style(group.status));
        lines.push(table_line(row, &widths, |column| {
            status_style.filter(|_| column == STATUS_COLUMN)
        }));
    }
    lines.join("\n")
}

fn status_style(status: GroupStatus) -> Style {
    match status {
        GroupStatus::Running => Color::Green.normal(),
        GroupStatus::Paused => Color::Yellow.normal(),
    }
}

/// One line of the table, without trailing spaces.
fn table_line(
    cells: &[impl AsRef<str>],
    widths: &[usize],
    style: impl Fn(usize) -> Option<Style>,
) -> String {
    let last = cells.len() - 1;
    let mut line = String::new();
    for (column, (cell, width)) in cells.iter().zip(widths).enumerate() {
        let cell = cell.as_ref();
        match style(column) {
            Some(style) => line.push_str(&style.paint(cell).to_string()),
            None => line.push_str(cell),
        }
        if column < last {
            line.push_str(&" ".repeat(width - cell.width()));
            line.push_str(COLUMN_GAP);
        }
    }
    line
}

#[derive(Serialize)]
struct GroupsJson<'a> {
    groups: Vec<GroupJson<'a>>,
}

#[derive(Serialize)]
struct GroupJson<'a> {
    name: &'a str,
    status: &'static str,
    parallel: usize,
    running: usize,
    queued: usize,
    finished: usize,
}

/// `{"groups": [{"name", "status", "parallel", "running", "queued",
/// "finished"}]}` on one line.
pub(crate) fn groups_json(groups: &[GroupSummary]) -> String {
    let report = GroupsJson {
        groups: groups
            .iter()
            .map(|group| GroupJson {
                name: &group.name,
                status: group.status.as_str(),
                parallel: group.parallel,
                running: group.running,
                queued: group.queued,
                finished: group.finished,
            })
            .collect(),
    };
    serde_json::to_string(&report).expect("the groups report serialises")
}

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
    use serde_json::json;

    fn group(name: &str, status: GroupStatus, counts: [usize; 4]) -> GroupSummary {
        GroupSummary {
            name: name.to_string(),
            status,
            parallel: counts[0],
            running: counts[1],
            queued: counts[2],
            finished: counts[3],
        }
    }

    fn sample() -> Vec<GroupSummary> {
        vec![
            group("default", GroupStatus::Paused, [1, 0, 1, 0]),
            group("triage", GroupStatus::Running, [5, 1, 0, 4]),
            group("reviews", GroupStatus::Running, [3, 2, 1, 136]),
        ]
    }

    #[test]
    fn the_table_pads_each_column_to_its_widest_cell() {
        assert_eq!(
            groups_table(&sample(), false),
            "\
GROUP    STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
default  paused   1         0        1       0
triage   running  5         1        0       4
reviews  running  3         2        1       136"
        );
    }

    #[test]
    fn a_long_group_name_widens_its_column() {
        let groups = [group("nightly-builds", GroupStatus::Running, [2, 0, 0, 0])];

        assert_eq!(
            groups_table(&groups, false),
            "\
GROUP           STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
nightly-builds  running  2         0        0       0"
        );
    }

    #[test]
    fn colour_dims_the_header_and_colours_only_the_status() {
        let table = groups_table(&sample()[..2], true);
        let lines: Vec<&str> = table.lines().collect();

        let dim = Style::new().dimmed();
        assert!(
            lines[0].starts_with(&dim.paint("GROUP").to_string()),
            "{table}"
        );
        assert!(
            lines[0].ends_with(&dim.paint("FINISHED").to_string()),
            "{table}"
        );
        let paused = Color::Yellow.normal().paint("paused").to_string();
        assert_eq!(
            lines[1],
            format!("default  {paused}   1         0        1       0")
        );
        let running = Color::Green.normal().paint("running").to_string();
        assert_eq!(
            lines[2],
            format!("triage   {running}  5         1        0       4")
        );
    }

    #[test]
    fn the_json_lists_each_group_with_its_counts_in_order() {
        let report = groups_json(&sample()[..1]);

        assert_eq!(
            report,
            r#"{"groups":[{"name":"default","status":"paused","parallel":1,"running":0,"queued":1,"finished":0}]}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(
            parsed,
            json!({"groups": [{"name": "default", "status": "paused", "parallel": 1, "running": 0, "queued": 1, "finished": 0}]})
        );
    }

    #[test]
    fn no_groups_is_an_empty_list() {
        assert_eq!(groups_json(&[]), r#"{"groups":[]}"#);
    }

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
