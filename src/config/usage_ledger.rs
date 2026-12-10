//! A daily, append-only JSONL file of every model call's usage under the cache
//! dir. Every coyote process on the host appends to the same day's file, so
//! spend can be totalled after the rotating log has rolled over.

use super::paths;
use crate::client::TokenUsage;
use chrono::{Local, NaiveDate};
use serde::Serialize;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const RETENTION_DAYS: i64 = 30;

const FILE_DATE_FORMAT: &str = "%Y-%m-%d";

#[derive(Debug, Serialize)]
pub(crate) struct UsageRecord {
    pub ts: String,
    pub pid: u32,
    pub session: Option<String>,
    pub agent: Option<String>,
    pub agent_id: Option<String>,
    pub node: Option<String>,
    pub label: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cost_usd: Option<f64>,
    pub billed_usd: Option<f64>,
}

impl UsageRecord {
    /// A record of one call with no caller context; the caller fills in the
    /// session, agent, node and label it ran under.
    pub(crate) fn new(
        model: &str,
        usage: &TokenUsage,
        cost_usd: Option<f64>,
        billed_usd: Option<f64>,
    ) -> Self {
        Self {
            ts: crate::utils::now(),
            pid: std::process::id(),
            session: None,
            agent: None,
            agent_id: None,
            node: None,
            label: String::new(),
            model: model.to_string(),
            input: usage.input_tokens.unwrap_or(0),
            output: usage.output_tokens.unwrap_or(0),
            cache_read: usage.cache_read_input_tokens.unwrap_or(0),
            cache_write_5m: usage.cache_creation_5m_input_tokens(),
            cache_write_1h: usage.cache_creation_1h_input_tokens.unwrap_or(0),
            cost_usd,
            billed_usd,
        }
    }
}

pub(crate) fn ledger_dir() -> PathBuf {
    paths::cache_dir().join("usage")
}

/// Appends `record` as one line to today's file in `dir`, with owner-only
/// permissions on unix. The first append in a process also prunes files older
/// than the retention window.
pub(crate) fn append(dir: &Path, record: &UsageRecord) -> io::Result<()> {
    static PRUNED: OnceLock<()> = OnceLock::new();
    let today = Local::now().date_naive();
    PRUNED.get_or_init(|| prune(dir, today));

    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut dir_builder = DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    dir_builder.mode(0o700);
    dir_builder.create(dir)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    // One write of the whole line on an O_APPEND handle keeps lines from
    // concurrent processes from interleaving.
    options
        .open(dir.join(file_name(today)))?
        .write_all(line.as_bytes())
}

fn file_name(date: NaiveDate) -> String {
    format!("{}.jsonl", date.format(FILE_DATE_FORMAT))
}

/// Best effort: a file another process already removed, or one that cannot be
/// removed, is left for the next process to retry.
fn prune(dir: &Path, today: NaiveDate) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|stem| NaiveDate::parse_from_str(stem, FILE_DATE_FORMAT).ok())
        else {
            continue;
        };
        if (today - date).num_days() > RETENTION_DAYS {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ScratchDirGuard;
    use serde_json::Value;

    fn record(model: &str, input: u64) -> UsageRecord {
        let usage = TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(7),
            cache_creation_input_tokens: Some(300),
            cache_read_input_tokens: Some(1_600),
            cache_creation_1h_input_tokens: Some(200),
        };
        UsageRecord {
            session: Some("temp".into()),
            agent_id: Some("agent_1".into()),
            label: "reviewer".into(),
            ..UsageRecord::new(model, &usage, Some(0.5), Some(0.25))
        }
    }

    fn read_lines(dir: &Path) -> Vec<Value> {
        let today = Local::now().date_naive();
        fs::read_to_string(dir.join(file_name(today)))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn append_writes_one_parseable_line_per_record() {
        let scratch = ScratchDirGuard::new("usage-ledger-append");
        let dir = scratch.path.join("usage");

        append(&dir, &record("claude:sonnet", 100)).unwrap();
        append(&dir, &record("openai:gpt", 5)).unwrap();

        let lines = read_lines(&dir);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["model"], "claude:sonnet");
        assert_eq!(lines[0]["input"], 100);
        assert_eq!(lines[0]["output"], 7);
        assert_eq!(lines[0]["cache_read"], 1_600);
        assert_eq!(lines[0]["cache_write_5m"], 100);
        assert_eq!(lines[0]["cache_write_1h"], 200);
        assert_eq!(lines[0]["cost_usd"], 0.5);
        assert_eq!(lines[0]["billed_usd"], 0.25);
        assert_eq!(lines[0]["session"], "temp");
        assert_eq!(lines[0]["agent_id"], "agent_1");
        assert_eq!(lines[0]["agent"], Value::Null);
        assert_eq!(lines[0]["node"], Value::Null);
        assert_eq!(lines[0]["label"], "reviewer");
        assert_eq!(lines[0]["pid"], std::process::id());
        assert!(lines[0]["ts"].as_str().is_some_and(|ts| !ts.is_empty()));
        assert_eq!(lines[1]["model"], "openai:gpt");
        assert_eq!(lines[1]["input"], 5);
    }

    #[cfg(unix)]
    #[test]
    fn append_creates_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = ScratchDirGuard::new("usage-ledger-mode");
        let dir = scratch.path.join("usage");

        append(&dir, &record("m", 1)).unwrap();

        let path = dir.join(file_name(Local::now().date_naive()));
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn prune_removes_only_dated_files_past_the_retention_window() {
        let scratch = ScratchDirGuard::new("usage-ledger-prune");
        let dir = &scratch.path;
        let today = NaiveDate::from_ymd_opt(2025, 3, 31).unwrap();
        for name in [
            "2025-02-28.jsonl",
            "2025-03-01.jsonl",
            "2025-03-31.jsonl",
            "notes.txt",
            "2025-01-01.txt",
        ] {
            fs::write(dir.join(name), "").unwrap();
        }

        prune(dir, today);

        let mut left: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "2025-01-01.txt",
                "2025-03-01.jsonl",
                "2025-03-31.jsonl",
                "notes.txt"
            ]
        );
    }
}
