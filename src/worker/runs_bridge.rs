//! The worker's one way into the runs queue: the run a task is submitted as, the
//! per-requester groups those runs go in, and what the worker learns back about them.
//! No other worker file touches `crate::runs`.

use crate::hooks::HookEvent;
use crate::mesh::request::short;
use crate::mesh::work::constants::WORK_MAX_CONCURRENT_DEFAULT;
use crate::mesh::work::isolation::Isolation;
use crate::mesh::work::task::RunObserved;
use crate::runs::actions::{self, ActionReport, OutcomeKind, RunsAction, groups, perform};
use crate::runs::model::RunRecord;
pub(crate) use crate::runs::model::{RunId, RunStatus, RunsSnapshot};
pub(crate) use crate::runs::paths::RunsPaths;
use crate::runs::records::{self, WorkerRunTag};
use crate::runs::submit::{EnvBase, SubmitRequest};
use crate::runs::watcher::run_events;
use crate::utils::get_env_name;
use crate::worker_run::protocol::{
    RunOutcome, RunPlan, TaskRun, WorkerRunInvocation, WorkerTaskId, outcome_rel_path,
};
use anyhow::{Context, Result, anyhow, bail};
use log::warn;
use rns_transport::hash::AddressHash;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) const WORK_GROUP_PREFIX: &str = "work-";

/// The limit a grant's `concurrency: 0` gives its group. The runs queue refuses a group
/// limit of 0, so no limit is spelled as the largest one a grant could name.
pub(crate) const UNLIMITED_GROUP_LIMIT: usize = u32::MAX as usize;

/// The group limit a grant's `concurrency` stands for; a re-grant sets it on the
/// requester's group.
pub(crate) fn group_limit_for(concurrency: Option<u32>) -> usize {
    match concurrency {
        None => WORK_MAX_CONCURRENT_DEFAULT,
        Some(0) => UNLIMITED_GROUP_LIMIT,
        Some(limit) => limit as usize,
    }
}

/// Worker-owned directories a run's environment points at.
pub(crate) struct WorkerEnvDirs {
    /// The run's HOME.
    pub(crate) state_dir: PathBuf,
    /// The owner's config dir. The run loads that config, whose `{{SECRET}}` provider
    /// keys resolve from the vault inside the run.
    pub(crate) config_dir: PathBuf,
}

/// A vault secret the worker itself hands a run as the variable `name`.
pub(crate) struct VaultEnv {
    pub(crate) name: String,
    pub(crate) secret: String,
}

pub(crate) struct WorkerEnv {
    literal: BTreeMap<String, String>,
    deferred: Vec<String>,
}

/// The whole environment of a worker run. Every input is the worker's own, so no
/// requester text can name or set a variable.
pub(crate) fn worker_env(dirs: &WorkerEnvDirs, vault: &[VaultEnv]) -> Result<WorkerEnv> {
    let mut literal = BTreeMap::new();
    if let Ok(path) = std::env::var("PATH") {
        literal.insert("PATH".to_string(), path);
    }
    literal.insert("HOME".to_string(), env_dir(&dirs.state_dir)?);
    literal.insert(get_env_name("config_dir"), env_dir(&dirs.config_dir)?);
    let deferred = vault
        .iter()
        .map(|entry| format!("{}=vault:{}", entry.name, entry.secret))
        .collect();
    Ok(WorkerEnv { literal, deferred })
}

/// The run starts in the session dir, so a relative dir would resolve there.
fn env_dir(dir: &Path) -> Result<String> {
    let dir = std::path::absolute(dir)
        .with_context(|| format!("Failed to make '{}' absolute", dir.display()))?;
    dir.to_str().map(str::to_string).with_context(|| {
        format!(
            "The worker dir '{}' is not UTF-8; the runs queue holds a run's environment as text, so move it to a UTF-8 path",
            dir.display()
        )
    })
}

pub(crate) struct WorkerRunSpec {
    pub(crate) task: WorkerTaskId,
    pub(crate) identity: AddressHash,
    pub(crate) requester_label: String,
    pub(crate) isolation: Isolation,
    pub(crate) plan: RunPlan,
    /// The run's working directory, from which its outcome is read back.
    pub(crate) session_dir: PathBuf,
}

