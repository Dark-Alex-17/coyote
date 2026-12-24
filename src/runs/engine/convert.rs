//! The engine's state in Coyote's run vocabulary.

use crate::runs::model::{GroupStatus, RunGroup, RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::runs::records::{self, RunMeta};
use chrono::Utc;
use log::warn;
use pueue_lib::log::get_log_path;
use pueue_lib::{State, Task, TaskResult, TaskStatus};

/// The task env variable holding the run id. A task without it was not
/// submitted by Coyote and is left out.
pub(super) const RUN_ID_ENV: &str = "COYOTE_RUN_ID";

pub(super) fn snapshot(state: &State, paths: &RunsPaths) -> RunsSnapshot {
    let groups = state
        .groups
        .iter()
        .map(|(name, group)| RunGroup {
            name: name.clone(),
            status: match group.status {
                pueue_lib::GroupStatus::Running => GroupStatus::Running,
                // A group being reset starts nothing until its runs are
                // killed and removed.
                pueue_lib::GroupStatus::Paused | pueue_lib::GroupStatus::Reset => {
                    GroupStatus::Paused
                }
            },
            parallel: group.parallel_tasks,
        })
        .collect();
    let mut runs: Vec<RunRecord> = state
        .tasks
        .values()
        .filter_map(|task| Some(record(state, task, run_id(task)?, paths)))
        .collect();
    runs.sort_by_key(|run| run.id);
    RunsSnapshot { groups, runs }
}

fn run_id(task: &Task) -> Option<RunId> {
    task.envs.get(RUN_ID_ENV)?.parse().ok().map(RunId)
}

fn record(state: &State, task: &Task, id: RunId, paths: &RunsPaths) -> RunRecord {
    let meta = match records::read_meta(paths, id) {
        Ok(Some(meta)) => meta,
        Ok(None) => meta_from_task(task),
        Err(error) => {
            warn!("Run {id} shows without its meta: {error:#}");
            meta_from_task(task)
        }
    };
    let usage = records::read_usage(paths, id).unwrap_or_else(|error| {
        warn!("Run {id} shows without its usage: {error:#}");
        None
    });
    let dependency_pending = task.dependencies.iter().any(|dependency| {
        state
            .tasks
            .get(dependency)
            .is_some_and(|dependency| !dependency.is_done())
    });
    let killed = task.is_done() && records::is_killed(paths, id);
    let (status, exit_code) = run_status(&task.status, killed, dependency_pending);
    let (started_at, ended_at) = task.start_and_end();
    // A worker run's prompt is a peer's task text: no runs surface may show it.
    let prompt = if meta.worker.is_some() {
        None
    } else {
        meta.prompt
    };
    RunRecord {
        id,
        group: task.group.clone(),
        label: meta.label,
        status,
        exit_code,
        agent: meta.agent,
        model: meta.model,
        cwd: meta.cwd,
        prompt,
        argv: meta.argv,
        env: meta.env,
        after: meta.after,
        rerun_of: meta.rerun_of,
        priority: meta.priority,
        created_at: task.created_at.with_timezone(&Utc),
        started_at: started_at.map(|at| at.with_timezone(&Utc)),
        ended_at: ended_at.map(|at| at.with_timezone(&Utc)),
        usage,
        log_path: get_log_path(task.id, &paths.engine_dir()),
        worker: meta.worker,
    }
}

/// What the engine itself knows, for a run whose meta is missing or
/// unreadable.
fn meta_from_task(task: &Task) -> RunMeta {
    RunMeta {
        cwd: task.path.clone(),
        label: task.label.clone(),
        priority: task.priority,
        ..RunMeta::default()
    }
}

/// `killed` is whether the run carries the kill marker, which turns the
/// exit code of a run killed through its wrapper into `killed`.
fn run_status(
    status: &TaskStatus,
    killed: bool,
    dependency_pending: bool,
) -> (RunStatus, Option<i32>) {
    match status {
        TaskStatus::Locked { previous_status } => {
            run_status(previous_status, killed, dependency_pending)
        }
        TaskStatus::Queued { .. } if dependency_pending => (RunStatus::Waiting, None),
        TaskStatus::Queued { .. } => (RunStatus::Queued, None),
        TaskStatus::Stashed {
            enqueue_at: Some(_),
        } => (RunStatus::Waiting, None),
        TaskStatus::Stashed { enqueue_at: None } => (RunStatus::Stashed, None),
        TaskStatus::Running { .. } => (RunStatus::Running, None),
        TaskStatus::Paused { .. } => (RunStatus::Paused, None),
        TaskStatus::Done { result, .. } => match result {
            TaskResult::Success => (RunStatus::Success, Some(0)),
            TaskResult::Failed(_) if killed => (RunStatus::Killed, None),
            TaskResult::Failed(code) => (RunStatus::Failed, Some(*code)),
            TaskResult::Killed => (RunStatus::Killed, None),
            TaskResult::FailedToSpawn(_) | TaskResult::Errored => (RunStatus::SpawnFailed, None),
            TaskResult::DependencyFailed => (RunStatus::DependencyFailed, None),
        },
    }
}

/// Whether a run holds work a daemon shutdown would drop: anything unfinished
/// except a plain stash, which waits for an explicit start.
pub(super) fn is_active(status: &TaskStatus) -> bool {
    let (status, _) = run_status(status, false, false);
    !status.is_finished() && status != RunStatus::Stashed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::model::{RunEnv, RunUsage};
    use crate::runs::records::WorkerRunTag;
    use crate::runs::submit::EnvBase;
    use chrono::{DateTime, Duration, Local, TimeZone};
    use pueue_lib::Group;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn at(hour: u32, minute: u32, second: u32) -> DateTime<Local> {
        Utc.with_ymd_and_hms(2026, 12, 13, hour, minute, second)
            .unwrap()
            .with_timezone(&Local)
            + Duration::milliseconds(250)
    }

    fn done(result: TaskResult) -> TaskStatus {
        TaskStatus::Done {
            enqueued_at: at(18, 19, 58),
            start: at(18, 20, 3),
            end: at(18, 32, 5),
            result,
        }
    }

    fn task(id: usize, envs: &[(&str, &str)], status: TaskStatus) -> Task {
        let mut task = Task::new(
            "coyote --runs-exec".to_string(),
            PathBuf::from("/from-engine"),
            envs.iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect::<HashMap<_, _>>(),
            "reviews".to_string(),
            status,
            Vec::new(),
            0,
            Some("engine label".to_string()),
        );
        task.id = id;
        task.created_at = at(18, 19, 58);
        task
    }

    fn state(tasks: Vec<Task>) -> State {
        State {
            tasks: tasks.into_iter().map(|task| (task.id, task)).collect(),
            groups: [(
                "reviews".to_string(),
                Group {
                    status: pueue_lib::GroupStatus::Running,
                    parallel_tasks: 3,
                },
            )]
            .into(),
        }
    }

    #[test]
    fn every_engine_status_maps_to_a_run_status_and_exit_code() {
        let queued = TaskStatus::Queued {
            enqueued_at: at(18, 0, 0),
        };
        let stashed = TaskStatus::Stashed { enqueue_at: None };
        let delayed = TaskStatus::Stashed {
            enqueue_at: Some(at(19, 0, 0)),
        };
        let running = TaskStatus::Running {
            enqueued_at: at(18, 0, 0),
            start: at(18, 1, 0),
        };
        let paused = TaskStatus::Paused {
            enqueued_at: at(18, 0, 0),
            start: at(18, 1, 0),
        };
        let locked = |previous: &TaskStatus| TaskStatus::Locked {
            previous_status: Box::new(previous.clone()),
        };
        // (engine status, dependency pending, status without the kill
        // marker, status with it)
        type Mapped = (RunStatus, Option<i32>);
        let cases: Vec<(TaskStatus, bool, Mapped, Mapped)> = vec![
            (
                queued.clone(),
                false,
                (RunStatus::Queued, None),
                (RunStatus::Queued, None),
            ),
            (
                queued.clone(),
                true,
                (RunStatus::Waiting, None),
                (RunStatus::Waiting, None),
            ),
            (
                stashed.clone(),
                false,
                (RunStatus::Stashed, None),
                (RunStatus::Stashed, None),
            ),
            (
                delayed.clone(),
                false,
                (RunStatus::Waiting, None),
                (RunStatus::Waiting, None),
            ),
            (
                running.clone(),
                false,
                (RunStatus::Running, None),
                (RunStatus::Running, None),
            ),
            (
                paused.clone(),
                false,
                (RunStatus::Paused, None),
                (RunStatus::Paused, None),
            ),
            (
                locked(&queued),
                false,
                (RunStatus::Queued, None),
                (RunStatus::Queued, None),
            ),
            (
                locked(&queued),
                true,
                (RunStatus::Waiting, None),
                (RunStatus::Waiting, None),
            ),
            (
                locked(&stashed),
                false,
                (RunStatus::Stashed, None),
                (RunStatus::Stashed, None),
            ),
            (
                locked(&delayed),
                false,
                (RunStatus::Waiting, None),
                (RunStatus::Waiting, None),
            ),
            (
                done(TaskResult::Success),
                false,
                (RunStatus::Success, Some(0)),
                (RunStatus::Success, Some(0)),
            ),
            (
                done(TaskResult::Failed(1)),
                false,
                (RunStatus::Failed, Some(1)),
                (RunStatus::Killed, None),
            ),
            (
                done(TaskResult::Failed(143)),
                false,
                (RunStatus::Failed, Some(143)),
                (RunStatus::Killed, None),
            ),
            (
                done(TaskResult::Killed),
                false,
                (RunStatus::Killed, None),
                (RunStatus::Killed, None),
            ),
            (
                done(TaskResult::FailedToSpawn("no such file".to_string())),
                false,
                (RunStatus::SpawnFailed, None),
                (RunStatus::SpawnFailed, None),
            ),
            (
                done(TaskResult::Errored),
                false,
                (RunStatus::SpawnFailed, None),
                (RunStatus::SpawnFailed, None),
            ),
            (
                done(TaskResult::DependencyFailed),
                false,
                (RunStatus::DependencyFailed, None),
                (RunStatus::DependencyFailed, None),
            ),
        ];
        for (status, dependency_pending, unmarked, marked) in cases {
            assert_eq!(
                run_status(&status, false, dependency_pending),
                unmarked,
                "{status:?} without the kill marker"
            );
            assert_eq!(
                run_status(&status, true, dependency_pending),
                marked,
                "{status:?} with the kill marker"
            );
        }
    }

    #[test]
    fn every_unfinished_run_but_a_plain_stash_is_active() {
        let queued = TaskStatus::Queued {
            enqueued_at: at(18, 0, 0),
        };
        let stashed = TaskStatus::Stashed { enqueue_at: None };
        let delayed = TaskStatus::Stashed {
            enqueue_at: Some(at(19, 0, 0)),
        };
        let running = TaskStatus::Running {
            enqueued_at: at(18, 0, 0),
            start: at(18, 1, 0),
        };
        let paused = TaskStatus::Paused {
            enqueued_at: at(18, 0, 0),
            start: at(18, 1, 0),
        };
        let locked = |previous: &TaskStatus| TaskStatus::Locked {
            previous_status: Box::new(previous.clone()),
        };
        let cases = [
            (queued.clone(), true),
            (delayed.clone(), true),
            (running, true),
            (paused, true),
            (locked(&queued), true),
            (locked(&delayed), true),
            (stashed.clone(), false),
            (locked(&stashed), false),
            (done(TaskResult::Success), false),
            (done(TaskResult::Failed(1)), false),
            (done(TaskResult::Killed), false),
            (
                done(TaskResult::FailedToSpawn("no such file".to_string())),
                false,
            ),
            (done(TaskResult::Errored), false),
            (done(TaskResult::DependencyFailed), false),
        ];
        for (status, active) in cases {
            assert_eq!(is_active(&status), active, "{status:?}");
        }
    }

    #[test]
    fn the_snapshot_reads_the_kill_marker_and_pending_dependencies() {
        let dir = TempDir::new("runs-convert-status");
        let paths = RunsPaths::under(&dir.path);
        records::mark_killed(&paths, RunId(1)).unwrap();
        let mut waiting = task(
            3,
            &[(RUN_ID_ENV, "3")],
            TaskStatus::Queued {
                enqueued_at: at(18, 0, 0),
            },
        );
        waiting.dependencies = vec![1];
        let mut queued = task(
            4,
            &[(RUN_ID_ENV, "4")],
            TaskStatus::Queued {
                enqueued_at: at(18, 0, 0),
            },
        );
        queued.dependencies = vec![0, 99];
        let state = state(vec![
            task(0, &[(RUN_ID_ENV, "1")], done(TaskResult::Failed(143))),
            task(
                1,
                &[(RUN_ID_ENV, "2")],
                TaskStatus::Stashed { enqueue_at: None },
            ),
            waiting,
            queued,
        ]);

        let statuses: Vec<(u64, RunStatus)> = snapshot(&state, &paths)
            .runs
            .iter()
            .map(|run| (run.id.0, run.status))
            .collect();

        assert_eq!(
            statuses,
            vec![
                (1, RunStatus::Killed),
                (2, RunStatus::Stashed),
                (3, RunStatus::Waiting),
                (4, RunStatus::Queued),
            ]
        );
    }

    #[test]
    fn the_record_json_has_every_contract_key_in_order_and_no_env_value() {
        let dir = TempDir::new("runs-convert-json");
        let paths = RunsPaths::under(&dir.path);
        let id = RunId(49);
        records::write_meta(
            &paths,
            id,
            &RunMeta {
                agent: Some("pr-reviewer".to_string()),
                model: Some("claude:claude-sonnet".to_string()),
                prompt: Some("Mode: REVIEW\nPR: 809".to_string()),
                argv: vec![
                    "-a".to_string(),
                    "pr-reviewer".to_string(),
                    "Mode: REVIEW\nPR: 809".to_string(),
                ],
                cwd: PathBuf::from("/work/web-app"),
                label: Some("web-app/pr:809".to_string()),
                after: vec![RunId(47), RunId(48)],
                rerun_of: Some(RunId(40)),
                priority: 2,
                env: RunEnv {
                    inherited: 23,
                    excluded: vec!["ANTHROPIC_API_KEY".to_string()],
                    deferred: vec!["GH_TOKEN=cmd:gh auth token --user <account>".to_string()],
                    literal_names: Vec::new(),
                },
                env_base: EnvBase::Submitter,
                submitter_pid: 4242,
                worker: None,
            },
        )
        .unwrap();
        records::write_usage(
            &paths,
            id,
            &RunUsage {
                turns: 31,
                tool_calls: 214,
                input_tokens: Some(1_920_000),
                output_tokens: Some(41_300),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: Some(0),
                cost_usd: Some(7.84),
            },
        )
        .unwrap();
        let state = state(vec![task(
            12,
            &[
                (RUN_ID_ENV, "49"),
                ("HOME", "/home/secret-home-value"),
                ("GH_TOKEN", "ghp_secret-token-value"),
            ],
            done(TaskResult::Failed(1)),
        )]);

        let snapshot = snapshot(&state, &paths);
        let json = serde_json::to_string(&snapshot.runs[0]).unwrap();

        let log_path = paths.engine_dir().join("task_logs").join("12.log");
        let expected = serde_json::json!({
            "id": 49,
            "group": "reviews",
            "label": "web-app/pr:809",
            "status": "failed",
            "exit_code": 1,
            "agent": "pr-reviewer",
            "model": "claude:claude-sonnet",
            "cwd": "/work/web-app",
            "prompt": "Mode: REVIEW\nPR: 809",
            "argv": ["-a", "pr-reviewer", "Mode: REVIEW\nPR: 809"],
            "env": {
                "inherited": 23,
                "excluded": ["ANTHROPIC_API_KEY"],
                "deferred": ["GH_TOKEN=cmd:gh auth token --user <account>"],
            },
            "after": [47, 48],
            "rerun_of": 40,
            "priority": 2,
            "created_at": "2026-12-13T18:19:58Z",
            "started_at": "2026-12-13T18:20:03Z",
            "ended_at": "2026-12-13T18:32:05Z",
            "usage": {
                "turns": 31,
                "tool_calls": 214,
                "input_tokens": 1_920_000,
                "output_tokens": 41_300,
                "cache_read_input_tokens": null,
                "cache_creation_input_tokens": 0,
                "cost_usd": 7.84,
            },
            "log_path": log_path,
        });
        // serde_json keeps insertion order here, so the strings compare
        // key order too.
        assert_eq!(json, expected.to_string());
        assert!(!json.contains("secret-home-value"), "{json}");
        assert!(!json.contains("secret-token-value"), "{json}");
    }

    #[test]
    fn a_worker_run_record_never_carries_its_prompt() {
        let dir = TempDir::new("runs-convert-worker");
        let paths = RunsPaths::under(&dir.path);
        let id = RunId(50);
        let tag = WorkerRunTag {
            task: "task-7".to_string(),
            requester_label: "alice".to_string(),
        };
        records::write_meta(
            &paths,
            id,
            &RunMeta {
                prompt: Some("peer task text".to_string()),
                worker: Some(tag.clone()),
                ..RunMeta::default()
            },
        )
        .unwrap();
        let state = state(vec![task(
            0,
            &[(RUN_ID_ENV, "50")],
            TaskStatus::Stashed { enqueue_at: None },
        )]);

        let snapshot = snapshot(&state, &paths);
        let json = serde_json::to_string(&snapshot.runs[0]).unwrap();

        assert_eq!(snapshot.runs[0].prompt, None);
        assert_eq!(snapshot.runs[0].worker, Some(tag));
        assert!(!json.contains("peer task text"), "{json}");
    }

    #[test]
    fn a_run_without_meta_or_usage_shows_the_engine_fields_and_nulls() {
        let dir = TempDir::new("runs-convert-bare");
        let paths = RunsPaths::under(&dir.path);
        let state = state(vec![task(
            0,
            &[(RUN_ID_ENV, "5")],
            TaskStatus::Stashed { enqueue_at: None },
        )]);

        let snapshot = snapshot(&state, &paths);
        let json: serde_json::Value = serde_json::to_value(&snapshot.runs[0]).unwrap();

        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "group",
                "label",
                "status",
                "exit_code",
                "agent",
                "model",
                "cwd",
                "prompt",
                "argv",
                "env",
                "after",
                "rerun_of",
                "priority",
                "created_at",
                "started_at",
                "ended_at",
                "usage",
                "log_path",
            ]
        );
        assert_eq!(json["label"], "engine label");
        assert_eq!(json["cwd"], "/from-engine");
        for key in [
            "exit_code",
            "agent",
            "model",
            "prompt",
            "rerun_of",
            "started_at",
            "ended_at",
            "usage",
        ] {
            assert!(json[key].is_null(), "{key}: {json}");
        }
        assert_eq!(
            json["env"],
            serde_json::json!({"inherited": 0, "excluded": [], "deferred": []})
        );
    }

    #[test]
    fn a_task_without_a_run_id_is_left_out() {
        let dir = TempDir::new("runs-convert-foreign");
        let paths = RunsPaths::under(&dir.path);
        let state = state(vec![
            task(0, &[], TaskStatus::Stashed { enqueue_at: None }),
            task(
                1,
                &[(RUN_ID_ENV, "not a number")],
                TaskStatus::Stashed { enqueue_at: None },
            ),
            task(
                2,
                &[(RUN_ID_ENV, "8")],
                TaskStatus::Stashed { enqueue_at: None },
            ),
        ]);

        let snapshot = snapshot(&state, &paths);

        let ids: Vec<RunId> = snapshot.runs.iter().map(|run| run.id).collect();
        assert_eq!(ids, vec![RunId(8)]);
        assert_eq!(
            snapshot.groups,
            vec![RunGroup {
                name: "reviews".to_string(),
                status: GroupStatus::Running,
                parallel: 3,
            }]
        );
    }
}
