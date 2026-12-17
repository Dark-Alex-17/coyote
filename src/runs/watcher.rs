//! Runs inside the daemon process only: watches the runs for changes and
//! fires the `run.*` hooks.

use super::model::{GroupStatus, RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::config::{AppConfig, Config, paths};
use crate::hooks::{self, HookEvent, HooksMap};
use anyhow::Result;
use chrono::{Local, Utc};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Failed looks in a row before one is logged. The daemon starts serving a
/// moment after the watcher starts, so the first few are expected.
const QUIET_FAILURES: u32 = 3;

/// Where the watcher reads the runs and resumes groups: the daemon.
pub(crate) trait RunsSource {
    fn snapshot(&mut self) -> impl Future<Output = Result<RunsSnapshot>> + Send;
    fn resume_group(&mut self, name: &str) -> impl Future<Output = Result<()>> + Send;
}

/// One step one run took, as its `run.*` hook sees it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunEvent {
    pub(crate) hook: HookEvent,
    /// The status the run reached with this step.
    pub(crate) status: RunStatus,
    /// `None` for a run not seen before.
    pub(crate) previous: Option<RunStatus>,
    pub(crate) run: RunRecord,
}

/// What happened between two looks at the runs: one event per step each
/// run took, in the order it took them, and the runs in id order.
pub(crate) fn run_events(prev: &RunsSnapshot, next: &RunsSnapshot) -> Vec<RunEvent> {
    let before: HashMap<RunId, RunStatus> =
        prev.runs.iter().map(|run| (run.id, run.status)).collect();
    let present: HashSet<RunId> = next.runs.iter().map(|run| run.id).collect();
    let mut events: Vec<RunEvent> = next
        .runs
        .iter()
        .flat_map(|run| run_steps(before.get(&run.id).copied(), run))
        .collect();
    events.extend(
        prev.runs
            .iter()
            .filter(|run| !present.contains(&run.id))
            .map(|run| RunEvent {
                hook: HookEvent::RunRemoved,
                status: run.status,
                previous: Some(run.status),
                run: run.clone(),
            }),
    );
    events.sort_by_key(|event| event.run.id);
    events
}

fn run_steps(from: Option<RunStatus>, run: &RunRecord) -> Vec<RunEvent> {
    let mut previous = from;
    steps(from, run)
        .into_iter()
        .map(|(hook, status)| {
            let event = RunEvent {
                hook,
                status,
                previous,
                run: run.clone(),
            };
            previous = Some(status);
            event
        })
        .collect()
}

/// The hooks a run fires going from `from` to its current status, each with
/// the status that step reached. A run that went through several statuses
/// since the last look fires the steps in between too.
fn steps(from: Option<RunStatus>, run: &RunRecord) -> Vec<(HookEvent, RunStatus)> {
    use RunStatus::{
        DependencyFailed, Failed, Killed, Paused, Queued, Running, SpawnFailed, Stashed, Success,
        Waiting,
    };
    let to = run.status;
    let was_finished = from.is_some_and(RunStatus::is_finished);
    // A finished run that turns into another finished status (a kill marker
    // read after the exit code) has already fired its last hook.
    if from == Some(to) || (was_finished && to.is_finished()) {
        return Vec::new();
    }
    let arrived = from.is_none() || was_finished;
    let was_pending = arrived || matches!(from, Some(Queued | Waiting | Stashed));
    let mut steps = Vec::new();
    match to {
        Stashed => steps.push((HookEvent::RunStashed, Stashed)),
        Queued | Waiting if arrived || from == Some(Stashed) => {
            steps.push((HookEvent::RunQueued, to));
        }
        Queued | Waiting => {}
        Running | Paused | Success | Failed | Killed | SpawnFailed | DependencyFailed => {
            if arrived {
                steps.push((HookEvent::RunQueued, Queued));
            }
        }
    }
    let ran = match to {
        Running | Paused | Success | Failed => true,
        Killed => run.started_at.is_some(),
        Queued | Waiting | Stashed | SpawnFailed | DependencyFailed => false,
    };
    if was_pending && ran {
        steps.push((HookEvent::RunStarted, Running));
    }
    match (from, to) {
        (_, Paused) => steps.push((HookEvent::RunPaused, Paused)),
        (Some(Paused), Running | Success | Failed) => steps.push((HookEvent::RunResumed, Running)),
        _ => {}
    }
    match to {
        Success => steps.push((HookEvent::RunCompleted, to)),
        Failed | SpawnFailed | DependencyFailed => steps.push((HookEvent::RunFailed, to)),
        Killed => steps.push((HookEvent::RunInterrupted, to)),
        Queued | Waiting | Stashed | Running | Paused => {}
    }
    steps
}

