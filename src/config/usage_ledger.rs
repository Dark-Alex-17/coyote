//! A daily, append-only JSONL file of every model call's usage under the cache
//! dir. Every coyote process on the host appends to the same day's file, so
//! spend can be totalled after the rotating log has rolled over.

use super::{AppConfig, paths};
use crate::client::{Model, TokenUsage};
use chrono::{Local, NaiveDate};
use log::{debug, warn};
use serde::Serialize;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

const FILE_DATE_FORMAT: &str = "%Y-%m-%d";

/// Why a model call outside the chat turn was made. The label is the ledger
/// line's `label` and the `.cost` agent row the call is totalled under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsagePurpose {
    Compression,
    Autoname,
    Summarize,
    MeshDigest,
    Embeddings,
    Rerank,
    EntityExtraction,
}

impl UsagePurpose {
    pub(crate) fn label(self) -> &'static str {
        match self {
            UsagePurpose::Compression => "compression",
            UsagePurpose::Autoname => "autoname",
            UsagePurpose::Summarize => "summarize",
            UsagePurpose::MeshDigest => "mesh-digest",
            UsagePurpose::Embeddings => "embeddings",
            UsagePurpose::Rerank => "rerank",
            UsagePurpose::EntityExtraction => "entity-extraction",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UsageTags {
    pub session: Option<String>,
    pub agent: Option<String>,
    pub agent_id: Option<String>,
    pub node: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct UsageRecord {
    pub id: String,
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
    /// Some of the token counts are a local estimate: the provider reported
    /// none for them, as on an interrupted stream.
    pub estimated: bool,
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
            id: uuid::Uuid::new_v4().simple().to_string(),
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
            estimated: false,
        }
    }

    pub(crate) fn tagged(self, tags: &UsageTags) -> Self {
        Self {
            session: tags.session.clone(),
            agent: tags.agent.clone(),
            agent_id: tags.agent_id.clone(),
            node: tags.node.clone(),
            ..self
        }
    }
}

pub(crate) fn ledger_dir() -> PathBuf {
    paths::cache_dir().join("usage")
}

/// Appends `record` to the ledger unless the ledger is off or this is a dry
/// run. A failed append warns once per process, then logs at debug.
pub(crate) fn write(app: &AppConfig, record: &UsageRecord) {
    if !app.usage_ledger || app.dry_run {
        return;
    }
    if let Err(err) = append(&ledger_dir(), record, app.usage_ledger_retention_days) {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if WARNED.swap(true, Ordering::Relaxed) {
            debug!("Failed to append to the usage ledger: {err}");
        } else {
            warn!("Failed to append to the usage ledger: {err}");
        }
    }
}

/// Records a call made with no request context to account it, such as an
/// embeddings batch or a background mesh digest step.
pub(crate) fn record_detached(
    app: &AppConfig,
    tags: &UsageTags,
    purpose: UsagePurpose,
    model: &Model,
    usage: &TokenUsage,
    estimated: bool,
) {
    let record = UsageRecord {
        label: purpose.label().to_string(),
        estimated,
        ..UsageRecord::new(
            &model.id(),
            usage,
            usage.cost_usd(model),
            usage.billed_cost_usd(model),
        )
        .tagged(tags)
    };
    write(app, &record);
}

/// Appends `record` as one line to today's file in `dir`, with owner-only
/// permissions on unix. The first append in a process also prunes files older
/// than `retention_days`; 0 keeps every file.
pub(crate) fn append(dir: &Path, record: &UsageRecord, retention_days: u32) -> io::Result<()> {
    static PRUNED: OnceLock<()> = OnceLock::new();
    let today = Local::now().date_naive();
    PRUNED.get_or_init(|| prune(dir, today, retention_days));

    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut dir_builder = DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    dir_builder.mode(0o700);
    dir_builder.create(dir)?;
    let mut options = OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(dir.join(file_name(today)))?;
    // A process killed mid-write leaves a line with no newline; starting on a
    // fresh line keeps that fragment from swallowing this record.
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            line.insert(0, '\n');
        }
    }
    // One write of the whole line on an O_APPEND handle keeps lines from
    // concurrent processes from interleaving; the seek above does not move
    // where it lands.
    file.write_all(line.as_bytes())
}

fn file_name(date: NaiveDate) -> String {
    format!("{}.jsonl", date.format(FILE_DATE_FORMAT))
}

