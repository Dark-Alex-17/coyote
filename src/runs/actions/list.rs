//! Listing runs and showing one.

use super::{ActionReport, COLUMN_GAP, OutcomeKind, ReportData, no_run_message, table_line};
use crate::runs::engine::Engine;
use crate::runs::format::{
    MISSING, SEPARATOR, elapsed_text, fit_width, group_requester, started_text, status_text,
    strip_control, task_text, worker_text,
};
use crate::runs::model::{
    FinishedView, RunGroup, RunId, RunRecord, RunStatus, RunUsage, RunsSnapshot, finished_view,
};
use crate::utils::home_relative;
use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use nu_ansi_term::Style;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

const RUN_HEADER: [&str; 6] = ["ID", "STATUS", "TASK", "AGENT", "STARTED", "TIME"];
const TASK_COLUMN: usize = 2;
const INDENT: &str = "  ";
/// Finished runs each group shows without `--run-all`.
const FINISHED_SHOWN: usize = 5;
const NO_AGENT: &str = "(none)";
/// The width of the field names down the left of `--run-show`.
const FIELD_WIDTH: usize = 9;
/// A value followed by more fields on its line is padded to this width, so
/// those fields line up from line to line.
const PAIRED_VALUE_WIDTH: usize = 18;
const PAIR_GAP: &str = "   ";
const PROMPT_LINES: usize = 3;
const LOG_TAIL_LINES: usize = 5;
const LOG_TAIL_BYTES: u64 = 16 * 1024;

/// The runs `--list-runs` shows, one section per group with any.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunList {
    sections: Vec<Section>,
}

#[derive(Debug, Clone, PartialEq)]
struct Section {
    group: RunGroup,
    /// Over every run of the group, shown or not.
    counts: StageCounts,
    /// Taken from every run of the group, so it survives the finished cap.
    requester: Option<String>,
    /// Started runs, then those not started, then finished runs; newest
    /// first within each.
    runs: Vec<RunRecord>,
    hidden: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct StageCounts {
    running: usize,
    paused: usize,
    queued: usize,
    finished: usize,
}

impl StageCounts {
    fn of<'a>(runs: impl Iterator<Item = &'a RunRecord>) -> Self {
        let mut counts = Self::default();
        for run in runs {
            match run.status {
                RunStatus::Running => counts.running += 1,
                RunStatus::Paused => counts.paused += 1,
                RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => counts.queued += 1,
                RunStatus::Success
                | RunStatus::Failed
                | RunStatus::Killed
                | RunStatus::SpawnFailed
                | RunStatus::DependencyFailed => counts.finished += 1,
            }
        }
        counts
    }
}

/// One run as `--run-show` prints it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunDetail {
    pub(super) record: RunRecord,
    /// The last lines of its log, as written; empty when there is no log.
    log_tail: Vec<String>,
}

pub(super) async fn list(
    engine: &mut Engine,
    group: Option<String>,
    all: bool,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    Ok(list_report(&snapshot, group.as_deref(), all))
}

pub(super) async fn show(engine: &mut Engine, id: RunId) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    Ok(show_report(&snapshot, id))
}

/// Every run of every group with `all`, else `finished_view`'s runs. A
/// named `group` must exist.
fn list_report(snapshot: &RunsSnapshot, group: Option<&str>, all: bool) -> ActionReport {
    if let Some(name) = group
        && !snapshot.groups.iter().any(|known| known.name == name)
    {
        return ActionReport::failed(
            None,
            OutcomeKind::Refused,
            format!("no run group {name} (create it with --run-group-add {name})"),
        );
    }
    let view = if all {
        FinishedView {
            runs: snapshot.runs.iter().collect(),
            hidden: BTreeMap::new(),
        }
    } else {
        finished_view(&snapshot.runs, FINISHED_SHOWN)
    };
    let sections = snapshot
        .groups
        .iter()
        .filter(|known| group.is_none_or(|name| known.name == name))
        .filter_map(|known| {
            let mut runs: Vec<RunRecord> = view
                .runs
                .iter()
                .filter(|run| run.group == known.name)
                .map(|&run| run.clone())
                .collect();
            if runs.is_empty() {
                return None;
            }
            runs.sort_by_key(|run| (stage(run.status), Reverse((run.ended_at, run.id))));
            Some(Section {
                group: known.clone(),
                counts: StageCounts::of(snapshot.runs.iter().filter(|run| run.group == known.name)),
                requester: group_requester(&snapshot.runs, &known.name),
                runs,
                hidden: view.hidden.get(known.name.as_str()).copied().unwrap_or(0),
            })
        })
        .collect();
    ActionReport {
        outcomes: Vec::new(),
        data: Some(ReportData::List(RunList { sections })),
    }
}

fn stage(status: RunStatus) -> u8 {
    match status {
        RunStatus::Running | RunStatus::Paused => 0,
        RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => 1,
        RunStatus::Success
        | RunStatus::Failed
        | RunStatus::Killed
        | RunStatus::SpawnFailed
        | RunStatus::DependencyFailed => 2,
    }
}