/// The groups the daemon's restart paused: running before it, paused after.
/// Groups paused before it stay paused.
fn groups_to_resume<'a>(before: &RunsSnapshot, after: &'a RunsSnapshot) -> Vec<&'a str> {
    after
        .groups
        .iter()
        .filter(|group| group.status == GroupStatus::Paused)
        .filter(|group| {
            before
                .groups
                .iter()
                .any(|was| was.name == group.name && was.status == GroupStatus::Running)
        })
        .map(|group| group.name.as_str())
        .collect()
}

/// Appends one timestamped line to the daemon log. A line that cannot be
/// written has nowhere else to go, so the error is dropped.
pub(crate) fn log_line(log: &mut File, message: &str) {
    let _ = writeln!(
        log,
        "{} {message}",
        Local::now().format("%Y-%m-%d %H:%M:%S")
    );
}

/// Polls the daemon and fires a `run.*` hook for every step a run takes.
pub(crate) struct Watcher {
    /// The last look. Before the first, the runs as the previous daemon
    /// left them, or `None` when they could not be read.
    prev: Option<RunsSnapshot>,
    first_look: bool,
    /// Groups the restart paused whose resume failed, retried on each look
    /// while they stay paused.
    unresumed: Vec<String>,
    hooks: HookConfig,
    /// Shared with the tasks of the hooks it fires, which report their
    /// failures here.
    log: Arc<Mutex<File>>,
}

impl Watcher {
    pub(crate) fn new(before_restart: Option<RunsSnapshot>, log: File) -> Self {
        Self {
            prev: before_restart,
            first_look: true,
            unresumed: Vec::new(),
            hooks: HookConfig::new(paths::config_file()),
            log: Arc::new(Mutex::new(log)),
        }
    }

    /// Never returns: the daemon ends the process when it stops.
    pub(crate) async fn run(mut self, mut source: impl RunsSource + Send) {
        let mut failures: u32 = 0;
        loop {
            match source.snapshot().await {
                Ok(next) => {
                    failures = 0;
                    self.look(&mut source, next).await;
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    if failures == QUIET_FAILURES {
                        self.note(&format!("Cannot read the runs: {error:#}"));
                    }
                }
            }
            tokio::time::sleep(backoff(failures)).await;
        }
    }

    async fn look(&mut self, source: &mut impl RunsSource, next: RunsSnapshot) {
        let restart = std::mem::replace(&mut self.first_look, false);
        self.retry_resumes(source, &next).await;
        if let Some(prev) = self.prev.take() {
            if restart {
                self.resume_groups(source, &prev, &next).await;
            }
            if let Some(error) = self.hooks.refresh() {
                self.note(&error);
            }
            for event in run_events(&prev, &next) {
                if restart && event.hook == HookEvent::RunInterrupted {
                    self.note_restart(&event.run);
                }
                self.fire(&event);
            }
        }
        self.prev = Some(next);
    }

    async fn resume_groups(
        &mut self,
        source: &mut impl RunsSource,
        before: &RunsSnapshot,
        after: &RunsSnapshot,
    ) {
        for name in groups_to_resume(before, after) {
            if let Err(error) = source.resume_group(name).await {
                self.note(&format!(
                    "Could not resume the group '{name}' after the restart: {error:#}"
                ));
                self.unresumed.push(name.to_string());
            }
        }
    }