/// Best effort: a file another process already removed, or one that cannot be
/// removed, is left for the next process to retry. A `retention_days` of 0
/// keeps every file.
fn prune(dir: &Path, today: NaiveDate, retention_days: u32) {
    if retention_days == 0 {
        return;
    }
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
        if (today - date).num_days() > i64::from(retention_days) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ModelData;
    use crate::testing::{CacheDirGuard, ScratchDirGuard};
    use serde_json::Value;
    use serial_test::serial;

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

        append(&dir, &record("claude:sonnet", 100), 30).unwrap();
        append(&dir, &record("openai:gpt", 5), 30).unwrap();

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
        assert_eq!(lines[0]["estimated"], false);
        assert_eq!(lines[1]["model"], "openai:gpt");
        assert_eq!(lines[1]["input"], 5);
    }

    #[test]
    fn each_record_gets_its_own_32_hex_digit_id() {
        let first = record("m", 1);
        let second = record("m", 1);
        for id in [&first.id, &second.id] {
            assert_eq!(id.len(), 32, "{id}");
            assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        }
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn append_starts_a_fresh_line_after_a_torn_one() {
        let scratch = ScratchDirGuard::new("usage-ledger-torn");
        let dir = scratch.path.join("usage");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file_name(Local::now().date_naive()));
        fs::write(&path, "{\"partial\"").unwrap();

        append(&dir, &record("m", 3), 30).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0], "{\"partial\"");
        let parsed: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(parsed["input"], 3);
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn a_tagged_record_carries_the_tags_and_the_purpose_label() {
        let usage = TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            ..Default::default()
        };
        let tags = UsageTags {
            session: Some("s".into()),
            node: Some("n".into()),
            ..Default::default()
        };
        let record = UsageRecord {
            label: UsagePurpose::MeshDigest.label().to_string(),
            estimated: true,
            ..UsageRecord::new("m", &usage, None, None).tagged(&tags)
        };
        assert_eq!(record.label, "mesh-digest");
        assert_eq!(record.session.as_deref(), Some("s"));
        assert_eq!(record.node.as_deref(), Some("n"));
        assert_eq!(record.agent, None);
        assert!(record.estimated);
    }

    #[test]
    fn purpose_labels_are_the_names_the_ledger_and_cost_report_show() {
        let labels = [
            UsagePurpose::Compression,
            UsagePurpose::Autoname,
            UsagePurpose::Summarize,
            UsagePurpose::MeshDigest,
            UsagePurpose::Embeddings,
            UsagePurpose::Rerank,
            UsagePurpose::EntityExtraction,
        ]
        .map(UsagePurpose::label);
        assert_eq!(
            labels,
            [
                "compression",
                "autoname",
                "summarize",
                "mesh-digest",
                "embeddings",
                "rerank",
                "entity-extraction"
            ]
        );
    }

    #[test]
    #[serial]
    fn record_detached_writes_an_estimated_line_under_each_rag_label() {
        let guard = CacheDirGuard::new("usage-ledger-detached");
        let app = AppConfig {
            usage_ledger: true,
            ..AppConfig::default()
        };
        let model = Model::new("openai", "text-embedding-3-small");
        let usage = TokenUsage {
            input_tokens: Some(12),
            ..Default::default()
        };

        for purpose in [
            UsagePurpose::Embeddings,
            UsagePurpose::Rerank,
            UsagePurpose::EntityExtraction,
        ] {
            record_detached(&app, &UsageTags::default(), purpose, &model, &usage, true);
        }

        let lines = read_lines(&guard.root.join("usage"));
        let labels: Vec<&str> = lines
            .iter()
            .map(|line| line["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["embeddings", "rerank", "entity-extraction"]);
        for line in &lines {
            assert_eq!(line["model"], "openai:text-embedding-3-small");
            assert_eq!(line["input"], 12);
            assert_eq!(line["output"], 0);
            assert_eq!(line["estimated"], true);
            assert_eq!(line["session"], Value::Null);
        }
    }

    #[test]
    #[serial]
    fn record_detached_bills_a_priced_model_and_leaves_an_unpriced_one_null() {
        let guard = CacheDirGuard::new("usage-ledger-detached-priced");
        let app = AppConfig {
            usage_ledger: true,
            ..AppConfig::default()
        };
        let mut priced = ModelData::new("priced-embed");
        priced.input_price = Some(0.02);
        let priced = Model::from_config("provider", &[priced]).remove(0);
        let unpriced = Model::new("provider", "unpriced-embed");
        let usage = TokenUsage {
            input_tokens: Some(500_000),
            ..Default::default()
        };

        for model in [&priced, &unpriced] {
            record_detached(
                &app,
                &UsageTags::default(),
                UsagePurpose::Embeddings,
                model,
                &usage,
                false,
            );
        }

        let lines = read_lines(&guard.root.join("usage"));
        assert_eq!(lines.len(), 2, "{lines:?}");
        for field in ["billed_usd", "cost_usd"] {
            let cost = lines[0][field].as_f64().unwrap();
            assert!((cost - 0.01).abs() < 1e-12, "{field}: {cost}");
        }
        assert_eq!(lines[1]["billed_usd"], Value::Null);
        assert_eq!(lines[1]["cost_usd"], Value::Null);
    }

    #[cfg(unix)]
    #[test]
    fn append_creates_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = ScratchDirGuard::new("usage-ledger-mode");
        let dir = scratch.path.join("usage");

        append(&dir, &record("m", 1), 30).unwrap();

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

        prune(dir, today, 30);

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

    fn dated_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn prune_follows_the_configured_retention() {
        let today = NaiveDate::from_ymd_opt(2025, 3, 31).unwrap();
        let names = ["2025-03-20.jsonl", "2025-03-21.jsonl", "2025-03-31.jsonl"];

        let scratch = ScratchDirGuard::new("usage-ledger-retention-10");
        for name in names {
            fs::write(scratch.path.join(name), "").unwrap();
        }
        prune(&scratch.path, today, 10);
        assert_eq!(
            dated_files(&scratch.path),
            ["2025-03-21.jsonl", "2025-03-31.jsonl"]
        );

        let scratch = ScratchDirGuard::new("usage-ledger-retention-0");
        for name in names.into_iter().chain(["2020-01-01.jsonl"]) {
            fs::write(scratch.path.join(name), "").unwrap();
        }
        prune(&scratch.path, today, 0);
        assert_eq!(
            dated_files(&scratch.path),
            [
                "2020-01-01.jsonl",
                "2025-03-20.jsonl",
                "2025-03-21.jsonl",
                "2025-03-31.jsonl"
            ]
        );
    }
}