fn show_report(snapshot: &RunsSnapshot, id: RunId) -> ActionReport {
    let Some(record) = snapshot.runs.iter().find(|run| run.id == id) else {
        return ActionReport::failed(
            Some(id),
            OutcomeKind::NotFound,
            no_run_message(id, snapshot),
        );
    };
    ActionReport {
        outcomes: Vec::new(),
        data: Some(ReportData::Show(Box::new(RunDetail {
            log_tail: log_tail(&record.log_path),
            record: record.clone(),
        }))),
    }
}

/// The last `LOG_TAIL_LINES` lines of the log at `path`, read without
/// writing to it. Empty when it cannot be read.
fn log_tail(path: &Path) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let start = file
        .metadata()
        .map_or(0, |meta| meta.len().saturating_sub(LOG_TAIL_BYTES));
    let mut bytes = Vec::new();
    if file
        .seek(SeekFrom::Start(start))
        .and_then(|_| file.read_to_end(&mut bytes))
        .is_err()
    {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    // A read from the middle of the file starts inside a line.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// One section per group, blank-line separated, its columns as wide as
/// their widest cell across every section. With a `width`, TASK is cut so
/// the rows fit it; without one nothing is cut. `None` when nothing shows.
pub(super) fn list_text<Tz: TimeZone>(
    list: &RunList,
    now: &DateTime<Tz>,
    colour: bool,
    width: Option<usize>,
) -> Option<String>
where
    Tz::Offset: Display,
{
    if list.sections.is_empty() {
        return None;
    }
    let rows: Vec<Vec<[String; 6]>> = list
        .sections
        .iter()
        .map(|section| section.runs.iter().map(|run| run_row(run, now)).collect())
        .collect();
    let mut widths = RUN_HEADER.map(UnicodeWidthStr::width);
    for row in rows.iter().flatten() {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    if let Some(width) = width {
        let line =
            INDENT.len() + widths.iter().sum::<usize>() + COLUMN_GAP.len() * (widths.len() - 1);
        let task_floor = RUN_HEADER[TASK_COLUMN].width();
        widths[TASK_COLUMN] = widths[TASK_COLUMN]
            .saturating_sub(line.saturating_sub(width))
            .max(task_floor);
    }
    let header_style = colour.then(|| Style::new().dimmed());
    let sections: Vec<String> = list
        .sections
        .iter()
        .zip(rows)
        .map(|(section, rows)| {
            let mut lines = vec![
                section_header(section),
                format!(
                    "{INDENT}{}",
                    table_line(&RUN_HEADER, &widths, |_| header_style)
                ),
            ];
            for mut row in rows {
                row[TASK_COLUMN] = fit_width(&row[TASK_COLUMN], widths[TASK_COLUMN]);
                lines.push(format!("{INDENT}{}", table_line(&row, &widths, |_| None)));
            }
            if section.hidden > 0 {
                lines.push(hidden_line(section.hidden));
            }
            lines.join("\n")
        })
        .collect();
    Some(sections.join("\n\n"))
}

/// The group name and status, then the parallel limit and the non-empty
/// stage counts (comma-separated), joined by `SEPARATOR`.
fn section_header(section: &Section) -> String {
    let StageCounts {
        running,
        paused,
        queued,
        finished,
    } = section.counts;
    let counts: Vec<String> = [
        (running, "running"),
        (paused, "paused"),
        (queued, "queued"),
        (finished, "finished"),
    ]
    .into_iter()
    .filter(|&(count, _)| count > 0)
    .map(|(count, stage)| format!("{count} {stage}"))
    .collect();
    let requester = section
        .requester
        .as_ref()
        .map(|label| format!(" ({label})"))
        .unwrap_or_default();
    format!(
        "{}{requester}  {}{SEPARATOR}parallel {}{SEPARATOR}{}",
        strip_control(&section.group.name),
        section.group.status.as_str(),
        section.group.parallel,
        counts.join(", ")
    )
}

fn hidden_line(hidden: usize) -> String {
    let (runs, them) = if hidden == 1 {
        ("run", "it")
    } else {
        ("runs", "them")
    };
    format!("{INDENT}+ {hidden} older finished {runs} (--run-all shows {them})")
}

fn run_row<Tz: TimeZone>(run: &RunRecord, now: &DateTime<Tz>) -> [String; 6]
where
    Tz::Offset: Display,
{
    [
        run.id.to_string(),
        status_text(run),
        task_text(run),
        run.agent
            .as_deref()
            .map_or_else(|| NO_AGENT.to_string(), strip_control),
        run.started_at
            .map_or_else(|| MISSING.to_string(), |at| started_text(at, now)),
        elapsed_text(run, now.with_timezone(&Utc)),
    ]
}

#[derive(Serialize)]
struct ListJson<'a> {
    groups: BTreeMap<&'a str, ListGroupJson>,
    runs: Vec<&'a RunRecord>,
}

#[derive(Serialize)]
struct ListGroupJson {
    status: &'static str,
    parallel: usize,
}

/// `{"groups": {"<name>": {"status", "parallel"}}, "runs": [<RunRecord>]}`
/// on one line, the runs in the text's order.
pub(super) fn list_json(list: &RunList) -> String {
    let report = ListJson {
        groups: list
            .sections
            .iter()
            .map(|section| {
                (
                    section.group.name.as_str(),
                    ListGroupJson {
                        status: section.group.status.as_str(),
                        parallel: section.group.parallel,
                    },
                )
            })
            .collect(),
        runs: list
            .sections
            .iter()
            .flat_map(|section| &section.runs)
            .collect(),
    };
    serde_json::to_string(&report).expect("the run list serialises")
}

/// The `--run-show` block: a field per line, the first prompt lines and
/// the log's last lines. Times are in `now`'s time zone.
pub(super) fn show_text<Tz: TimeZone>(detail: &RunDetail, now: &DateTime<Tz>) -> String
where
    Tz::Offset: Display,
{
    let record = &detail.record;
    let text = |value: Option<&str>| value.map_or_else(|| MISSING.to_string(), strip_control);
    let created = record.created_at.with_timezone(&now.timezone());
    let at = |time: Option<DateTime<Utc>>| {
        time.map_or_else(|| MISSING.to_string(), |time| started_text(time, &created))
    };
    let after = if record.after.is_empty() {
        MISSING.to_string()
    } else {
        let ids: Vec<String> = record.after.iter().map(RunId::to_string).collect();
        ids.join(", ")
    };
    let mut lines = vec![
        format!("Run {}  {}", record.id, show_status(record)),
        field_line("group", &strip_control(&record.group), &[]),
        field_line("label", &text(record.label.as_deref()), &[]),
    ];
    if let Some(tag) = &record.worker {
        lines.push(field_line("worker", &worker_text(tag), &[]));
    }
    lines.extend([
        field_line(
            "agent",
            &text(record.agent.as_deref()),
            &[("model", text(record.model.as_deref()))],
        ),
        field_line("cwd", &strip_control(&home_relative(&record.cwd)), &[]),
        field_line(
            "created",
            &created.format("%Y-%m-%d %H:%M:%S").to_string(),
            &[
                ("started", at(record.started_at)),
                ("ended", at(record.ended_at)),
                ("took", elapsed_text(record, now.with_timezone(&Utc))),
            ],
        ),
        field_line(
            "after",
            &after,
            &[(
                "rerun of",
                record
                    .rerun_of
                    .map_or_else(|| MISSING.to_string(), |id| id.to_string()),
            )],
        ),
        field_line(
            "usage",
            &record
                .usage
                .as_ref()
                .map_or_else(|| MISSING.to_string(), usage_text),
            &[],
        ),
        field_line("env", &env_text(record), &[]),
        field_line("log", &strip_control(&home_relative(&record.log_path)), &[]),
        field_line("command", &command_text(record), &[]),
    ]);
    // A worker run's prompt would be a peer's task text, which never prints.
    if let Some(prompt) = record.prompt.as_ref().filter(|_| record.worker.is_none()) {
        lines.push(format!("{INDENT}prompt"));
        let prompt_lines: Vec<&str> = prompt.lines().collect();
        for line in prompt_lines.iter().take(PROMPT_LINES) {
            lines.push(format!("{INDENT}{INDENT}{}", strip_control(line)));
        }
        if prompt_lines.len() > PROMPT_LINES {
            lines.push(format!(
                "{INDENT}{INDENT}({} more lines; --json has the full prompt)",
                prompt_lines.len() - PROMPT_LINES
            ));
        }
    }
    if !detail.log_tail.is_empty() {
        lines.push(format!("{INDENT}last lines of log"));
        for line in &detail.log_tail {
            lines.push(format!("{INDENT}{INDENT}{}", strip_control(line)));
        }
    }
    lines.join("\n")
}

fn show_status(record: &RunRecord) -> String {
    match (record.status, record.exit_code) {
        (RunStatus::Failed, Some(code)) => format!("failed (exit {code})"),
        (status, _) => status.as_str().to_string(),
    }
}

fn field_line(key: &str, value: &str, pairs: &[(&str, String)]) -> String {
    let mut line = format!("{INDENT}{key:<FIELD_WIDTH$}{COLUMN_GAP}{value}");
    if !pairs.is_empty() {
        line.push_str(&" ".repeat(PAIRED_VALUE_WIDTH.saturating_sub(value.width())));
    }
    for (key, value) in pairs {
        line.push_str(&format!("{PAIR_GAP}{key}{COLUMN_GAP}{value}"));
    }
    line
}

fn usage_text(usage: &RunUsage) -> String {
    let mut parts = vec![
        format!("{} turns", usage.turns),
        format!("{} tool calls", usage.tool_calls),
    ];
    if usage.input_tokens.is_some() || usage.output_tokens.is_some() {
        let tokens = |count: Option<u64>| count.map_or_else(|| MISSING.to_string(), tokens_text);
        parts.push(format!(
            "{} in / {} out tokens",
            tokens(usage.input_tokens),
            tokens(usage.output_tokens)
        ));
    }
    if let Some(cost) = usage.cost_usd {
        parts.push(format!("${cost:.2}"));
    }
    parts.join(SEPARATOR)
}

/// `812`, `41.3k`, `1.92M`: three significant digits from a thousand on.
fn tokens_text(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let mut value = count as f64;
    for unit in ["k", "M"] {
        value /= 1e3;
        if let Some(digits) = three_significant_digits(value) {
            return format!("{digits}{unit}");
        }
    }
    format!("{value:.0}M")
}

/// `value` rounded to three significant digits, or None when rounding
/// reaches 1000 and the next unit up should be used. The decimal count is
/// picked from the rounded text so `9.999` gives `10.0`, not `10.00`.
fn three_significant_digits(value: f64) -> Option<String> {
    (0..=2usize)
        .rev()
        .map(|decimals| format!("{value:.decimals$}"))
        .find(|text| text.chars().filter(char::is_ascii_digit).count() == 3)
}

/// The deferred specs, the inherited count and the excluded names. A
/// record holds no values, so none can print.
fn env_text(record: &RunRecord) -> String {
    let env = &record.env;
    let mut parts: Vec<String> = env
        .deferred
        .iter()
        .map(|spec| strip_control(spec))
        .collect();
    parts.push(format!("{} inherited", env.inherited));
    if !env.excluded.is_empty() {
        parts.push(strip_control(&format!(
            "excluded: {}",
            env.excluded.join(", ")
        )));
    }
    parts.join(SEPARATOR)
}

/// `coyote` and the run's arguments, the prompt shown as `<prompt>`.
fn command_text(record: &RunRecord) -> String {
    let mut words = vec!["coyote".to_string()];
    words.extend(record.argv.iter().map(|arg| {
        if record.prompt.as_ref() == Some(arg) {
            "<prompt>".to_string()
        } else {
            strip_control(arg)
        }
    }));
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::format::ELLIPSIS;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunEnv};
    use crate::runs::records::WorkerRunTag;
    use serde_json::{Value, json};
    use std::fs;

    fn utc(day: u32, hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, minute, second)
            .unwrap()
    }

    fn now() -> DateTime<Utc> {
        utc(15, 13, 6, 23)
    }

    fn group(name: &str, status: GroupStatus, parallel: usize) -> RunGroup {
        RunGroup {
            name: name.to_string(),
            status,
            parallel,
        }
    }

    fn run(
        id: u64,
        group: &str,
        status: RunStatus,
        label: &str,
        agent: Option<&str>,
        times: (Option<DateTime<Utc>>, Option<DateTime<Utc>>),
    ) -> RunRecord {
        RunRecord {
            label: Some(label.to_string()),
            agent: agent.map(str::to_string),
            started_at: times.0,
            ended_at: times.1,
            exit_code: match status {
                RunStatus::Success => Some(0),
                RunStatus::Failed => Some(1),
                _ => None,
            },
            ..record(id, group, status)
        }
    }

    /// Two groups with runs and an empty paused one; seven finished reviews.
    fn sample() -> RunsSnapshot {
        let reviewer = Some("pr-reviewer");
        let mut runs = vec![
            run(
                43,
                "triage",
                RunStatus::Success,
                "triage bug 4817",
                Some("triage"),
                (Some(utc(13, 21, 4, 0)), Some(utc(13, 21, 9, 10))),
            ),
            run(
                49,
                "reviews",
                RunStatus::Failed,
                "web-app/pr:809#jdoe@a1b2c3d4",
                reviewer,
                (Some(utc(13, 18, 20, 3)), Some(utc(13, 18, 32, 5))),
            ),
            run(
                50,
                "reviews",
                RunStatus::Success,
                "example-api/pr:1674#alicedev@d50453b0",
                reviewer,
                (Some(utc(15, 9, 41, 5)), Some(utc(15, 9, 44, 51))),
            ),
            run(
                51,
                "reviews",
                RunStatus::Running,
                "example-api/pr:1690#alicedev@9c1e2a7b",
                reviewer,
                (Some(utc(15, 13, 2, 11)), None),
            ),
            run(
                52,
                "reviews",
                RunStatus::Running,
                "web-app/pr:812#jdoe@44ab01c9",
                reviewer,
                (Some(utc(15, 13, 5, 40)), None),
            ),
            run(
                53,
                "reviews",
                RunStatus::Queued,
                "example-api/pr:1691#alicedev@0f3d6e21",
                reviewer,
                (None, None),
            ),
            run(
                55,
                "triage",
                RunStatus::Paused,
                "triage bug 4821",
                Some("triage"),
                (Some(utc(15, 12, 58, 2)), None),
            ),
        ];
        for id in 44..=48 {
            runs.push(run(
                id,
                "reviews",
                RunStatus::Killed,
                &format!("older review {id}"),
                None,
                (None, Some(utc(12, 10, id as u32, 0))),
            ));
        }
        runs.sort_by_key(|run| run.id);
        RunsSnapshot {
            groups: vec![
                group("default", GroupStatus::Paused, 1),
                group("reviews", GroupStatus::Running, 3),
                group("triage", GroupStatus::Running, 5),
            ],
            runs,
        }
    }

    fn run_list(report: &ActionReport) -> &RunList {
        match &report.data {
            Some(ReportData::List(list)) => list,
            other => panic!("not a run list: {other:?}"),
        }
    }

    fn listed_ids(report: &ActionReport) -> Vec<u64> {
        run_list(report)
            .sections
            .iter()
            .flat_map(|section| &section.runs)
            .map(|run| run.id.0)
            .collect()
    }

    fn failed_run() -> RunRecord {
        RunRecord {
            model: Some("claude:claude-sonnet-5-5".to_string()),
            prompt: Some(
                "Mode: REVIEW\nPR: https://github.com/acme/web-app/pull/809\nHead SHA: a1b2c3d4\nRepo: acme/web-app\nBe brief"
                    .to_string(),
            ),
            env: RunEnv {
                inherited: 23,
                excluded: vec!["ANTHROPIC_API_KEY".to_string()],
                deferred: vec!["GH_TOKEN=cmd:gh auth token".to_string()],
                literal_names: Vec::new(),
            },
            usage: Some(RunUsage {
                turns: 31,
                tool_calls: 214,
                input_tokens: Some(1_920_000),
                output_tokens: Some(41_300),
                cost_usd: Some(7.84),
                ..RunUsage::default()
            }),
            created_at: utc(13, 18, 19, 58),
            ..run(
                49,
                "reviews",
                RunStatus::Failed,
                "web-app/pr:809#jdoe@a1b2c3d4",
                Some("pr-reviewer"),
                (Some(utc(13, 18, 20, 3)), Some(utc(13, 18, 32, 5))),
            )
        }
    }

    fn shown(record: RunRecord) -> RunDetail {
        RunDetail {
            record,
            log_tail: Vec::new(),
        }
    }

    fn worker_run(id: u64, requester_label: &str, task: &str) -> RunRecord {
        RunRecord {
            label: Some("work:dev 7f3a9c01".to_string()),
            argv: vec![
                "--worker-run=launch".to_string(),
                "--worker-task".to_string(),
                task.to_string(),
            ],
            started_at: Some(utc(15, 13, 5, 40)),
            worker: Some(WorkerRunTag {
                task: task.to_string(),
                requester_label: requester_label.to_string(),
            }),
            ..record(id, "work-ab12cd34", RunStatus::Running)
        }
    }

    #[test]
    fn the_list_shows_a_section_per_group_with_runs_and_counts_the_hidden() {
        let report = list_report(&sample(), None, false);

        assert_eq!(
            list_text(run_list(&report), &now(), false, None).unwrap(),
            "\
reviews  running · parallel 3 · 2 running, 1 queued, 7 finished
  ID  STATUS      TASK                                   AGENT        STARTED       TIME
  52  running     web-app/pr:812#jdoe@44ab01c9           pr-reviewer  13:05:40      0m43s
  51  running     example-api/pr:1690#alicedev@9c1e2a7b  pr-reviewer  13:02:11      4m12s
  53  queued      example-api/pr:1691#alicedev@0f3d6e21  pr-reviewer  -             -
  50  success     example-api/pr:1674#alicedev@d50453b0  pr-reviewer  09:41:05      3m46s
  49  failed (1)  web-app/pr:809#jdoe@a1b2c3d4           pr-reviewer  Dec 13 18:20  12m02s
  48  killed      older review 48                        (none)       -             -
  47  killed      older review 47                        (none)       -             -
  46  killed      older review 46                        (none)       -             -
  + 2 older finished runs (--run-all shows them)

triage  running · parallel 5 · 1 paused, 1 finished
  ID  STATUS      TASK                                   AGENT        STARTED       TIME
  55  paused      triage bug 4821                        triage       12:58:02      8m21s
  43  success     triage bug 4817                        triage       Dec 13 21:04  5m10s"
        );
    }

    #[test]
    fn all_shows_every_run_and_a_group_shows_only_its_section() {
        let snapshot = sample();

        let all = list_report(&snapshot, None, true);
        let triage = list_report(&snapshot, Some("triage"), false);

        assert_eq!(
            listed_ids(&all),
            vec![52, 51, 53, 50, 49, 48, 47, 46, 45, 44, 55, 43]
        );
        assert!(
            !list_text(run_list(&all), &now(), false, None)
                .unwrap()
                .contains("older finished"),
        );
        assert_eq!(listed_ids(&triage), vec![55, 43]);
        assert!(
            list_text(run_list(&triage), &now(), false, None)
                .unwrap()
                .starts_with("triage  running · parallel 5 · 1 paused, 1 finished\n")
        );
    }

    #[test]
    fn one_hidden_run_reads_in_the_singular() {
        assert_eq!(
            hidden_line(1),
            "  + 1 older finished run (--run-all shows it)"
        );
    }

    #[test]
    fn a_missing_group_is_refused_and_an_empty_one_shows_nothing() {
        let snapshot = sample();

        let missing = list_report(&snapshot, Some("nosuch"), false);
        let empty = list_report(&snapshot, Some("default"), false);

        assert_eq!(missing.exit_code(), 1);
        assert_eq!(missing.outcomes[0].kind, OutcomeKind::Refused);
        assert_eq!(
            missing.outcomes[0].message,
            "no run group nosuch (create it with --run-group-add nosuch)"
        );
        assert_eq!(missing.data, None);
        assert_eq!(list_text(run_list(&empty), &now(), false, None), None);
        assert_eq!(list_json(run_list(&empty)), r#"{"groups":{},"runs":[]}"#);
    }

    #[test]
    fn a_finished_run_with_no_end_time_ranks_oldest() {
        let ended = |id, minute| RunRecord {
            ended_at: Some(utc(13, 19, minute, 0)),
            ..record(id, "default", RunStatus::Success)
        };
        let runs = vec![
            ended(1, 50),
            record(2, "default", RunStatus::Killed),
            ended(3, 10),
        ];

        let view = finished_view(&runs, 2);

        let ids: Vec<u64> = view.runs.iter().map(|run| run.id.0).collect();
        assert_eq!(ids, vec![1, 3]);
        assert_eq!(view.hidden, BTreeMap::from([("default", 1)]));
        let snapshot = RunsSnapshot {
            groups: vec![group("default", GroupStatus::Running, 1)],
            runs,
        };
        assert_eq!(
            listed_ids(&list_report(&snapshot, None, true)),
            vec![1, 3, 2]
        );
    }

    #[test]
    fn a_width_cuts_the_task_column_to_fit_and_no_width_cuts_nothing() {
        let snapshot = RunsSnapshot {
            groups: vec![group("default", GroupStatus::Running, 1)],
            runs: vec![run(
                54,
                "default",
                RunStatus::Queued,
                "summarize what changed in ~/code/foo since monday",
                None,
                (None, None),
            )],
        };
        let report = list_report(&snapshot, None, false);
        let list = run_list(&report);

        let piped = list_text(list, &now(), false, None).unwrap();
        let fitted = list_text(list, &now(), false, Some(60)).unwrap();
        let narrow = list_text(list, &now(), false, Some(10)).unwrap();

        assert!(
            piped
                .ends_with("summarize what changed in ~/code/foo since monday  (none)  -        -"),
            "{piped}"
        );
        assert_eq!(
            fitted.lines().nth(2).unwrap(),
            format!("  54  queued  summarize what changed{ELLIPSIS}  (none)  -        -")
        );
        assert!(
            fitted.lines().skip(1).all(|line| line.width() <= 60),
            "{fitted}"
        );
        assert_eq!(
            narrow.lines().nth(2).unwrap(),
            format!("  54  queued  sum{ELLIPSIS}  (none)  -        -")
        );
    }

    #[test]
    fn colour_dims_only_the_column_header() {
        let report = list_report(&sample(), Some("triage"), false);

        let text = list_text(run_list(&report), &now(), true, None).unwrap();

        let lines: Vec<&str> = text.lines().collect();
        let dim = Style::new().dimmed();
        assert!(
            lines[1].starts_with(&format!("  {}", dim.paint("ID"))),
            "{text}"
        );
        assert!(lines[2].starts_with("  55  paused"), "{text}");
    }

    #[test]
    fn the_list_drops_control_characters_from_every_text_cell() {
        let group_name = "re\u{1b}[2Jviews";
        let labelled = run(
            60,
            group_name,
            RunStatus::Running,
            "pr\u{1b}[31m:812",
            Some("a\u{1b}[2Jb"),
            (Some(utc(15, 13, 5, 40)), None),
        );
        let prompted = RunRecord {
            label: None,
            prompt: Some("fix\u{1b}[1m it\nsecond line".to_string()),
            ..run(61, group_name, RunStatus::Queued, "", None, (None, None))
        };
        let snapshot = RunsSnapshot {
            groups: vec![group(group_name, GroupStatus::Running, 2)],
            runs: vec![labelled, prompted],
        };
        let report = list_report(&snapshot, None, false);

        assert_eq!(
            list_text(run_list(&report), &now(), false, None).unwrap(),
            "\
re[2Jviews  running · parallel 2 · 1 running, 1 queued
  ID  STATUS   TASK        AGENT   STARTED   TIME
  60  running  pr[31m:812  a[2Jb   13:05:40  0m43s
  61  queued   fix[1m it   (none)  -         -"
        );
    }

    #[test]
    fn a_worker_run_lists_its_requester_and_task_under_a_labelled_group() {
        let snapshot = RunsSnapshot {
            groups: vec![
                group("triage", GroupStatus::Running, 5),
                group("work-ab12cd34", GroupStatus::Running, 2),
            ],
            runs: vec![
                run(
                    55,
                    "triage",
                    RunStatus::Paused,
                    "triage bug 4821",
                    Some("triage"),
                    (Some(utc(15, 12, 58, 2)), None),
                ),
                worker_run(70, "alice", "task-7"),
            ],
        };
        let report = list_report(&snapshot, None, false);

        assert_eq!(
            list_text(run_list(&report), &now(), false, None).unwrap(),
            "\
triage  running · parallel 5 · 1 paused
  ID  STATUS   TASK                          AGENT   STARTED   TIME
  55  paused   triage bug 4821               triage  12:58:02  8m21s

work-ab12cd34 (alice)  running · parallel 2 · 1 running
  ID  STATUS   TASK                          AGENT   STARTED   TIME
  70  running  worker · alice · task task-7  (none)  13:05:40  0m43s"
        );
    }

    #[test]
    fn a_group_keeps_its_requester_when_its_worker_runs_are_hidden() {
        let mut runs = vec![RunRecord {
            status: RunStatus::Success,
            ended_at: Some(utc(13, 9, 0, 0)),
            ..worker_run(70, "alice", "task-7")
        }];
        runs.extend((71..76).map(|id| RunRecord {
            ended_at: Some(utc(14, 9, 0, 0)),
            ..record(id, "work-ab12cd34", RunStatus::Success)
        }));
        let snapshot = RunsSnapshot {
            groups: vec![group("work-ab12cd34", GroupStatus::Running, 2)],
            runs,
        };
        let report = list_report(&snapshot, None, false);

        let text = list_text(run_list(&report), &now(), false, None).unwrap();

        assert_eq!(listed_ids(&report), vec![75, 74, 73, 72, 71]);
        assert!(
            text.starts_with("work-ab12cd34 (alice)  running · parallel 2 · 6 finished\n"),
            "{text}"
        );
    }

    #[test]
    fn a_worker_run_drops_control_characters_from_its_requester_and_task() {
        let snapshot = RunsSnapshot {
            groups: vec![group("work-ab12cd34", GroupStatus::Running, 2)],
            runs: vec![worker_run(
                70,
                "al\u{1b}[31mice\u{7}\r\n\u{202E}",
                "task\u{1b}[2J-7\u{7}",
            )],
        };
        let report = list_report(&snapshot, None, false);
        let text = list_text(run_list(&report), &now(), false, None).unwrap();
        let detail = show_report(&snapshot, RunId(70));
        let Some(ReportData::Show(detail)) = &detail.data else {
            panic!("not a run: {detail:?}");
        };
        let shown = show_text(detail, &now());

        assert!(
            text.starts_with("work-ab12cd34 (al[31mice)  running"),
            "{text}"
        );
        assert!(
            text.contains("  70  running  worker · al[31mice · task task[2J-7  "),
            "{text}"
        );
        assert!(
            shown.contains("\n  worker     worker · al[31mice · task task[2J-7\n"),
            "{shown}"
        );
        for output in [&text, &shown] {
            assert!(
                !output.contains(['\u{1b}', '\u{7}', '\r', '\u{202E}']),
                "{output:?}"
            );
        }
    }

    #[test]
    fn the_list_json_holds_the_shown_groups_and_their_run_records() {
        let snapshot = sample();
        let report = list_report(&snapshot, Some("triage"), false);

        let parsed: Value = serde_json::from_str(&report.json().unwrap()).unwrap();

        let record = |id| {
            serde_json::to_value(snapshot.runs.iter().find(|run| run.id.0 == id).unwrap()).unwrap()
        };
        assert_eq!(
            parsed,
            json!({
                "groups": {"triage": {"status": "running", "parallel": 5}},
                "runs": [record(55), record(43)],
            })
        );
        assert_eq!(report.json().unwrap().lines().count(), 1);
    }

    #[test]
    fn show_prints_every_field_and_the_first_prompt_lines() {
        let run = RunRecord {
            argv: vec![
                "-m".to_string(),
                "claude:claude-sonnet-5-5".to_string(),
                "-a".to_string(),
                "pr-reviewer".to_string(),
                failed_run().prompt.unwrap(),
            ],
            ..failed_run()
        };

        assert_eq!(
            show_text(&shown(run), &now()),
            "\
Run 49  failed (exit 1)
  group      reviews
  label      web-app/pr:809#jdoe@a1b2c3d4
  agent      pr-reviewer          model  claude:claude-sonnet-5-5
  cwd        /work
  created    2026-12-13 18:19:58   started  18:20:03   ended  18:32:05   took  12m02s
  after      -                    rerun of  -
  usage      31 turns · 214 tool calls · 1.92M in / 41.3k out tokens · $7.84
  env        GH_TOKEN=cmd:gh auth token · 23 inherited · excluded: ANTHROPIC_API_KEY
  log        /logs/49.log
  command    coyote -m claude:claude-sonnet-5-5 -a pr-reviewer <prompt>
  prompt
    Mode: REVIEW
    PR: https://github.com/acme/web-app/pull/809
    Head SHA: a1b2c3d4
    (2 more lines; --json has the full prompt)"
        );
    }

    #[test]
    fn show_marks_missing_fields_and_strips_control_characters() {
        let run = RunRecord {
            label: Some("evil\u{1b}]0;title\u{7}".to_string()),
            prompt: Some("one\u{1b}[2J line".to_string()),
            argv: vec!["--macro".to_string(), "x\u{1b}y".to_string()],
            after: vec![RunId(3), RunId(4)],
            rerun_of: Some(RunId(2)),
            ..record(7, "default", RunStatus::Queued)
        };

        assert_eq!(
            show_text(&shown(run), &now()),
            "\
Run 7  queued
  group      default
  label      evil]0;title
  agent      -                    model  -
  cwd        /work
  created    2026-12-13 18:00:00   started  -   ended  -   took  -
  after      3, 4                 rerun of  2
  usage      -
  env        0 inherited
  log        /logs/7.log
  command    coyote --macro xy
  prompt
    one[2J line"
        );
    }

    #[test]
    fn show_marks_a_worker_run_and_never_prints_its_prompt() {
        let run = RunRecord {
            prompt: Some("peer task text".to_string()),
            ..worker_run(70, "alice", "task-7")
        };

        assert_eq!(
            show_text(&shown(run), &now()),
            "\
Run 70  running
  group      work-ab12cd34
  label      work:dev 7f3a9c01
  worker     worker · alice · task task-7
  agent      -                    model  -
  cwd        /work
  created    2026-12-13 18:00:00   started  Dec 15 13:05   ended  -   took  0m43s
  after      -                    rerun of  -
  usage      -
  env        0 inherited
  log        /logs/70.log
  command    coyote --worker-run=launch --worker-task task-7"
        );
    }

    #[test]
    fn a_worker_run_json_leaves_the_tag_out() {
        let snapshot = RunsSnapshot {
            groups: vec![group("work-ab12cd34", GroupStatus::Running, 2)],
            runs: vec![worker_run(70, "alice", "task-7")],
        };

        let json = show_report(&snapshot, RunId(70)).json().unwrap();

        assert!(!json.contains("alice"), "{json}");
        assert!(!json.contains("\"worker\""), "{json}");
    }

    #[test]
    fn show_ends_with_the_last_log_lines_stripped() {
        let dir = TempDir::new("runs-show-log");
        let log = dir.path.join("49.log");
        let lines: Vec<String> = (1..=8).map(|n| format!("line {n}")).collect();
        fs::write(
            &log,
            format!("{}\nerror: \u{1b}[31mgh\u{1b}[0m 502\n", lines.join("\n")),
        )
        .unwrap();
        let snapshot = RunsSnapshot {
            groups: vec![group("reviews", GroupStatus::Running, 3)],
            runs: vec![RunRecord {
                log_path: log,
                ..failed_run()
            }],
        };

        let report = show_report(&snapshot, RunId(49));

        let Some(ReportData::Show(detail)) = &report.data else {
            panic!("not a run: {report:?}");
        };
        assert!(
            show_text(detail, &now()).ends_with(
                "\n  last lines of log\n    line 5\n    line 6\n    line 7\n    line 8\n    error: [31mgh[0m 502"
            ),
            "{}",
            show_text(detail, &now())
        );
    }

    #[test]
    fn a_long_log_is_read_from_its_end() {
        let dir = TempDir::new("runs-show-long-log");
        let log = dir.path.join("1.log");
        let filler = "x".repeat(LOG_TAIL_BYTES as usize);
        fs::write(&log, format!("{filler}\nlast\n")).unwrap();

        assert_eq!(log_tail(&log), vec!["last".to_string()]);
        assert!(log_tail(&dir.path.join("missing.log")).is_empty());
    }

    #[test]
    fn a_missing_run_names_the_runs_that_exist() {
        let report = show_report(&sample(), RunId(99));

        assert_eq!(report.exit_code(), 1);
        assert_eq!(report.outcomes[0].kind, OutcomeKind::NotFound);
        assert_eq!(
            report.outcomes[0].message,
            "no run 99 (runs 43-55 exist; removed runs are gone for good)"
        );
        assert_eq!(report.json(), None);
    }

    #[test]
    fn show_json_is_the_run_record() {
        let report = show_report(&sample(), RunId(49));

        assert_eq!(
            report.json().unwrap(),
            serde_json::to_string(&sample().runs[6]).unwrap()
        );
    }

    #[test]
    fn token_counts_keep_three_significant_digits() {
        assert_eq!(tokens_text(812), "812");
        assert_eq!(tokens_text(1_234), "1.23k");
        assert_eq!(tokens_text(41_300), "41.3k");
        assert_eq!(tokens_text(412_000), "412k");
        assert_eq!(tokens_text(1_920_000), "1.92M");
    }

    #[test]
    fn token_counts_round_into_the_next_unit_at_the_boundaries() {
        assert_eq!(tokens_text(9_999), "10.0k");
        assert_eq!(tokens_text(99_999), "100k");
        assert_eq!(tokens_text(999_999), "1.00M");
        assert_eq!(tokens_text(9_999_999), "10.0M");
        assert_eq!(tokens_text(1_500_000_000), "1500M");
    }
}