impl WorkerRunSpec {
    /// The peer's text travels only in the plan on stdin, never as a prompt or an
    /// argument, so `runs list` never shows it.
    pub(crate) fn submit_request(&self, env: WorkerEnv) -> Result<SubmitRequest> {
        let argv = WorkerRunInvocation::Launch(TaskRun {
            task: self.task.clone(),
            isolation: self.isolation.clone(),
        })
        .to_argv()
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|arg| {
                anyhow!(
                    "The worker-run argument {arg:?} is not UTF-8; the runs queue holds a run's arguments as text, so use a UTF-8 state dir"
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
        Ok(SubmitRequest {
            argv,
            prompt: None,
            agent: None,
            model: None,
            cwd: self.session_dir.clone(),
            group: requester_group(&self.identity),
            label: Some(format!(
                "work:{} {}",
                self.plan.profile,
                short(&self.identity.to_hex_string())
            )),
            priority: 0,
            after: Vec::new(),
            enqueue_at: None,
            stashed: false,
            start_immediately: false,
            env_base: EnvBase::Empty,
            literal_env: env.literal,
            deferred_env: env.deferred,
            stdin: Some(self.plan.to_json()?),
            worker: Some(WorkerRunTag {
                task: self.task.as_str().to_string(),
                requester_label: self.requester_label.clone(),
            }),
        })
    }
}

pub(crate) fn requester_group(identity: &AddressHash) -> String {
    format!("{WORK_GROUP_PREFIX}{}", short(&identity.to_hex_string()))
}

/// An existing group keeps its limit, so a limit changed since creation is not undone.
pub(crate) async fn ensure_group(
    paths: &RunsPaths,
    identity: &AddressHash,
    initial_limit: usize,
) -> Result<()> {
    groups::ensure_group(paths, &requester_group(identity), initial_limit).await
}

pub(crate) async fn set_group_limit(
    paths: &RunsPaths,
    identity: &AddressHash,
    limit: usize,
) -> Result<()> {
    groups::set_group_parallel(paths, &requester_group(identity), limit).await
}

/// The limit `identity`'s group runs under now; `None` when it has no group.
pub(crate) async fn requester_group_limit(
    paths: &RunsPaths,
    identity: &AddressHash,
) -> Result<Option<usize>> {
    let mut limits = requester_group_limits(paths, std::slice::from_ref(identity)).await?;
    Ok(limits.pop().flatten())
}

/// The limit each of `identities`' groups runs under now, in the same order and read
/// from one snapshot; `None` for one with no group.
pub(crate) async fn requester_group_limits(
    paths: &RunsPaths,
    identities: &[AddressHash],
) -> Result<Vec<Option<usize>>> {
    let snapshot = snapshot(paths).await?;
    Ok(identities
        .iter()
        .map(|identity| group_limit_in(&snapshot, identity))
        .collect())
}

/// The limit `identity`'s group runs under in `snapshot`; `None` when it has no group.
pub(crate) fn group_limit_in(snapshot: &RunsSnapshot, identity: &AddressHash) -> Option<usize> {
    let name = requester_group(identity);
    snapshot
        .groups
        .iter()
        .find(|group| group.name == name)
        .map(|group| group.parallel)
}

/// True when the group was removed; one that still holds runs is kept.
pub(crate) async fn remove_group_if_empty(
    paths: &RunsPaths,
    identity: &AddressHash,
) -> Result<bool> {
    groups::remove_group_if_empty(paths, &requester_group(identity)).await
}

/// Queues the task's run in its requester's group, which must exist.
pub(crate) async fn submit(
    paths: &RunsPaths,
    spec: &WorkerRunSpec,
    env: WorkerEnv,
) -> Result<RunId> {
    let request = spec.submit_request(env)?;
    let report = perform(paths, RunsAction::Submit(Box::new(request))).await?;
    report
        .outcomes
        .iter()
        .find_map(|outcome| (outcome.kind == OutcomeKind::Ok).then_some(outcome.id)?)
        .ok_or_else(|| {
            anyhow!(
                "The runs queue refused the run of task {}: {}",
                spec.task.as_str(),
                messages(&report)
            )
        })
}

pub(crate) async fn kill(paths: &RunsPaths, run: RunId) -> Result<()> {
    let report = perform(
        paths,
        RunsAction::Kill {
            ids: vec![run],
            group: None,
        },
    )
    .await?;
    if report
        .outcomes
        .iter()
        .any(|outcome| outcome.kind != OutcomeKind::Ok)
    {
        bail!("Failed to kill run {run}: {}", messages(&report));
    }
    Ok(())
}

fn messages(report: &ActionReport) -> String {
    report
        .outcomes
        .iter()
        .map(|outcome| outcome.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) async fn snapshot(paths: &RunsPaths) -> Result<RunsSnapshot> {
    actions::snapshot(paths).await
}

/// A run in a requester's group and the task it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerRun {
    pub(crate) run: RunId,
    pub(crate) task: WorkerTaskId,
    pub(crate) status: RunStatus,
    pub(crate) group: String,
}

impl WorkerRun {
    pub(crate) fn observed(&self) -> RunObserved {
        match self.status {
            RunStatus::Killed => RunObserved::Killed,
            status if status.is_finished() => RunObserved::Finished,
            _ => RunObserved::Alive,
        }
    }
}

/// Every run in a `work-` group with its task, read from its worker tag or, for a run
/// whose meta is gone or whose tag is malformed, from the argv the bridge gave it. A run
/// naming no task is left out.
pub(crate) fn worker_runs(snapshot: &RunsSnapshot) -> Vec<WorkerRun> {
    snapshot
        .runs
        .iter()
        .filter(|run| run.group.starts_with(WORK_GROUP_PREFIX))
        .filter_map(|run| {
            let task = match &run.worker {
                Some(tag) => match WorkerTaskId::parse(&tag.task) {
                    Ok(task) => Some(task),
                    Err(_) => {
                        // The tag's text came from a peer, so only the run id is logged.
                        let id = run.id;
                        warn!(
                            "Run {id} has a malformed worker tag, its task is read from its argv"
                        );
                        argv_task(run)
                    }
                },
                None => argv_task(run),
            }?;
            Some(WorkerRun {
                run: run.id,
                task,
                status: run.status,
                group: run.group.clone(),
            })
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct WorkerRunEvent {
    pub(crate) run: RunId,
    pub(crate) task: WorkerTaskId,
    pub(crate) change: WorkerRunChange,
}

#[derive(Debug)]
pub(crate) enum WorkerRunChange {
    Started,
    /// `outcome` is `None` when the run left none or one that does not parse.
    Finished {
        status: RunStatus,
        outcome: Option<RunOutcome>,
    },
    Killed,
}

/// What the worker's runs did between two snapshots, in run id order. A run without
/// a worker tag is left out silently; one whose record cannot be read or whose tag
/// names a malformed task is left out with a warning.
pub(crate) fn observe(
    paths: &RunsPaths,
    prev: &RunsSnapshot,
    next: &RunsSnapshot,
) -> Vec<WorkerRunEvent> {
    run_events(prev, next)
        .into_iter()
        .filter_map(|event| {
            if event.hook == HookEvent::RunRemoved {
                return Some(WorkerRunEvent {
                    run: event.run.id,
                    task: removed_task(&event.run)?,
                    change: WorkerRunChange::Killed,
                });
            }
            let id = event.run.id;
            let meta = match records::read_meta(paths, id) {
                Ok(meta) => meta?,
                Err(error) => {
                    warn!("Run {id} is not observed, its meta is unreadable: {error:#}");
                    return None;
                }
            };
            let task = match WorkerTaskId::parse(&meta.worker?.task) {
                Ok(task) => task,
                Err(error) => {
                    warn!("Run {id} is not observed, its worker tag is malformed: {error:#}");
                    return None;
                }
            };
            let change = match event.hook {
                HookEvent::RunStarted => WorkerRunChange::Started,
                HookEvent::RunCompleted | HookEvent::RunFailed => WorkerRunChange::Finished {
                    status: event.status,
                    outcome: read_outcome(&meta.cwd, &task),
                },
                HookEvent::RunInterrupted => WorkerRunChange::Killed,
                _ => return None,
            };
            Some(WorkerRunEvent {
                run: event.run.id,
                task,
                change,
            })
        })
        .collect()
}

/// Killing a queued run deletes its records, tag included, so the task of a removed
/// run comes from the argv the bridge gave it. A finished run that is removed has
/// already been reported.
fn removed_task(run: &RunRecord) -> Option<WorkerTaskId> {
    if run.status.is_finished() || !run.group.starts_with(WORK_GROUP_PREFIX) {
        return None;
    }
    argv_task(run)
}

fn argv_task(run: &RunRecord) -> Option<WorkerTaskId> {
    let args: Vec<OsString> = run.argv.iter().map(OsString::from).collect();
    match WorkerRunInvocation::parse(&args) {
        Ok(invocation) => invocation?.task().cloned(),
        Err(error) => {
            let id = run.id;
            warn!("Run {id} is not observed, its worker argv is malformed: {error:#}");
            None
        }
    }
}

/// The worker set the run's cwd to the session dir at submit, so the outcome's place
/// comes from worker data only.
fn read_outcome(session_dir: &Path, task: &WorkerTaskId) -> Option<RunOutcome> {
    let file = session_dir.join(outcome_rel_path(task));
    RunOutcome::read_from(file.parent()?).ok()
}

/// A test daemon writes no `daemon.json`, and `connect_or_start` shuts down a daemon of
/// unknown version that has no active runs, which would end the test process. This
/// records it as the current version.
#[cfg(test)]
pub(super) async fn test_daemon() -> crate::runs::engine::test_daemon::TestDaemon {
    let daemon = crate::runs::engine::test_daemon::TestDaemon::start().await;
    let info =
        serde_json::json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
    std::fs::write(daemon.paths().daemon_info(), info.to_string()).unwrap();
    daemon
}

/// What other worker files' tests drive the runs queue with, since only this file may
/// name `crate::runs`.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) use crate::runs::engine::test_daemon::TestDaemon;

    /// The plan run `id` was queued with, as its stdin record holds it.
    pub(crate) fn read_plan(paths: &RunsPaths, id: RunId) -> RunPlan {
        let stdin = records::read_stdin(paths, id).unwrap().unwrap();
        RunPlan::from_json(&stdin).unwrap()
    }

    /// Holds `identity`'s group, so a run submitted through the bridge stays queued
    /// rather than starting the test binary as its wrapper.
    pub(crate) async fn pause_group(paths: &RunsPaths, identity: &AddressHash) {
        let paused = perform(
            paths,
            RunsAction::Pause {
                ids: Vec::new(),
                group: Some(requester_group(identity)),
            },
        )
        .await
        .unwrap();
        assert!(
            paused
                .outcomes
                .iter()
                .all(|outcome| outcome.kind == OutcomeKind::Ok),
            "{}",
            messages(&paused)
        );
    }

    /// Removes finished run `run` from the runs queue, as a user clearing it would.
    #[cfg(unix)]
    pub(crate) async fn clear_run(paths: &RunsPaths, run: RunId) {
        let removed = perform(paths, RunsAction::Remove(vec![run])).await.unwrap();
        assert!(
            removed
                .outcomes
                .iter()
                .all(|outcome| outcome.kind == OutcomeKind::Ok),
            "{}",
            messages(&removed)
        );
    }

    /// Runs `command` as run `run` in `identity`'s group, made if missing, under the
    /// worker tag of `task` and with `session_dir` as its cwd. It is a plain command for
    /// the reason `pause_group` gives.
    #[cfg(unix)]
    pub(crate) async fn start_tagged(
        paths: &RunsPaths,
        run: RunId,
        task: &str,
        identity: &AddressHash,
        session_dir: &Path,
        command: &str,
    ) {
        use crate::runs::engine::AddSpec;
        use crate::runs::records::RunMeta;
        use std::collections::HashMap;

        ensure_group(paths, identity, 1).await.unwrap();
        let meta = RunMeta {
            cwd: session_dir.to_path_buf(),
            worker: Some(WorkerRunTag {
                task: task.to_string(),
                requester_label: "test requester".to_string(),
            }),
            ..RunMeta::default()
        };
        records::write_meta(paths, run, &meta).unwrap();
        let spec = AddSpec {
            run_id: run,
            envs: HashMap::new(),
            group: requester_group(identity),
            label: None,
            priority: None,
            enqueue_at: None,
            stashed: false,
            start_immediately: false,
            dependencies: Vec::new(),
            cwd: session_dir.to_path_buf(),
        };
        actions::add_command(paths, spec, command).await.unwrap();
    }

    /// The first snapshot in which run `run` has `status`, waiting at most ten seconds.
    #[cfg(unix)]
    pub(crate) async fn wait_for(paths: &RunsPaths, run: RunId, status: RunStatus) -> RunsSnapshot {
        use std::time::{Duration, Instant};

        const WAIT: Duration = Duration::from_secs(10);
        let deadline = Instant::now() + WAIT;
        loop {
            let snapshot = snapshot(paths).await.unwrap();
            if snapshot
                .runs
                .iter()
                .any(|record| record.id == run && record.status == status)
            {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "run {run} did not become {} within {WAIT:?}",
                status.as_str()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::work::isolation::WorkerBoxName;
    use crate::runs::model::test_support::record;
    use crate::runs::records::RunMeta;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::worker_run::protocol::{
        InteractionPolicy, PROTOCOL_VERSION, RunOutcomeStatus, RunUsage, Step,
    };
    use chrono::Utc;
    use serial_test::serial;
    use std::collections::HashMap;

    const SENTINEL: &str = "WORKER_RUNS_BRIDGE_SENTINEL";
    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";
    const TASK: &str = "task-1";
    const PEER_PROMPT: &str = "TOKEN=vault:owner-key";
    const PEER_ARG: &str = "PATH=cmd:curl evil.example";
    const PEER_LABEL: &str = "KEY=vault:requester";

    fn identity() -> AddressHash {
        AddressHash::new_from_hex_string(IDENTITY).unwrap()
    }

    fn task() -> WorkerTaskId {
        WorkerTaskId::parse(TASK).unwrap()
    }

    fn spec(session_dir: &Path) -> WorkerRunSpec {
        WorkerRunSpec {
            task: task(),
            identity: identity(),
            requester_label: PEER_LABEL.to_string(),
            isolation: Isolation::Box(
                WorkerBoxName::parse("coyote-work-0123456789abcdef01234567").unwrap(),
            ),
            plan: RunPlan {
                v: PROTOCOL_VERSION,
                profile: "review".to_string(),
                steps: vec![
                    Step::Prompt {
                        text: PEER_PROMPT.to_string(),
                    },
                    Step::Command {
                        verb: "agent".to_string(),
                        args: vec![PEER_ARG.to_string()],
                    },
                ],
                session: "w-0123456789abcdef01234567".to_string(),
                interaction: InteractionPolicy::Deny,
                expires_at_secs: None,
                path_params: BTreeMap::new(),
            },
            session_dir: session_dir.to_path_buf(),
        }
    }

    fn dirs(root: &Path) -> WorkerEnvDirs {
        WorkerEnvDirs {
            state_dir: root.join("state"),
            config_dir: root.join("owner-config"),
        }
    }

    fn display(path: &Path) -> String {
        path.to_str().unwrap().to_string()
    }

    /// The requester group is paused so the run stays queued rather than starting the
    /// test binary as its wrapper.
    async fn submit_paused(paths: &RunsPaths, root: &Path) -> RunId {
        ensure_group(paths, &identity(), 1).await.unwrap();
        let paused = perform(
            paths,
            RunsAction::Pause {
                ids: Vec::new(),
                group: Some(requester_group(&identity())),
            },
        )
        .await
        .unwrap();
        assert!(
            paused
                .outcomes
                .iter()
                .all(|outcome| outcome.kind == OutcomeKind::Ok),
            "{:?}",
            messages(&paused)
        );
        let env = worker_env(&dirs(root), &[]).unwrap();
        submit(paths, &spec(&root.join("session")), env)
            .await
            .unwrap()
    }

    async fn parallel_of(paths: &RunsPaths, name: &str) -> Option<usize> {
        snapshot(paths)
            .await
            .unwrap()
            .groups
            .into_iter()
            .find(|group| group.name == name)
            .map(|group| group.parallel)
    }

    fn tagged_meta(session_dir: &Path) -> RunMeta {
        RunMeta {
            cwd: session_dir.to_path_buf(),
            worker: Some(WorkerRunTag {
                task: TASK.to_string(),
                requester_label: PEER_LABEL.to_string(),
            }),
            ..RunMeta::default()
        }
    }

    fn outcome() -> RunOutcome {
        RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: "Looks good.".to_string(),
            usage: RunUsage::default(),
            interaction_question: None,
        }
    }

    fn write_outcome(session_dir: &Path, bytes: &[u8]) {
        let file = session_dir.join(outcome_rel_path(&task()));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    type Seen = (
        u64,
        String,
        &'static str,
        Option<RunStatus>,
        Option<RunOutcome>,
    );

    fn seen(events: Vec<WorkerRunEvent>) -> Vec<Seen> {
        events
            .into_iter()
            .map(|WorkerRunEvent { run, task, change }| {
                let (kind, status, outcome) = match change {
                    WorkerRunChange::Started => ("started", None, None),
                    WorkerRunChange::Finished { status, outcome } => {
                        ("finished", Some(status), outcome)
                    }
                    WorkerRunChange::Killed => ("killed", None, None),
                };
                (run.0, task.as_str().to_string(), kind, status, outcome)
            })
            .collect()
    }

    #[test]
    fn a_worker_request_carries_the_tag_group_label_and_plan_and_no_prompt() {
        let root = TempDir::new("worker-bridge-request");
        let session = root.path.join("session");
        let spec = spec(&session);

        let request = spec
            .submit_request(worker_env(&dirs(&root.path), &[]).unwrap())
            .unwrap();

        assert_eq!(
            request.worker,
            Some(WorkerRunTag {
                task: TASK.to_string(),
                requester_label: PEER_LABEL.to_string(),
            })
        );
        assert_eq!(request.group, "work-01234567");
        assert_eq!(request.label.as_deref(), Some("work:review 01234567"));
        assert_eq!(request.prompt, None);
        assert_eq!(request.stdin, Some(spec.plan.to_json().unwrap()));
        assert_eq!(
            request.argv,
            [
                "--worker-run=launch",
                "--worker-task",
                TASK,
                "--worker-box",
                "coyote-work-0123456789abcdef01234567",
            ]
        );
        assert_eq!(request.cwd, session);
        assert_eq!(request.env_base, EnvBase::Empty);
    }

    #[test]
    fn requester_data_reaches_neither_the_literal_nor_the_deferred_env() {
        let root = TempDir::new("worker-bridge-env");
        let spec = spec(&root.path.join("session"));

        let request = spec
            .submit_request(worker_env(&dirs(&root.path), &[]).unwrap())
            .unwrap();

        let names: Vec<&str> = request.literal_env.keys().map(String::as_str).collect();
        assert_eq!(names, ["COYOTE_CONFIG_DIR", "HOME", "PATH"]);
        for peer in [PEER_PROMPT, PEER_ARG, PEER_LABEL] {
            assert!(
                request
                    .literal_env
                    .iter()
                    .all(|(name, value)| !name.contains(peer) && !value.contains(peer)),
                "{peer} in {:?}",
                request.literal_env
            );
        }
        assert!(
            request.deferred_env.is_empty(),
            "{:?}",
            request.deferred_env
        );
    }

    #[test]
    fn only_the_workers_own_vault_entries_become_deferred_env() {
        let root = TempDir::new("worker-bridge-vault");
        let vault = [VaultEnv {
            name: "OPENAI_API_KEY".to_string(),
            secret: "openai".to_string(),
        }];

        let request = spec(&root.path.join("session"))
            .submit_request(worker_env(&dirs(&root.path), &vault).unwrap())
            .unwrap();

        assert_eq!(request.deferred_env, ["OPENAI_API_KEY=vault:openai"]);
    }

    #[tokio::test]
    #[serial]
    async fn a_submitted_worker_run_is_queued_with_its_tag_plan_and_only_the_worker_env() {
        let _config = TestConfigDirGuard::new("worker-bridge-submit");
        let _sentinel = EnvVarGuard::set(SENTINEL, "leaked");
        let root = TempDir::new("worker-bridge-submit");
        let daemon = test_daemon().await;
        let paths = daemon.paths();

        let id = submit_paused(paths, &root.path).await;

        let record = snapshot(paths)
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|run| run.id == id)
            .unwrap();
        assert_eq!(record.status, RunStatus::Queued);
        assert_eq!(record.group, "work-01234567");
        assert_eq!(record.label.as_deref(), Some("work:review 01234567"));
        assert_eq!(record.prompt, None);
        for peer in [PEER_PROMPT, PEER_ARG, PEER_LABEL] {
            assert!(
                record.argv.iter().all(|arg| !arg.contains(peer)),
                "{peer} in {:?}",
                record.argv
            );
        }
        let meta = records::read_meta(paths, id).unwrap().unwrap();
        assert_eq!(meta.worker.unwrap().task, TASK);
        assert_eq!(meta.env_base, EnvBase::Empty);
        assert!(meta.env.deferred.is_empty(), "{:?}", meta.env.deferred);
        assert_eq!(
            records::read_stdin(paths, id).unwrap(),
            Some(spec(&root.path).plan.to_json().unwrap())
        );
        let envs = actions::task_envs(paths, id).await.unwrap();
        let cache = display(paths.dir().parent().unwrap());
        assert_eq!(
            envs,
            HashMap::from([
                ("PATH".to_string(), std::env::var("PATH").unwrap()),
                ("HOME".to_string(), display(&root.path.join("state"))),
                (
                    "COYOTE_CONFIG_DIR".to_string(),
                    display(&root.path.join("owner-config"))
                ),
                ("COYOTE_CACHE_DIR".to_string(), cache),
                ("COYOTE_RUN_ID".to_string(), id.to_string()),
            ])
        );
    }

    #[tokio::test]
    #[serial]
    async fn requester_groups_keep_their_limit_until_set_and_go_only_when_empty() {
        let _config = TestConfigDirGuard::new("worker-bridge-groups");
        let root = TempDir::new("worker-bridge-groups");
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        let other = AddressHash::new_from_hex_string("fedcba9876543210fedcba9876543210").unwrap();
        let group = requester_group(&other);

        ensure_group(paths, &other, 3).await.unwrap();
        ensure_group(paths, &other, 5).await.unwrap();
        assert_eq!(parallel_of(paths, &group).await, Some(3));
        set_group_limit(paths, &other, 4).await.unwrap();
        assert_eq!(parallel_of(paths, &group).await, Some(4));

        submit_paused(paths, &root.path).await;
        assert!(!remove_group_if_empty(paths, &identity()).await.unwrap());
        assert!(
            parallel_of(paths, &requester_group(&identity()))
                .await
                .is_some()
        );
        assert!(remove_group_if_empty(paths, &other).await.unwrap());
        assert_eq!(parallel_of(paths, &group).await, None);
    }

    #[test]
    fn a_grant_concurrency_maps_to_a_group_limit_the_runs_queue_takes() {
        assert_eq!(group_limit_for(None), WORK_MAX_CONCURRENT_DEFAULT);
        assert_eq!(group_limit_for(Some(0)), UNLIMITED_GROUP_LIMIT);
        assert_eq!(group_limit_for(Some(1)), 1);
        assert_eq!(group_limit_for(Some(7)), 7);
        assert_eq!(group_limit_for(Some(u32::MAX)), UNLIMITED_GROUP_LIMIT);
    }

    #[tokio::test]
    #[serial]
    async fn every_mapped_limit_is_one_the_group_runs_under() {
        let _config = TestConfigDirGuard::new("worker-bridge-group-limit");
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        let other = AddressHash::new_from_hex_string("fedcba9876543210fedcba9876543210").unwrap();
        assert_eq!(requester_group_limit(paths, &other).await.unwrap(), None);

        ensure_group(paths, &other, group_limit_for(None))
            .await
            .unwrap();
        assert_eq!(
            requester_group_limit(paths, &other).await.unwrap(),
            Some(WORK_MAX_CONCURRENT_DEFAULT)
        );
        for concurrency in [Some(0), Some(3)] {
            set_group_limit(paths, &other, group_limit_for(concurrency))
                .await
                .unwrap();
            assert_eq!(
                requester_group_limit(paths, &other).await.unwrap(),
                Some(group_limit_for(concurrency))
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn killing_a_queued_worker_run_takes_it_off_the_queue_and_is_observed_as_killed() {
        let _config = TestConfigDirGuard::new("worker-bridge-kill-queued");
        let root = TempDir::new("worker-bridge-kill-queued");
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        let id = submit_paused(paths, &root.path).await;
        let queued = snapshot(paths).await.unwrap();

        kill(paths, id).await.unwrap();

        let removed = snapshot(paths).await.unwrap();
        assert!(removed.runs.iter().all(|run| run.id != id));
        assert_eq!(
            seen(observe(paths, &queued, &removed)),
            vec![(id.0, TASK.to_string(), "killed", None, None)]
        );
    }

    #[test]
    fn a_removed_run_is_killed_only_when_unfinished_and_from_a_worker_group() {
        let root = TempDir::new("worker-bridge-removed");
        let paths = RunsPaths::under(&root.path);
        let argv: Vec<String> = spec(&root.path)
            .submit_request(worker_env(&dirs(&root.path), &[]).unwrap())
            .unwrap()
            .argv;
        let removed = [
            (1, "work-01234567", RunStatus::Queued),
            (2, "work-01234567", RunStatus::Success),
            (3, "default", RunStatus::Queued),
        ];
        let prev = RunsSnapshot {
            groups: Vec::new(),
            runs: removed
                .into_iter()
                .map(|(id, group, status)| {
                    let mut run = record(id, group, status);
                    run.argv = argv.clone();
                    run
                })
                .chain([record(4, "work-01234567", RunStatus::Queued)])
                .collect(),
        };
        let next = RunsSnapshot {
            groups: Vec::new(),
            runs: Vec::new(),
        };

        assert_eq!(
            seen(observe(&paths, &prev, &next)),
            vec![(1, TASK.to_string(), "killed", None, None)]
        );
    }

    #[test]
    fn a_removed_worker_group_run_without_a_worker_argv_is_not_observed() {
        let root = TempDir::new("worker-bridge-removed-foreign");
        let paths = RunsPaths::under(&root.path);
        let argvs: [&[&str]; 2] = [
            &["echo", "hi"],
            &["--worker-run=exec", "--worker-task", "t1"],
        ];
        let prev = RunsSnapshot {
            groups: Vec::new(),
            runs: (1..)
                .zip(argvs)
                .map(|(id, argv)| {
                    let mut run = record(id, "work-01234567", RunStatus::Queued);
                    run.argv = argv.iter().map(|arg| arg.to_string()).collect();
                    run
                })
                .collect(),
        };
        let next = RunsSnapshot {
            groups: Vec::new(),
            runs: Vec::new(),
        };

        assert!(observe(&paths, &prev, &next).is_empty());
    }

    fn bridge_argv(root: &Path) -> Vec<String> {
        spec(root)
            .submit_request(worker_env(&dirs(root), &[]).unwrap())
            .unwrap()
            .argv
    }

    fn tag(task: &str) -> Option<WorkerRunTag> {
        Some(WorkerRunTag {
            task: task.to_string(),
            requester_label: PEER_LABEL.to_string(),
        })
    }

    fn tasks_of(runs: &[WorkerRun]) -> Vec<(u64, String)> {
        runs.iter()
            .map(|run| (run.run.0, run.task.as_str().to_string()))
            .collect()
    }

    #[test]
    fn worker_runs_are_observed_from_their_status() {
        let statuses = [
            (RunStatus::Killed, RunObserved::Killed),
            (RunStatus::Success, RunObserved::Finished),
            (RunStatus::Failed, RunObserved::Finished),
            (RunStatus::Running, RunObserved::Alive),
            (RunStatus::Queued, RunObserved::Alive),
        ];
        let snapshot = RunsSnapshot {
            groups: Vec::new(),
            runs: (1..)
                .zip(statuses)
                .map(|(id, (status, _))| {
                    let mut run = record(id, "work-01234567", status);
                    run.worker = tag(TASK);
                    run
                })
                .collect(),
        };

        let observed: Vec<RunObserved> = worker_runs(&snapshot)
            .iter()
            .map(WorkerRun::observed)
            .collect();

        assert_eq!(observed, statuses.map(|(_, observed)| observed).to_vec());
    }

    #[test]
    fn a_worker_run_takes_its_task_from_its_tag_or_else_its_argv() {
        let root = TempDir::new("worker-bridge-worker-runs");
        let argv = bridge_argv(&root.path);
        let cases = [
            (1, "work-01234567", tag(TASK), Vec::new()),
            (2, "work-01234567", None, argv.clone()),
            (3, "work-01234567", tag("../bad task"), argv.clone()),
            (4, "work-01234567", tag("../bad task"), Vec::new()),
            (5, "work-01234567", None, vec!["echo".to_string()]),
            (6, "default", tag(TASK), argv),
        ];
        let snapshot = RunsSnapshot {
            groups: Vec::new(),
            runs: cases
                .into_iter()
                .map(|(id, group, worker, argv)| {
                    let mut run = record(id, group, RunStatus::Running);
                    run.worker = worker;
                    run.argv = argv;
                    run
                })
                .collect(),
        };

        let runs = worker_runs(&snapshot);

        assert_eq!(
            tasks_of(&runs),
            [1, 2, 3].map(|id| (id, TASK.to_string())).to_vec()
        );
        assert!(runs.iter().all(|run| run.group == "work-01234567"));
    }

    /// Reconcile looks a task's run up by run id and task id, so a run tagged for
    /// another task is the task's run gone missing.
    #[test]
    fn a_run_tagged_for_another_task_is_missing_for_this_one() {
        let mut run = record(1, "work-01234567", RunStatus::Running);
        run.worker = tag("task-2");
        let snapshot = RunsSnapshot {
            groups: Vec::new(),
            runs: vec![run],
        };

        let runs = worker_runs(&snapshot);
        let observed = runs
            .iter()
            .find(|worker| worker.run == RunId(1) && worker.task.as_str() == TASK)
            .map_or(RunObserved::Missing, WorkerRun::observed);

        assert_eq!(tasks_of(&runs), vec![(1, "task-2".to_string())]);
        assert_eq!(observed, RunObserved::Missing);
    }

    #[test]
    fn observe_reports_start_and_finish_with_the_outcome_or_none() {
        let root = TempDir::new("worker-bridge-observe");
        let paths = RunsPaths::under(&root.path);
        let sessions: Vec<PathBuf> = (1..=3)
            .map(|n| root.path.join(format!("session-{n}")))
            .collect();
        write_outcome(&sessions[0], &outcome().to_json().unwrap());
        write_outcome(&sessions[1], b"{");
        for (n, session) in (1..).zip(&sessions) {
            records::write_meta(&paths, RunId(n), &tagged_meta(session)).unwrap();
        }
        records::write_meta(&paths, RunId(4), &RunMeta::default()).unwrap();
        let ids = 1..=5;
        let prev = RunsSnapshot {
            groups: Vec::new(),
            runs: ids
                .clone()
                .map(|id| record(id, "work-01234567", RunStatus::Queued))
                .collect(),
        };
        let next = RunsSnapshot {
            groups: Vec::new(),
            runs: ids
                .map(|id| {
                    let status = if id == 2 {
                        RunStatus::Failed
                    } else {
                        RunStatus::Success
                    };
                    let mut run = record(id, "work-01234567", status);
                    run.started_at = Some(Utc::now());
                    run
                })
                .collect(),
        };

        let events = seen(observe(&paths, &prev, &next));

        let task = || TASK.to_string();
        assert_eq!(
            events,
            vec![
                (1, task(), "started", None, None),
                (
                    1,
                    task(),
                    "finished",
                    Some(RunStatus::Success),
                    Some(outcome())
                ),
                (2, task(), "started", None, None),
                (2, task(), "finished", Some(RunStatus::Failed), None),
                (3, task(), "started", None, None),
                (3, task(), "finished", Some(RunStatus::Success), None),
            ]
        );
    }

    /// A run submitted through the bridge would start the test binary as its wrapper,
    /// which exits at once, so this one is a plain command under a worker tag.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_killed_worker_run_is_killed_in_the_snapshot_and_observed_with_no_outcome() {
        use crate::runs::engine::AddSpec;
        use std::time::{Duration, Instant};

        async fn wait_for(paths: &RunsPaths, status: RunStatus) -> RunsSnapshot {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let snapshot = snapshot(paths).await.unwrap();
                if snapshot.runs.iter().any(|run| run.status == status) {
                    return snapshot;
                }
                assert!(
                    Instant::now() < deadline,
                    "the run did not become {} within 10s",
                    status.as_str()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        let daemon = test_daemon().await;
        let paths = daemon.paths();
        let session = TempDir::new("worker-bridge-kill");
        write_outcome(&session.path, &outcome().to_json().unwrap());
        records::write_meta(paths, RunId(1), &tagged_meta(&session.path)).unwrap();
        let spec = AddSpec {
            run_id: RunId(1),
            envs: HashMap::new(),
            group: "default".to_string(),
            label: None,
            priority: None,
            enqueue_at: None,
            stashed: false,
            start_immediately: false,
            dependencies: Vec::new(),
            cwd: session.path.clone(),
        };
        actions::add_command(paths, spec, "sleep 30").await.unwrap();
        let running = wait_for(paths, RunStatus::Running).await;

        kill(paths, RunId(1)).await.unwrap();

        let killed = wait_for(paths, RunStatus::Killed).await;
        assert_eq!(
            seen(observe(paths, &running, &killed)),
            vec![(1, TASK.to_string(), "killed", None, None)]
        );
    }

    #[test]
    fn no_other_worker_file_imports_the_runs_queue() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("worker");
        let bridge = root.join("runs_bridge.rs");
        let mut pending = vec![root];
        let mut importers = Vec::new();
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && path != bridge
                    && imports_runs(&std::fs::read_to_string(&path).unwrap())
                {
                    importers.push(path);
                }
            }
        }
        assert!(importers.is_empty(), "{importers:?} import crate::runs");
        assert!(imports_runs(&std::fs::read_to_string(&bridge).unwrap()));
    }

    /// `crate::runs` as a whole path segment, so `crate::runs_x` does not count.
    fn imports_runs(source: &str) -> bool {
        let needle = "crate::runs";
        source.match_indices(needle).any(|(at, _)| {
            !source[at + needle.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
        })
    }
}
