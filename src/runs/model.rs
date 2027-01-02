//! Coyote's run vocabulary. Nothing here names the engine underneath.

use crate::runs::records::WorkerRunTag;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;

/// A run's id. Coyote allocates it, it only grows, and it is never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RunId(pub(crate) u64);

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RunStatus {
    Queued,
    /// Held by an unfinished `after` run or a delayed start.
    Waiting,
    Stashed,
    Running,
    Paused,
    Success,
    Failed,
    Killed,
    SpawnFailed,
    DependencyFailed,
}

impl RunStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::Stashed => "stashed",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::SpawnFailed => "spawn-failed",
            Self::DependencyFailed => "dependency-failed",
        }
    }

    pub(crate) fn is_finished(self) -> bool {
        match self {
            Self::Queued | Self::Waiting | Self::Stashed | Self::Running | Self::Paused => false,
            Self::Success
            | Self::Failed
            | Self::Killed
            | Self::SpawnFailed
            | Self::DependencyFailed => true,
        }
    }
}

/// Whether a group starts its queued runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupStatus {
    Running,
    Paused,
}

impl GroupStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunGroup {
    pub(crate) name: String,
    pub(crate) status: GroupStatus,
    pub(crate) parallel: usize,
}

/// A group with its parallel limit and how many of its runs are in each
/// stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupSummary {
    pub(crate) name: String,
    pub(crate) status: GroupStatus,
    pub(crate) parallel: usize,
    /// Started and not finished, paused runs included: they keep their slot.
    pub(crate) running: usize,
    /// Not started yet: queued, waiting or stashed.
    pub(crate) queued: usize,
    pub(crate) finished: usize,
}

/// The environment a run was submitted with, by name and spec only: a
/// value never reaches a record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunEnv {
    /// How many variables the run keeps from the submitter.
    pub(crate) inherited: usize,
    /// Names dropped by `runs.env.exclude`.
    pub(crate) excluded: Vec<String>,
    /// `NAME=cmd:...` and `NAME=vault:...` specs, resolved when the run
    /// starts.
    pub(crate) deferred: Vec<String>,
    /// The names of the `--run-env` values given as is, kept only for a run
    /// that does not inherit the submitter's environment: its wrapper
    /// passes just these names, and the deferred ones, to the run child.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) literal_names: Vec<String>,
}

/// What a finished run child spent, from the same stats `--json` reports.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RunUsage {
    /// Model calls, which `--json` reports as `num_turns`.
    pub(crate) turns: u64,
    pub(crate) tool_calls: u64,
    pub(crate) input_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) cache_read_input_tokens: Option<u64>,
    pub(crate) cache_creation_input_tokens: Option<u64>,
    pub(crate) cost_usd: Option<f64>,
}

/// One run as every surface shows it: `--run-show --json`, each entry of
/// `--list-runs --json`, the submit report and the hook payload. The field
/// order is the JSON key order, which scripts rely on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct RunRecord {
    pub(crate) id: RunId,
    pub(crate) group: String,
    pub(crate) label: Option<String>,
    pub(crate) status: RunStatus,
    /// Set for `success` and `failed` only.
    pub(crate) exit_code: Option<i32>,
    pub(crate) agent: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) prompt: Option<String>,
    pub(crate) argv: Vec<String>,
    pub(crate) env: RunEnv,
    pub(crate) after: Vec<RunId>,
    pub(crate) rerun_of: Option<RunId>,
    pub(crate) priority: i32,
    #[serde(serialize_with = "utc_seconds")]
    pub(crate) created_at: DateTime<Utc>,
    #[serde(serialize_with = "optional_utc_seconds")]
    pub(crate) started_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "optional_utc_seconds")]
    pub(crate) ended_at: Option<DateTime<Utc>>,
    pub(crate) usage: Option<RunUsage>,
    pub(crate) log_path: PathBuf,
    /// Kept out of the JSON so the requester label never reaches hook payloads.
    #[serde(skip)]
    pub(crate) worker: Option<WorkerRunTag>,
}

fn utc_seconds<S: Serializer>(at: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&at.to_rfc3339_opts(SecondsFormat::Secs, true))
}

fn optional_utc_seconds<S: Serializer>(
    at: &Option<DateTime<Utc>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match at {
        Some(at) => utc_seconds(at, serializer),
        None => serializer.serialize_none(),
    }
}

/// Every group in name order and every run in id order.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RunsSnapshot {
    pub(crate) groups: Vec<RunGroup>,
    pub(crate) runs: Vec<RunRecord>,
}

impl RunsSnapshot {
    pub(crate) fn group_summaries(&self) -> Vec<GroupSummary> {
        self.groups
            .iter()
            .map(|group| {
                let mut summary = GroupSummary {
                    name: group.name.clone(),
                    status: group.status,
                    parallel: group.parallel,
                    running: 0,
                    queued: 0,
                    finished: 0,
                };
                for run in self.runs.iter().filter(|run| run.group == group.name) {
                    match run.status {
                        RunStatus::Running | RunStatus::Paused => summary.running += 1,
                        RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => {
                            summary.queued += 1;
                        }
                        RunStatus::Success
                        | RunStatus::Failed
                        | RunStatus::Killed
                        | RunStatus::SpawnFailed
                        | RunStatus::DependencyFailed => summary.finished += 1,
                    }
                }
                summary
            })
            .collect()
    }
}

/// The default view of a run list: `runs` keeps their order.
#[derive(Debug, PartialEq)]
pub(crate) struct FinishedView<'a> {
    pub(crate) runs: Vec<&'a RunRecord>,
    /// Per group, how many finished runs the view leaves out. Groups with
    /// none hidden are absent.
    pub(crate) hidden: BTreeMap<&'a str, usize>,
}