    /// A retry that fails again stays quiet: the first failure is already in
    /// the log, and a look comes every poll.
    async fn retry_resumes(&mut self, source: &mut impl RunsSource, latest: &RunsSnapshot) {
        let mut unresumed = Vec::new();
        for name in std::mem::take(&mut self.unresumed) {
            let paused = latest
                .groups
                .iter()
                .any(|group| group.name == name && group.status == GroupStatus::Paused);
            if !paused {
                continue;
            }
            match source.resume_group(&name).await {
                Ok(()) => self.note(&format!("Resumed the group '{name}' after the restart")),
                Err(_) => unresumed.push(name),
            }
        }
        self.unresumed = unresumed;
    }

    /// Ends the run's log with the reason it stopped, in the run's own
    /// line format.
    fn note_restart(&mut self, run: &RunRecord) {
        let line = format!(
            "{}interrupted by daemon restart\n",
            Local::now().format("%H:%M:%S ")
        );
        let appended = OpenOptions::new()
            .append(true)
            .open(&run.log_path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = appended {
            self.note(&format!(
                "Could not note the restart in the log of run {} '{}': {error}",
                run.id,
                run.log_path.display()
            ));
        }
    }

    fn fire(&mut self, event: &RunEvent) {
        let payload = match serde_json::to_string(&event.run) {
            Ok(payload) => payload,
            Err(error) => {
                self.note(&format!(
                    "Skipped {} for run {}: {error}",
                    event.hook.as_str(),
                    event.run.id
                ));
                return;
            }
        };
        let log = Arc::clone(&self.log);
        let hook = event.hook.as_str();
        let run = event.run.id;
        let on_failure = Arc::new(move |failure: String| {
            write_line(&log, &format!("{hook} for run {run}: {failure}"));
        });
        hooks::fire_run_hook(
            event.hook,
            &self.hooks.hooks,
            &run_env(event),
            payload,
            on_failure,
        );
    }

    fn note(&self, message: &str) {
        write_line(&self.log, message);
    }
}

fn write_line(log: &Mutex<File>, message: &str) {
    log_line(
        &mut log.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        message,
    );
}

fn backoff(failures: u32) -> Duration {
    POLL_INTERVAL
        .saturating_mul(2u32.saturating_pow(failures))
        .min(MAX_BACKOFF)
}

/// The run variables of a `run.*` hook. Each is always set, empty when the
/// run has no value for it.
fn run_env(event: &RunEvent) -> Vec<(&'static str, String)> {
    let run = &event.run;
    let duration_ms = run
        .started_at
        .map(|start| (run.ended_at.unwrap_or_else(Utc::now) - start).num_milliseconds());
    vec![
        ("COYOTE_RUN_ID", run.id.to_string()),
        ("COYOTE_RUN_GROUP", run.group.clone()),
        ("COYOTE_RUN_LABEL", run.label.clone().unwrap_or_default()),
        ("COYOTE_RUN_STATUS", event.status.as_str().to_string()),
        (
            "COYOTE_RUN_PREVIOUS_STATUS",
            event
                .previous
                .map(RunStatus::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        (
            "COYOTE_RUN_EXIT_CODE",
            run.exit_code
                .map(|code| code.to_string())
                .unwrap_or_default(),
        ),
        ("COYOTE_RUN_AGENT", run.agent.clone().unwrap_or_default()),
        ("COYOTE_RUN_LOG_PATH", run.log_path.display().to_string()),
        (
            "COYOTE_RUN_DURATION_MS",
            duration_ms.map(|ms| ms.to_string()).unwrap_or_default(),
        ),
    ]
}

/// The global `hooks:` map from `config.yaml`, read again whenever the
/// file's modification time changes.
struct HookConfig {
    file: PathBuf,
    read_at: Option<SystemTime>,
    hooks: HooksMap,
}

impl HookConfig {
    fn new(file: PathBuf) -> Self {
        Self {
            file,
            read_at: None,
            hooks: HooksMap::default(),
        }
    }

    /// Returns the line to log when the changed file cannot be loaded; the
    /// hooks loaded before stay in force. A file that is missing for a
    /// moment, as while an editor replaces it, changes nothing.
    fn refresh(&mut self) -> Option<String> {
        let modified = std::fs::metadata(&self.file)
            .and_then(|metadata| metadata.modified())
            .ok()?;
        if self.read_at == Some(modified) {
            return None;
        }
        self.read_at = Some(modified);
        match load_hooks(&self.file) {
            Ok(hooks) => {
                self.hooks = hooks;
                None
            }
            Err(error) => Some(format!("Kept the previous run hooks: {error:#}")),
        }
    }
}

fn load_hooks(file: &Path) -> Result<HooksMap> {
    let (config, _) = Config::load_from_file(file)?;
    Ok(AppConfig::from_config_lenient(config)?.hooks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_sink;
    use crate::mesh::test_support::TempDir;
    use crate::runs::model::RunGroup;
    use crate::runs::model::test_support::record;
    use crate::testing::TestConfigDirGuard;
    use chrono::TimeZone;
    use serial_test::serial;
    use std::sync::{Arc, Mutex};

    fn snapshot(runs: Vec<RunRecord>) -> RunsSnapshot {
        RunsSnapshot {
            groups: Vec::new(),
            runs,
        }
    }

    fn run(id: u64, status: RunStatus) -> RunRecord {
        let started = matches!(
            status,
            RunStatus::Running
                | RunStatus::Paused
                | RunStatus::Success
                | RunStatus::Failed
                | RunStatus::Killed
        );
        RunRecord {
            started_at: started.then(|| Utc.with_ymd_and_hms(2026, 12, 13, 18, 1, 0).unwrap()),
            ..record(id, "default", status)
        }
    }

    fn hooks_between(from: Option<RunStatus>, to: RunStatus) -> Vec<(HookEvent, RunStatus)> {
        let prev = snapshot(from.map(|status| run(1, status)).into_iter().collect());
        run_events(&prev, &snapshot(vec![run(1, to)]))
            .into_iter()
            .map(|event| (event.hook, event.status))
            .collect()
    }

    #[test]
    fn a_run_that_started_and_succeeded_between_looks_fires_started_then_completed() {
        let events = run_events(
            &snapshot(vec![run(1, RunStatus::Queued)]),
            &snapshot(vec![run(1, RunStatus::Success)]),
        );

        let steps: Vec<_> = events
            .iter()
            .map(|event| (event.hook, event.previous, event.status))
            .collect();
        assert_eq!(
            steps,
            [
                (
                    HookEvent::RunStarted,
                    Some(RunStatus::Queued),
                    RunStatus::Running
                ),
                (
                    HookEvent::RunCompleted,
                    Some(RunStatus::Running),
                    RunStatus::Success
                ),
            ]
        );
        assert!(
            events
                .iter()
                .all(|event| event.run == run(1, RunStatus::Success))
        );
    }

    #[test]
    fn a_new_run_already_running_fires_queued_then_started() {
        assert_eq!(
            hooks_between(None, RunStatus::Running),
            [
                (HookEvent::RunQueued, RunStatus::Queued),
                (HookEvent::RunStarted, RunStatus::Running),
            ]
        );
        assert_eq!(
            hooks_between(None, RunStatus::Queued),
            [(HookEvent::RunQueued, RunStatus::Queued)]
        );
        assert_eq!(
            hooks_between(None, RunStatus::Waiting),
            [(HookEvent::RunQueued, RunStatus::Waiting)]
        );
    }

    #[test]
    fn a_run_gone_from_the_snapshot_fires_removed_with_its_last_record() {
        let gone = run(2, RunStatus::Success);

        let events = run_events(
            &snapshot(vec![run(1, RunStatus::Queued), gone.clone()]),
            &snapshot(vec![run(1, RunStatus::Queued)]),
        );

        assert_eq!(
            events,
            [RunEvent {
                hook: HookEvent::RunRemoved,
                status: RunStatus::Success,
                previous: Some(RunStatus::Success),
                run: gone,
            }]
        );
    }

    #[test]
    fn a_killed_run_fires_interrupted() {
        assert_eq!(
            hooks_between(Some(RunStatus::Running), RunStatus::Killed),
            [(HookEvent::RunInterrupted, RunStatus::Killed)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Paused), RunStatus::Killed),
            [(HookEvent::RunInterrupted, RunStatus::Killed)]
        );
    }

    #[test]
    fn every_kind_of_failure_fires_failed() {
        assert_eq!(
            hooks_between(Some(RunStatus::Running), RunStatus::Failed),
            [(HookEvent::RunFailed, RunStatus::Failed)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Queued), RunStatus::SpawnFailed),
            [(HookEvent::RunFailed, RunStatus::SpawnFailed)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Waiting), RunStatus::DependencyFailed),
            [(HookEvent::RunFailed, RunStatus::DependencyFailed)]
        );
    }

    #[test]
    fn pausing_and_resuming_fire_paused_and_resumed() {
        assert_eq!(
            hooks_between(Some(RunStatus::Running), RunStatus::Paused),
            [(HookEvent::RunPaused, RunStatus::Paused)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Paused), RunStatus::Running),
            [(HookEvent::RunResumed, RunStatus::Running)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Paused), RunStatus::Success),
            [
                (HookEvent::RunResumed, RunStatus::Running),
                (HookEvent::RunCompleted, RunStatus::Success),
            ]
        );
    }

    #[test]
    fn stashing_and_enqueueing_fire_stashed_and_queued() {
        assert_eq!(
            hooks_between(None, RunStatus::Stashed),
            [(HookEvent::RunStashed, RunStatus::Stashed)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Queued), RunStatus::Stashed),
            [(HookEvent::RunStashed, RunStatus::Stashed)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Stashed), RunStatus::Queued),
            [(HookEvent::RunQueued, RunStatus::Queued)]
        );
        assert_eq!(
            hooks_between(Some(RunStatus::Stashed), RunStatus::Running),
            [(HookEvent::RunStarted, RunStatus::Running)]
        );
    }

    #[test]
    fn an_unchanged_run_fires_nothing() {
        assert!(hooks_between(Some(RunStatus::Running), RunStatus::Running).is_empty());
        assert!(hooks_between(Some(RunStatus::Queued), RunStatus::Waiting).is_empty());
        assert!(hooks_between(Some(RunStatus::Failed), RunStatus::Killed).is_empty());
    }

    #[test]
    fn events_come_in_run_id_order() {
        let events = run_events(
            &snapshot(vec![run(1, RunStatus::Queued), run(3, RunStatus::Running)]),
            &snapshot(vec![run(2, RunStatus::Stashed), run(3, RunStatus::Success)]),
        );

        let order: Vec<(u64, HookEvent)> = events
            .iter()
            .map(|event| (event.run.id.0, event.hook))
            .collect();
        assert_eq!(
            order,
            [
                (1, HookEvent::RunRemoved),
                (2, HookEvent::RunStashed),
                (3, HookEvent::RunCompleted),
            ]
        );
    }

    #[test]
    fn the_backoff_grows_from_the_poll_interval_up_to_its_cap() {
        assert_eq!(backoff(0), Duration::from_millis(500));
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(4));
        assert_eq!(backoff(4), Duration::from_secs(5));
        assert_eq!(backoff(u32::MAX), Duration::from_secs(5));
    }

    #[derive(Default)]
    struct RecordedResumes {
        groups: Arc<Mutex<Vec<String>>>,
    }

    impl RunsSource for RecordedResumes {
        async fn snapshot(&mut self) -> Result<RunsSnapshot> {
            anyhow::bail!("the test hands the watcher its snapshots")
        }

        async fn resume_group(&mut self, name: &str) -> Result<()> {
            self.groups.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    fn group(name: &str, status: GroupStatus) -> RunGroup {
        RunGroup {
            name: name.to_string(),
            status,
            parallel: 1,
        }
    }

    fn write_config(file: &Path, hooks: &str) {
        std::fs::write(file, format!("hooks:\n{hooks}")).unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn the_first_look_after_a_restart_notes_the_cut_off_runs_and_resumes_their_groups() {
        let _config = TestConfigDirGuard::new("runs-watcher-restart");
        write_config(
            &paths::config_file(),
            "  run.interrupted:\n    - name: restart-probe-w4k\n      command: 'true'\n",
        );
        let _sink = test_sink::install();
        let logs = TempDir::new("runs-watcher-restart-logs");
        let cut_off = RunRecord {
            log_path: logs.path.join("1.log"),
            ..run(1, RunStatus::Running)
        };
        let killed_later = RunRecord {
            log_path: logs.path.join("2.log"),
            ..run(2, RunStatus::Running)
        };
        std::fs::write(&cut_off.log_path, "18:01:00 working\n").unwrap();
        std::fs::write(&killed_later.log_path, "18:01:00 working\n").unwrap();
        let before = RunsSnapshot {
            groups: vec![
                group("default", GroupStatus::Running),
                group("held", GroupStatus::Paused),
                group("idle", GroupStatus::Running),
            ],
            runs: vec![cut_off.clone()],
        };
        let restored = RunsSnapshot {
            groups: vec![
                group("default", GroupStatus::Paused),
                group("held", GroupStatus::Paused),
                group("idle", GroupStatus::Running),
            ],
            runs: vec![
                RunRecord {
                    status: RunStatus::Killed,
                    ..cut_off.clone()
                },
                killed_later.clone(),
            ],
        };
        let mut later = restored.clone();
        later.runs[1].status = RunStatus::Killed;
        let daemon_log = logs.path.join("daemon.log");
        let mut watcher = Watcher::new(Some(before), File::create(&daemon_log).unwrap());
        let mut source = RecordedResumes::default();
        test_sink::drain();

        watcher.look(&mut source, restored).await;
        watcher.look(&mut source, later).await;

        assert_eq!(*source.groups.lock().unwrap(), ["default"]);
        let log = std::fs::read_to_string(&cut_off.log_path).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(
            lines[1].ends_with(" interrupted by daemon restart"),
            "{log}"
        );
        assert_eq!(
            std::fs::read_to_string(&killed_later.log_path).unwrap(),
            "18:01:00 working\n"
        );
        let interrupted: Vec<(String, String, String)> = test_sink::drain()
            .into_iter()
            .filter(|capture| capture.hook_name == "restart-probe-w4k")
            .map(|capture| {
                (
                    capture.envs["COYOTE_RUN_ID"].clone(),
                    capture.envs["COYOTE_RUN_STATUS"].clone(),
                    capture.envs["COYOTE_RUN_PREVIOUS_STATUS"].clone(),
                )
            })
            .collect();
        let expected = |id: &str| (id.to_string(), "killed".to_string(), "running".to_string());
        assert_eq!(interrupted, [expected("1"), expected("2")]);
        assert_eq!(std::fs::read_to_string(&daemon_log).unwrap(), "");
    }

    #[tokio::test]
    #[serial]
    async fn a_failed_resume_after_a_restart_is_retried_while_the_group_stays_paused() {
        struct FailsOnce {
            attempts: Vec<String>,
        }

        impl RunsSource for FailsOnce {
            async fn snapshot(&mut self) -> Result<RunsSnapshot> {
                anyhow::bail!("the test hands the watcher its snapshots")
            }

            async fn resume_group(&mut self, name: &str) -> Result<()> {
                self.attempts.push(name.to_string());
                if self.attempts.len() == 1 {
                    anyhow::bail!("daemon not ready");
                }
                Ok(())
            }
        }

        let _config = TestConfigDirGuard::new("runs-watcher-resume-retry");
        let logs = TempDir::new("runs-watcher-resume-retry-logs");
        let before = RunsSnapshot {
            groups: vec![group("default", GroupStatus::Running)],
            runs: Vec::new(),
        };
        let paused = RunsSnapshot {
            groups: vec![group("default", GroupStatus::Paused)],
            runs: Vec::new(),
        };
        let daemon_log = logs.path.join("daemon.log");
        let mut watcher = Watcher::new(Some(before), File::create(&daemon_log).unwrap());
        let mut source = FailsOnce {
            attempts: Vec::new(),
        };

        watcher.look(&mut source, paused.clone()).await;
        watcher.look(&mut source, paused.clone()).await;
        watcher.look(&mut source, paused).await;

        assert_eq!(source.attempts, ["default", "default"]);
        let log = std::fs::read_to_string(&daemon_log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(
            lines[0].ends_with(
                " Could not resume the group 'default' after the restart: daemon not ready"
            ),
            "{log}"
        );
        assert!(
            lines[1].ends_with(" Resumed the group 'default' after the restart"),
            "{log}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn without_a_state_from_before_the_restart_the_first_look_fires_nothing() {
        let _config = TestConfigDirGuard::new("runs-watcher-no-state");
        write_config(
            &paths::config_file(),
            "  run.queued:\n    - name: no-state-probe-p7c\n      command: 'true'\n",
        );
        let _sink = test_sink::install();
        let logs = TempDir::new("runs-watcher-no-state-logs");
        let mut watcher = Watcher::new(None, File::create(logs.path.join("daemon.log")).unwrap());
        let mut source = RecordedResumes::default();
        test_sink::drain();

        watcher
            .look(&mut source, snapshot(vec![run(1, RunStatus::Queued)]))
            .await;
        watcher
            .look(
                &mut source,
                snapshot(vec![run(1, RunStatus::Queued), run(2, RunStatus::Queued)]),
            )
            .await;

        let queued: Vec<String> = test_sink::drain()
            .into_iter()
            .filter(|capture| capture.hook_name == "no-state-probe-p7c")
            .map(|capture| capture.envs["COYOTE_RUN_ID"].clone())
            .collect();
        assert_eq!(queued, ["2"]);
        assert!(source.groups.lock().unwrap().is_empty());
    }

    #[test]
    #[serial]
    fn the_hooks_reload_when_the_config_changes_and_survive_a_broken_one() {
        let guard = TestConfigDirGuard::new("runs-watcher-reload");
        let file = guard.path.join("config.yaml");
        let set_modified = |seconds: u64| {
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };
        let names = |hooks: &HooksMap| -> Vec<String> {
            hooks
                .values()
                .flatten()
                .map(|hook| hook.name.clone())
                .collect()
        };
        let mut config = HookConfig::new(file.clone());

        assert_eq!(config.refresh(), None);
        assert!(config.hooks.is_empty());

        write_config(
            &file,
            "  run.failed:\n    - name: first\n      command: 'true'\n",
        );
        set_modified(1_000);
        assert_eq!(config.refresh(), None);
        assert_eq!(names(&config.hooks), ["first"]);

        write_config(
            &file,
            "  run.failed:\n    - name: second\n      command: 'true'\n",
        );
        set_modified(1_000);
        assert_eq!(config.refresh(), None);
        assert_eq!(names(&config.hooks), ["first"]);

        set_modified(2_000);
        assert_eq!(config.refresh(), None);
        assert_eq!(names(&config.hooks), ["second"]);

        std::fs::write(&file, "hooks: [unclosed\n").unwrap();
        set_modified(3_000);
        let error = config.refresh().expect("a broken config is reported");
        assert!(
            error.starts_with("Kept the previous run hooks: "),
            "{error}"
        );
        assert_eq!(names(&config.hooks), ["second"]);
        assert_eq!(
            config.refresh(),
            None,
            "the same broken file is reported once"
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_broken_hooks_config_is_written_to_the_daemon_log_once() {
        let _config = TestConfigDirGuard::new("runs-watcher-broken-config");
        std::fs::write(paths::config_file(), "hooks: [unclosed\n").unwrap();
        let logs = TempDir::new("runs-watcher-broken-config-logs");
        let daemon_log = logs.path.join("daemon.log");
        let mut watcher = Watcher::new(
            Some(RunsSnapshot::default()),
            File::create(&daemon_log).unwrap(),
        );
        let mut source = RecordedResumes::default();

        watcher.look(&mut source, RunsSnapshot::default()).await;
        watcher.look(&mut source, RunsSnapshot::default()).await;

        let log = std::fs::read_to_string(&daemon_log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert!(lines[0].contains(" Kept the previous run hooks: "), "{log}");
    }
}