/// Every unfinished run plus the `last_n` most recently ended finished
/// runs of each group.
pub(crate) fn finished_view(runs: &[RunRecord], last_n: usize) -> FinishedView<'_> {
    let mut finished_by_group: BTreeMap<&str, Vec<&RunRecord>> = BTreeMap::new();
    for run in runs.iter().filter(|run| run.status.is_finished()) {
        finished_by_group.entry(&run.group).or_default().push(run);
    }
    let mut shown = HashSet::new();
    let mut hidden = BTreeMap::new();
    for (group, mut finished) in finished_by_group {
        finished.sort_by_key(|run| std::cmp::Reverse((run.ended_at, run.id)));
        if finished.len() > last_n {
            hidden.insert(group, finished.len() - last_n);
        }
        shown.extend(finished.into_iter().take(last_n).map(|run| run.id));
    }
    FinishedView {
        runs: runs
            .iter()
            .filter(|run| !run.status.is_finished() || shown.contains(&run.id))
            .collect(),
        hidden,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use chrono::TimeZone;

    /// A run in `group` with the given status and nothing optional set.
    pub(crate) fn record(id: u64, group: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            id: RunId(id),
            group: group.to_string(),
            label: None,
            status,
            exit_code: None,
            agent: None,
            model: None,
            cwd: PathBuf::from("/work"),
            prompt: None,
            argv: Vec::new(),
            env: RunEnv::default(),
            after: Vec::new(),
            rerun_of: None,
            priority: 0,
            created_at: Utc.with_ymd_and_hms(2026, 12, 13, 18, 0, 0).unwrap(),
            started_at: None,
            ended_at: None,
            usage: None,
            log_path: PathBuf::from(format!("/logs/{id}.log")),
            worker: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::record;
    use super::*;
    use chrono::TimeZone;

    fn finished(id: u64, group: &str, ended_minute: u32) -> RunRecord {
        RunRecord {
            ended_at: Some(
                Utc.with_ymd_and_hms(2026, 12, 13, 19, ended_minute, 0)
                    .unwrap(),
            ),
            ..record(id, group, RunStatus::Success)
        }
    }

    fn ids(view: &FinishedView<'_>) -> Vec<u64> {
        view.runs.iter().map(|run| run.id.0).collect()
    }

    #[test]
    fn statuses_spell_their_json_names() {
        let all = [
            (RunStatus::Queued, "queued", false),
            (RunStatus::Waiting, "waiting", false),
            (RunStatus::Stashed, "stashed", false),
            (RunStatus::Running, "running", false),
            (RunStatus::Paused, "paused", false),
            (RunStatus::Success, "success", true),
            (RunStatus::Failed, "failed", true),
            (RunStatus::Killed, "killed", true),
            (RunStatus::SpawnFailed, "spawn-failed", true),
            (RunStatus::DependencyFailed, "dependency-failed", true),
        ];
        for (status, name, finished) in all {
            assert_eq!(status.as_str(), name);
            assert_eq!(serde_json::to_value(status).unwrap(), name);
            assert_eq!(status.is_finished(), finished, "{name}");
        }
    }

    #[test]
    fn the_finished_view_keeps_unfinished_runs_and_the_newest_finished_per_group() {
        let mut runs: Vec<RunRecord> = (1..=8)
            .map(|id| finished(id, "reviews", id as u32))
            .collect();
        runs.push(record(9, "reviews", RunStatus::Running));
        runs.push(record(10, "reviews", RunStatus::Queued));
        runs.push(finished(11, "triage", 1));
        runs.push(record(12, "triage", RunStatus::Paused));

        let view = finished_view(&runs, 5);

        assert_eq!(ids(&view), vec![4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(view.hidden, BTreeMap::from([("reviews", 3)]));
    }

    #[test]
    fn the_finished_view_ranks_finished_runs_by_when_they_ended() {
        let runs = vec![
            finished(1, "default", 50),
            finished(2, "default", 10),
            finished(3, "default", 30),
        ];

        let view = finished_view(&runs, 2);

        assert_eq!(ids(&view), vec![1, 3]);
        assert_eq!(view.hidden, BTreeMap::from([("default", 1)]));
    }

    #[test]
    fn the_finished_view_hides_nothing_under_the_limit() {
        let runs = vec![
            finished(1, "default", 1),
            record(2, "default", RunStatus::Stashed),
        ];

        let view = finished_view(&runs, 5);

        assert_eq!(ids(&view), vec![1, 2]);
        assert!(view.hidden.is_empty());
    }

    #[test]
    fn group_summaries_count_each_stage() {
        let snapshot = RunsSnapshot {
            groups: vec![
                RunGroup {
                    name: "default".to_string(),
                    status: GroupStatus::Running,
                    parallel: 2,
                },
                RunGroup {
                    name: "empty".to_string(),
                    status: GroupStatus::Paused,
                    parallel: 1,
                },
            ],
            runs: vec![
                record(1, "default", RunStatus::Running),
                record(2, "default", RunStatus::Paused),
                record(3, "default", RunStatus::Queued),
                record(4, "default", RunStatus::Waiting),
                record(5, "default", RunStatus::Stashed),
                record(6, "default", RunStatus::Failed),
            ],
        };

        assert_eq!(
            snapshot.group_summaries(),
            vec![
                GroupSummary {
                    name: "default".to_string(),
                    status: GroupStatus::Running,
                    parallel: 2,
                    running: 2,
                    queued: 3,
                    finished: 1,
                },
                GroupSummary {
                    name: "empty".to_string(),
                    status: GroupStatus::Paused,
                    parallel: 1,
                    running: 0,
                    queued: 0,
                    finished: 0,
                },
            ]
        );
    }
}
