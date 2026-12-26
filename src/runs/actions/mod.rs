//! The runs actions every surface shares: the command line, the REPL's
//! `.runs` verbs and the TUI's keys all perform them here.

mod control;
pub(crate) mod groups;
mod list;
mod log;
mod login;

use super::engine::{AddSpec, Engine};
use super::format::group_requester;
use super::model::{GroupStatus, GroupSummary, RunId, RunRecord, RunStatus, RunsSnapshot};
use super::paths::{RunsPaths, cache_dir_locator_name};
use super::records::{self, RunMeta};
use super::submit::{CapturedEnv, EnvBase, SubmitRequest, capture_env};
use crate::cli::Cli;
use crate::config::Config;
use anyhow::{Context, Result};
use chrono::Local;
use nu_ansi_term::{Color, Style};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use unicode_width::UnicodeWidthStr;

const GROUP_HEADER: [&str; 6] = [
    "GROUP", "STATUS", "PARALLEL", "RUNNING", "QUEUED", "FINISHED",
];
const STATUS_COLUMN: usize = 1;
const COLUMN_GAP: &str = "  ";
/// The parallel limit of a group created without `--run-parallel`.
const DEFAULT_PARALLEL: usize = 1;

/// One thing to do with the runs, as any surface asks for it.
pub(crate) enum RunsAction {
    List {
        group: Option<String>,
        all: bool,
    },
    Groups,
    Show(RunId),
    Log {
        id: RunId,
        lines: Option<usize>,
    },
    Follow(RunId),
    Wait {
        ids: Vec<RunId>,
        group: Option<String>,
    },
    Start {
        ids: Vec<RunId>,
        group: Option<String>,
    },
    Pause {
        ids: Vec<RunId>,
        group: Option<String>,
    },
    Kill {
        ids: Vec<RunId>,
        group: Option<String>,
    },
    Rerun(Vec<RunId>),
    Remove(Vec<RunId>),
    Stash(Vec<RunId>),
    Enqueue(Vec<RunId>),
    Clean {
        group: Option<String>,
    },
    GroupAdd {
        name: String,
        parallel: usize,
    },
    GroupRemove(String),
    Parallel {
        group: String,
        parallel: usize,
    },
    Submit(Box<SubmitRequest>),
    InstallDaemon,
    UninstallDaemon,
}

impl RunsAction {
    /// `None` when `cli` asks for no runs action. Only `--run` reads
    /// anything: this process's arguments and the input piped to it.
    pub(crate) fn from_cli(cli: &Cli) -> Result<Option<Self>> {
        let group = || cli.run_group.clone();
        let action = if cli.run {
            Self::Submit(Box::new(SubmitRequest::from_cli(cli)?))
        } else if cli.list_runs {
            Self::List {
                group: group(),
                all: cli.run_all,
            }
        } else if cli.list_run_groups {
            Self::Groups
        } else if let Some(id) = cli.run_show {
            Self::Show(RunId(id))
        } else if let Some(id) = cli.run_log {
            Self::Log {
                id: RunId(id),
                lines: cli.run_lines,
            }
        } else if let Some(id) = cli.run_follow {
            Self::Follow(RunId(id))
        } else if let Some(ids) = &cli.run_wait {
            Self::Wait {
                ids: run_ids(ids),
                group: group(),
            }
        } else if let Some(ids) = &cli.run_start {
            Self::Start {
                ids: run_ids(ids),
                group: group(),
            }
        } else if let Some(ids) = &cli.run_pause {
            Self::Pause {
                ids: run_ids(ids),
                group: group(),
            }
        } else if let Some(ids) = &cli.run_kill {
            Self::Kill {
                ids: run_ids(ids),
                group: group(),
            }
        } else if !cli.run_rerun.is_empty() {
            Self::Rerun(run_ids(&cli.run_rerun))
        } else if !cli.run_remove.is_empty() {
            Self::Remove(run_ids(&cli.run_remove))
        } else if !cli.run_stash.is_empty() {
            Self::Stash(run_ids(&cli.run_stash))
        } else if !cli.run_enqueue.is_empty() {
            Self::Enqueue(run_ids(&cli.run_enqueue))
        } else if cli.run_clean {
            Self::Clean { group: group() }
        } else if let Some(name) = &cli.run_group_add {
            Self::GroupAdd {
                name: name.clone(),
                parallel: cli.run_parallel.unwrap_or(DEFAULT_PARALLEL),
            }
        } else if let Some(name) = &cli.run_group_remove {
            Self::GroupRemove(name.clone())
        } else if cli.install_daemon {
            Self::InstallDaemon
        } else if cli.uninstall_daemon {
            Self::UninstallDaemon
        } else if let (Some(parallel), Some(group)) = (cli.run_parallel, &cli.run_group) {
            Self::Parallel {
                group: group.clone(),
                parallel,
            }
        } else {
            return Ok(None);
        };
        Ok(Some(action))
    }
}

fn run_ids(ids: &[u64]) -> Vec<RunId> {
    ids.iter().copied().map(RunId).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutcomeKind {
    Ok,
    Refused,
    NotFound,
}

/// What an action did with one run, or with the action as a whole when
/// `id` is `None`. `message` is one line, without the `error: ` a refusal
/// prints with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Outcome {
    pub(crate) id: Option<RunId>,
    #[serde(rename = "outcome")]
    pub(crate) kind: OutcomeKind,
    pub(crate) message: String,
}

/// What an action has to show beside its outcomes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReportData {
    /// The groups, and the requester label of each group with worker runs.
    Groups(Vec<GroupSummary>, BTreeMap<String, String>),
    Run(Box<RunRecord>),
    List(list::RunList),
    Show(Box<list::RunDetail>),
    /// The outcomes are the whole result.
    Outcomes,
}

/// The result of an action. A batch acts on every id it can and reports
/// each; a refusal or a missing run fails it with exit code 1.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActionReport {
    pub(crate) outcomes: Vec<Outcome>,
    pub(crate) data: Option<ReportData>,
}

impl ActionReport {
    fn failed(id: Option<RunId>, kind: OutcomeKind, message: String) -> Self {
        Self {
            outcomes: vec![Outcome { id, kind, message }],
            data: None,
        }
    }

    pub(crate) fn exit_code(&self) -> i32 {
        let failed = self
            .outcomes
            .iter()
            .any(|outcome| outcome.kind != OutcomeKind::Ok);
        i32::from(failed)
    }

    /// The data as `--json` prints it, on one line.
    pub(crate) fn json(&self) -> Option<String> {
        let json = match self.data.as_ref()? {
            ReportData::Groups(groups, _) => groups_json(groups),
            ReportData::Run(record) => {
                serde_json::to_string(record).expect("a run record serialises")
            }
            ReportData::List(runs) => list::list_json(runs),
            ReportData::Show(detail) => {
                serde_json::to_string(&detail.record).expect("a run record serialises")
            }
            ReportData::Outcomes => outcomes_json(&self.outcomes),
        };
        Some(json)
    }

    /// The data as text, when it is more than the outcome lines say. A
    /// `width` fits the run list to that many columns; `None` never cuts.
    pub(crate) fn text(&self, colour: bool, width: Option<usize>) -> Option<String> {
        match self.data.as_ref()? {
            ReportData::Groups(groups, requesters) => {
                Some(groups_table(groups, requesters, colour))
            }
            ReportData::Run(_) => None,
            ReportData::List(runs) => list::list_text(runs, &Local::now(), colour, width),
            ReportData::Show(detail) => Some(list::show_text(detail, &Local::now())),
            ReportData::Outcomes => None,
        }
    }
}

/// Connects to the daemon, starting it when needed, and performs `action`.
/// An error is a failure to reach or ask the daemon, or to install or
/// remove the login item; what the action refuses is in the report.
pub(crate) async fn perform(paths: &RunsPaths, action: RunsAction) -> Result<ActionReport> {
    match action {
        RunsAction::Submit(request) => return submit(paths, *request).await,
        RunsAction::InstallDaemon => return login::install(paths).await,
        RunsAction::UninstallDaemon => return login::uninstall(paths).await,
        _ => {}
    }
    let engine = &mut Engine::connect_or_start(paths).await?;
    match action {
        RunsAction::Submit(_) | RunsAction::InstallDaemon | RunsAction::UninstallDaemon => {
            unreachable!("performed above")
        }
        RunsAction::Groups => {
            let groups = engine.groups().await?;
            let runs = engine.snapshot().await?.runs;
            let requesters = groups
                .iter()
                .filter_map(|group| {
                    let label = group_requester(&runs, &group.name)?;
                    Some((group.name.clone(), label))
                })
                .collect();
            Ok(ActionReport {
                outcomes: Vec::new(),
                data: Some(ReportData::Groups(groups, requesters)),
            })
        }
        RunsAction::List { group, all } => list::list(engine, group, all).await,
        RunsAction::Show(id) => list::show(engine, id).await,
        RunsAction::Log { id, lines } => log::log(engine, id, lines).await,
        RunsAction::Follow(id) => log::follow(engine, id).await,
        RunsAction::Wait { ids, group } => log::wait(engine, ids, group).await,
        RunsAction::Start { ids, group } => control::start(engine, paths, ids, group).await,
        RunsAction::Pause { ids, group } => control::pause(engine, paths, ids, group).await,
        RunsAction::Kill { ids, group } => control::kill(engine, paths, ids, group).await,
        RunsAction::Rerun(ids) => control::rerun(engine, paths, ids).await,
        RunsAction::Remove(ids) => control::remove(engine, paths, ids).await,
        RunsAction::Stash(ids) => control::stash(engine, ids).await,
        RunsAction::Enqueue(ids) => control::enqueue(engine, ids).await,
        RunsAction::Clean { group } => control::clean(engine, paths, group).await,
        RunsAction::GroupAdd { name, parallel } => groups::add(engine, name, parallel).await,
        RunsAction::GroupRemove(name) => groups::remove(engine, name).await,
        RunsAction::Parallel { group, parallel } => {
            groups::set_parallel(engine, group, parallel).await
        }
    }
}

/// Every run and group as the daemon sees them now, starting it when it is down.
pub(crate) async fn snapshot(paths: &RunsPaths) -> Result<RunsSnapshot> {
    Engine::connect_or_start(paths).await?.snapshot().await
}

/// The environment the daemon holds for run `id`, as its wrapper will receive it.
#[cfg(test)]
pub(crate) async fn task_envs(paths: &RunsPaths, id: RunId) -> Result<HashMap<String, String>> {
    Engine::connect(paths).await?.task_envs(id).await
}

/// Queues `command` as run `spec.run_id` with no record or submit checks, for tests
/// that need a real child without the coyote wrapper.
#[cfg(all(test, unix))]
pub(crate) async fn add_command(paths: &RunsPaths, spec: AddSpec, command: &str) -> Result<()> {
    Engine::connect(paths)
        .await?
        .add_with_command(spec, command)
        .await
        .map(drop)
}

async fn submit(paths: &RunsPaths, request: SubmitRequest) -> Result<ActionReport> {
    let report = match queue_run(paths, request, None).await? {
        Ok((record, snapshot)) => ActionReport {
            outcomes: vec![Outcome {
                id: Some(record.id),
                kind: OutcomeKind::Ok,
                message: queued_message(&snapshot, &record),
            }],
            data: Some(ReportData::Run(Box::new(record))),
        },
        Err(outcomes) => ActionReport {
            outcomes,
            data: None,
        },
    };
    Ok(report)
}

/// Queues the run, as a rerun of `rerun_of` when that is set, and returns
/// its record with the snapshot that lists it, or the outcomes refusing it.
/// The autostart lock is held from the connection until the run is added,
/// so a client replacing an idle daemon from another version cannot find it
/// idle in between and kill the new run with it. The group and the `after`
/// runs are checked before anything is written.
async fn queue_run(
    paths: &RunsPaths,
    request: SubmitRequest,
    rerun_of: Option<RunId>,
) -> Result<Result<(RunRecord, RunsSnapshot), Vec<Outcome>>> {
    let captured = captured_for(request.env_base).await?;
    let locators = match request.env_base {
        EnvBase::Submitter => BTreeMap::new(),
        EnvBase::Empty => {
            let mut locators = paths.locator_envs()?;
            locators.extend(child_exe_stand_in());
            locators
        }
    };
    let (mut engine, _autostart) = Engine::connect_or_start_locked(paths).await?;
    let snapshot = engine.snapshot().await?;
    if !snapshot
        .groups
        .iter()
        .any(|group| group.name == request.group)
    {
        let name = &request.group;
        return Ok(Err(vec![Outcome {
            id: None,
            kind: OutcomeKind::Refused,
            message: no_group_message(name),
        }]));
    }
    let missing: Vec<Outcome> = request
        .after
        .iter()
        .filter(|&&id| !snapshot.runs.iter().any(|run| run.id == id))
        .map(|&id| Outcome {
            id: Some(id),
            kind: OutcomeKind::NotFound,
            message: no_run_message(id, &snapshot),
        })
        .collect();
    if !missing.is_empty() {
        return Ok(Err(missing));
    }
    let dependencies = engine.task_ids(&request.after).await?;

    let id = records::allocate_id(paths)?;
    let meta = RunMeta {
        rerun_of,
        ..request.meta(&captured)
    };
    let stdin = request.stdin;
    let spec = AddSpec {
        run_id: id,
        envs: engine_envs(captured.stored, request.literal_env, locators),
        group: request.group,
        label: request.label,
        priority: Some(request.priority),
        enqueue_at: request.enqueue_at,
        stashed: request.stashed,
        start_immediately: request.start_immediately,
        dependencies,
        cwd: request.cwd,
    };
    let added = async {
        records::write_meta(paths, id, &meta)?;
        if let Some(input) = &stdin {
            records::write_stdin(paths, id, input)?;
        }
        engine.add(spec).await
    }
    .await;
    discard_record_on_error(paths, id, added).await?;

    let snapshot = engine.snapshot().await?;
    let record = snapshot
        .runs
        .iter()
        .find(|run| run.id == id)
        .cloned()
        .with_context(|| format!("Run {id} was queued but the runs daemon does not list it"))?;
    Ok(Ok((record, snapshot)))
}

/// The config is only loaded for the submitter's environment, which its
/// `runs.env.exclude` filters.
async fn captured_for(env_base: EnvBase) -> Result<CapturedEnv> {
    Ok(match env_base {
        EnvBase::Submitter => capture_env(&Config::load_with_interpolation(true, true).await?),
        EnvBase::Empty => CapturedEnv::default(),
    })
}

/// The run child's stand-in, in a debug build. The wrapper reads it from its own
/// env, which a run on an empty base gets only from here; the child's env leaves
/// it out.
fn child_exe_stand_in() -> Option<(String, String)> {
    #[cfg(debug_assertions)]
    if let Ok(exe) = std::env::var(super::exec::CHILD_EXE_ENV) {
        return Some((super::exec::CHILD_EXE_ENV.to_string(), exe));
    }
    None
}

/// A literal value wins over a captured one of the same name. The cache dir
/// locator wins over both, so the run's wrapper always finds the runs dir it
/// was queued in; any other locator is only a default a literal value
/// overrides, so a caller can point the run at its own config dir.
fn engine_envs(
    captured: BTreeMap<String, String>,
    literal_env: BTreeMap<String, String>,
    locators: BTreeMap<String, String>,
) -> HashMap<String, String> {
    let cache_name = cache_dir_locator_name();
    let (forced, defaults): (BTreeMap<_, _>, BTreeMap<_, _>) = locators
        .into_iter()
        .partition(|(name, _)| *name == cache_name);
    captured
        .into_iter()
        .chain(defaults)
        .chain(literal_env)
        .chain(forced)
        .collect()
}

/// Removes the record of a run the daemon did not queue. An add whose answer
/// was lost may still have queued the run, so the record stays unless the
/// daemon, asked again on a new connection, does not list it. The removal is
/// best effort, so the caller sees the error that left the record orphaned.
async fn discard_record_on_error<T>(paths: &RunsPaths, id: RunId, result: Result<T>) -> Result<T> {
    if result.is_err() && !daemon_may_list(paths, id).await {
        let _ = records::remove(paths, id);
    }
    result
}

/// False only when the daemon answers with a snapshot that lacks run `id`.
async fn daemon_may_list(paths: &RunsPaths, id: RunId) -> bool {
    let Ok(mut engine) = Engine::connect(paths).await else {
        return true;
    };
    match engine.snapshot().await {
        Ok(snapshot) => snapshot.runs.iter().any(|run| run.id == id),
        Err(_) => true,
    }
}

/// `no run 9 (runs 1-58 exist; removed runs are gone for good)`.
fn no_run_message(id: RunId, snapshot: &RunsSnapshot) -> String {
    let ids = snapshot.runs.iter().map(|run| run.id);
    let existing = match (ids.clone().min(), ids.max()) {
        (Some(first), Some(last)) if first == last => format!("run {first} exists"),
        (Some(first), Some(last)) => format!("runs {first}-{last} exist"),
        _ => "no runs exist".to_string(),
    };
    format!("no run {id} ({existing}; removed runs are gone for good)")
}

fn no_group_message(name: &str) -> String {
    format!("no run group {name} (create it with --run-group-add {name})")
}

/// `Queued run 57 in group reviews (3/3 running, 1 ahead)`. The runs ahead
/// are the group's queued runs that start first: a higher priority, or the
/// same priority and an older id. A run that is not queued has none.
fn queued_message(snapshot: &RunsSnapshot, record: &RunRecord) -> String {
    let (running, parallel) = snapshot
        .group_summaries()
        .into_iter()
        .find(|group| group.name == record.group)
        .map_or((0, 0), |group| (group.running, group.parallel));
    let ahead = match record.status {
        RunStatus::Queued => snapshot
            .runs
            .iter()
            .filter(|run| {
                run.group == record.group
                    && run.status == RunStatus::Queued
                    && (run.priority, std::cmp::Reverse(run.id))
                        > (record.priority, std::cmp::Reverse(record.id))
            })
            .count(),
        _ => 0,
    };
    let mut message = format!(
        "Queued run {} in group {} ({running}/{parallel} running",
        record.id, record.group
    );
    if ahead > 0 {
        message.push_str(&format!(", {ahead} ahead"));
    }
    message.push(')');
    message
}

/// The groups as a table: left-aligned columns, each as wide as its widest
/// cell, two spaces apart. A group in `requesters` shows its requester
/// label after its name. With `colour`, the header is dim and the status
/// coloured.
fn groups_table(
    groups: &[GroupSummary],
    requesters: &BTreeMap<String, String>,
    colour: bool,
) -> String {
    let rows: Vec<[String; 6]> = groups
        .iter()
        .map(|group| {
            [
                match requesters.get(&group.name) {
                    Some(label) => format!("{} ({label})", group.name),
                    None => group.name.clone(),
                },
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
fn groups_json(groups: &[GroupSummary]) -> String {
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

#[derive(Serialize)]
struct OutcomesJson<'a> {
    results: &'a [Outcome],
}

/// `{"results": [{"id", "outcome", "message"}]}` on one line; `id` is null
/// for an outcome of the whole action.
fn outcomes_json(outcomes: &[Outcome]) -> String {
    serde_json::to_string(&OutcomesJson { results: outcomes })
        .expect("the outcomes report serialises")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::model::RunGroup;
    use crate::runs::model::test_support::record;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use anyhow::anyhow;
    use clap::Parser;
    use serde_json::json;
    use serial_test::serial;

    const SENTINEL: &str = "RUNS_ENV_SENTINEL";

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

    fn action(args: &[&str]) -> Option<RunsAction> {
        let mut full = vec!["coyote"];
        full.extend_from_slice(args);
        RunsAction::from_cli(&Cli::try_parse_from(full).unwrap()).unwrap()
    }

    fn ids(ids: &[u64]) -> Vec<RunId> {
        run_ids(ids)
    }

    fn snapshot(parallel: usize, runs: Vec<RunRecord>) -> RunsSnapshot {
        RunsSnapshot {
            groups: vec![RunGroup {
                name: "reviews".to_string(),
                status: GroupStatus::Running,
                parallel,
            }],
            runs,
        }
    }

    fn with_priority(id: u64, status: RunStatus, priority: i32) -> RunRecord {
        RunRecord {
            priority,
            ..record(id, "reviews", status)
        }
    }

    /// A test daemon writes no `daemon.json`, and `connect_or_start` shuts
    /// down a daemon of unknown version that has no active runs, which
    /// would end the test process. This records it as the current version.
    pub(super) fn record_test_daemon_version(paths: &RunsPaths) {
        let info = json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
        std::fs::write(paths.daemon_info(), info.to_string()).unwrap();
    }

    #[tokio::test]
    async fn an_empty_env_base_captures_nothing_and_skips_the_config() {
        let captured = captured_for(EnvBase::Empty).await.unwrap();

        assert!(captured.stored.is_empty(), "{:?}", captured.stored);
        assert!(captured.excluded_names.is_empty());
    }

    #[test]
    fn the_engine_envs_of_an_empty_base_are_the_literal_ones_and_the_locators() {
        let literal = BTreeMap::from([("MODE".to_string(), "fast".to_string())]);
        let locators = BTreeMap::from([("COYOTE_CACHE_DIR".to_string(), "/cache".to_string())]);

        let envs = engine_envs(CapturedEnv::default().stored, literal, locators);

        assert_eq!(
            envs,
            HashMap::from([
                ("MODE".to_string(), "fast".to_string()),
                ("COYOTE_CACHE_DIR".to_string(), "/cache".to_string()),
            ])
        );
    }

    #[test]
    fn a_literal_env_value_wins_over_the_captured_one() {
        let captured = BTreeMap::from([
            ("MODE".to_string(), "slow".to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ]);
        let literal = BTreeMap::from([("MODE".to_string(), "fast".to_string())]);

        let envs = engine_envs(captured, literal, BTreeMap::new());

        assert_eq!(
            envs,
            HashMap::from([
                ("MODE".to_string(), "fast".to_string()),
                ("PATH".to_string(), "/bin".to_string()),
            ])
        );
    }

    #[test]
    fn a_literal_config_dir_wins_over_its_locator_but_not_a_literal_cache_dir() {
        let literal = BTreeMap::from([
            ("COYOTE_CACHE_DIR".to_string(), "/own-cache".to_string()),
            ("COYOTE_CONFIG_DIR".to_string(), "/own-config".to_string()),
        ]);
        let locators = BTreeMap::from([
            ("COYOTE_CACHE_DIR".to_string(), "/cache".to_string()),
            ("COYOTE_CONFIG_DIR".to_string(), "/config".to_string()),
        ]);

        let envs = engine_envs(CapturedEnv::default().stored, literal, locators);

        assert_eq!(
            envs,
            HashMap::from([
                ("COYOTE_CACHE_DIR".to_string(), "/cache".to_string()),
                ("COYOTE_CONFIG_DIR".to_string(), "/own-config".to_string()),
            ])
        );
    }

    /// The default group is paused so the run stays queued rather than
    /// starting the test binary as a run.
    async fn queue_paused(
        daemon: &TestDaemon,
        env_base: EnvBase,
    ) -> (RunId, HashMap<String, String>) {
        let paths = daemon.paths();
        let mut engine = Engine::connect(paths).await.unwrap();
        engine.pause_group("default").await.unwrap();
        record_test_daemon_version(paths);
        let meta = RunMeta {
            prompt: Some("hi".to_string()),
            cwd: paths.dir().to_path_buf(),
            ..RunMeta::default()
        };
        let request = SubmitRequest {
            env_base,
            literal_env: BTreeMap::from([("MODE".to_string(), "literal-value".to_string())]),
            deferred_env: vec!["TOKEN=cmd:echo hi".to_string()],
            ..SubmitRequest::from_meta(&meta, None)
        };

        let (record, _) = queue_run(paths, request, None).await.unwrap().unwrap();

        (record.id, engine.task_envs(record.id).await.unwrap())
    }

    #[tokio::test]
    #[serial]
    async fn an_empty_base_run_reaches_the_engine_with_only_its_literals_and_locators() {
        let config = TestConfigDirGuard::new("runs-queue-empty");
        let _sentinel = EnvVarGuard::set(SENTINEL, "leaked");
        let daemon = TestDaemon::start().await;
        let paths = daemon.paths();

        let (id, envs) = queue_paused(&daemon, EnvBase::Empty).await;

        let cache = paths.dir().parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            envs,
            HashMap::from([
                ("MODE".to_string(), "literal-value".to_string()),
                ("COYOTE_RUN_ID".to_string(), id.to_string()),
                ("COYOTE_CACHE_DIR".to_string(), cache),
                (
                    "COYOTE_CONFIG_DIR".to_string(),
                    config.path.to_string_lossy().into_owned()
                ),
            ])
        );
        let meta = records::read_meta(paths, id).unwrap().unwrap();
        assert_eq!(meta.env_base, EnvBase::Empty);
        assert_eq!(meta.env.literal_names, vec!["MODE".to_string()]);
        assert_eq!(meta.env.deferred, vec!["TOKEN=cmd:echo hi".to_string()]);
        assert_eq!(meta.env.inherited, 0);
        let stored = std::fs::read_to_string(
            paths
                .dir()
                .join("records")
                .join(id.to_string())
                .join("meta.json"),
        )
        .unwrap();
        assert!(!stored.contains("literal-value"), "{stored}");
    }

    #[tokio::test]
    #[serial]
    async fn a_submitter_base_run_reaches_the_engine_with_the_captured_env() {
        let _config = TestConfigDirGuard::new("runs-queue-submitter");
        let _sentinel = EnvVarGuard::set(SENTINEL, "leaked");
        let daemon = TestDaemon::start().await;

        let (id, envs) = queue_paused(&daemon, EnvBase::Submitter).await;

        assert_eq!(envs.get(SENTINEL).map(String::as_str), Some("leaked"));
        assert_eq!(envs.get("MODE").map(String::as_str), Some("literal-value"));
        let meta = records::read_meta(daemon.paths(), id).unwrap().unwrap();
        assert_eq!(meta.env_base, EnvBase::Submitter);
        assert!(meta.env.literal_names.is_empty());
        assert!(meta.env.inherited > 0);
    }

    #[test]
    fn each_flag_builds_its_action() {
        assert!(action(&["hello"]).is_none());
        assert!(matches!(
            action(&["--list-runs", "--run-group", "reviews", "--run-all"]),
            Some(RunsAction::List { group: Some(group), all: true }) if group == "reviews"
        ));
        assert!(matches!(
            action(&["--list-run-groups"]),
            Some(RunsAction::Groups)
        ));
        assert!(matches!(
            action(&["--run-show", "4"]),
            Some(RunsAction::Show(RunId(4)))
        ));
        assert!(matches!(
            action(&["--run-log", "4", "--run-lines", "20"]),
            Some(RunsAction::Log {
                id: RunId(4),
                lines: Some(20)
            })
        ));
        assert!(matches!(
            action(&["--run-follow", "4"]),
            Some(RunsAction::Follow(RunId(4)))
        ));
        assert!(matches!(
            action(&["--run-wait", "--run-group", "reviews"]),
            Some(RunsAction::Wait { ids, group: Some(_) }) if ids.is_empty()
        ));
        assert!(matches!(
            action(&["--run-start", "1", "2"]),
            Some(RunsAction::Start { ids: started, group: None }) if started == ids(&[1, 2])
        ));
        assert!(matches!(
            action(&["--run-pause", "1,2"]),
            Some(RunsAction::Pause { ids: paused, group: None }) if paused == ids(&[1, 2])
        ));
        assert!(matches!(
            action(&["--run-kill", "--run-group", "reviews"]),
            Some(RunsAction::Kill { ids, group: Some(_) }) if ids.is_empty()
        ));
        assert!(matches!(
            action(&["--run-rerun", "3"]),
            Some(RunsAction::Rerun(rerun)) if rerun == ids(&[3])
        ));
        assert!(matches!(
            action(&["--run-remove", "3", "4"]),
            Some(RunsAction::Remove(removed)) if removed == ids(&[3, 4])
        ));
        assert!(matches!(
            action(&["--run-stash", "3"]),
            Some(RunsAction::Stash(stashed)) if stashed == ids(&[3])
        ));
        assert!(matches!(
            action(&["--run-enqueue", "3"]),
            Some(RunsAction::Enqueue(enqueued)) if enqueued == ids(&[3])
        ));
        assert!(matches!(
            action(&["--run-clean"]),
            Some(RunsAction::Clean { group: None })
        ));
        assert!(matches!(
            action(&["--run-group-add", "reviews"]),
            Some(RunsAction::GroupAdd { name, parallel: 1 }) if name == "reviews"
        ));
        assert!(matches!(
            action(&["--run-group-add", "reviews", "--run-parallel", "3"]),
            Some(RunsAction::GroupAdd { parallel: 3, .. })
        ));
        assert!(matches!(
            action(&["--run-group-remove", "reviews"]),
            Some(RunsAction::GroupRemove(name)) if name == "reviews"
        ));
        assert!(matches!(
            action(&["--run-group", "reviews", "--run-parallel", "3"]),
            Some(RunsAction::Parallel { group, parallel: 3 }) if group == "reviews"
        ));
        assert!(matches!(
            action(&["--install-daemon"]),
            Some(RunsAction::InstallDaemon)
        ));
        assert!(matches!(
            action(&["--uninstall-daemon"]),
            Some(RunsAction::UninstallDaemon)
        ));
    }

    #[test]
    fn two_actions_together_are_rejected() {
        for args in [
            &["coyote", "--run-kill", "1", "--run-remove", "2"][..],
            &["coyote", "--install-daemon", "--uninstall-daemon"],
            &["coyote", "--install-daemon", "--run-clean"],
            &["coyote", "--list-runs", "--run-show", "1"],
            &["coyote", "--run", "--list-run-groups", "x"],
            &[
                "coyote",
                "--list-runs",
                "--run-group",
                "a",
                "--run-parallel",
                "3",
            ],
            &[
                "coyote",
                "--run-kill",
                "1",
                "--run-group",
                "a",
                "--run-parallel",
                "3",
            ],
            &[
                "coyote",
                "--run",
                "--run-group",
                "a",
                "--run-parallel",
                "3",
                "hi",
            ],
            &[
                "coyote",
                "--run-group-add",
                "a",
                "--run-group",
                "b",
                "--run-parallel",
                "3",
            ],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).err().map(|error| error.kind()),
                Some(clap::error::ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }
    }

    #[test]
    fn group_and_parallel_flags_need_an_action_that_uses_them() {
        for args in [
            &["coyote", "--run-parallel", "3"][..],
            &["coyote", "--run-group", "a", "hi"],
            &["coyote", "--run-show", "1", "--run-group", "a"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).err().map(|error| error.kind()),
                Some(clap::error::ErrorKind::MissingRequiredArgument),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_report_fails_when_any_run_was_refused_or_missing() {
        let ok = Outcome {
            id: Some(RunId(1)),
            kind: OutcomeKind::Ok,
            message: "done".to_string(),
        };
        let report = |kinds: &[OutcomeKind]| ActionReport {
            outcomes: kinds
                .iter()
                .map(|&kind| Outcome { kind, ..ok.clone() })
                .collect(),
            data: None,
        };

        assert_eq!(report(&[]).exit_code(), 0);
        assert_eq!(report(&[OutcomeKind::Ok, OutcomeKind::Ok]).exit_code(), 0);
        assert_eq!(
            report(&[OutcomeKind::Ok, OutcomeKind::NotFound]).exit_code(),
            1
        );
        assert_eq!(report(&[OutcomeKind::Refused]).exit_code(), 1);
    }

    #[test]
    fn a_submitted_run_reports_its_record_as_json_and_no_table() {
        let run = record(7, "reviews", RunStatus::Queued);
        let report = ActionReport {
            outcomes: Vec::new(),
            data: Some(ReportData::Run(Box::new(run.clone()))),
        };

        assert_eq!(report.json().unwrap(), serde_json::to_string(&run).unwrap());
        assert_eq!(report.text(false, None), None);
        assert_eq!(
            ActionReport::failed(None, OutcomeKind::Refused, "no".to_string()).json(),
            None
        );
    }

    #[test]
    fn a_missing_run_names_the_ids_that_exist() {
        let one = snapshot(1, vec![record(4, "reviews", RunStatus::Queued)]);
        let many = snapshot(
            1,
            vec![
                record(2, "reviews", RunStatus::Queued),
                record(58, "reviews", RunStatus::Queued),
            ],
        );

        assert_eq!(
            no_run_message(RunId(3), &snapshot(1, Vec::new())),
            "no run 3 (no runs exist; removed runs are gone for good)"
        );
        assert_eq!(
            no_run_message(RunId(3), &one),
            "no run 3 (run 4 exists; removed runs are gone for good)"
        );
        assert_eq!(
            no_run_message(RunId(99), &many),
            "no run 99 (runs 2-58 exist; removed runs are gone for good)"
        );
    }

    #[test]
    fn the_queued_line_counts_running_runs_and_the_queued_runs_ahead() {
        let new = with_priority(9, RunStatus::Queued, 1);
        let runs = vec![
            with_priority(1, RunStatus::Running, 0),
            with_priority(2, RunStatus::Paused, 0),
            with_priority(3, RunStatus::Queued, 0),
            with_priority(4, RunStatus::Queued, 1),
            with_priority(5, RunStatus::Queued, 2),
            with_priority(6, RunStatus::Stashed, 5),
            new.clone(),
            with_priority(10, RunStatus::Queued, 1),
            RunRecord {
                priority: 9,
                ..record(11, "other", RunStatus::Queued)
            },
        ];

        assert_eq!(
            queued_message(&snapshot(3, runs), &new),
            "Queued run 9 in group reviews (2/3 running, 2 ahead)"
        );
    }

    #[test]
    fn the_queued_line_leaves_out_the_runs_ahead_when_there_are_none() {
        let first = record(1, "reviews", RunStatus::Queued);
        let waiting = record(2, "reviews", RunStatus::Waiting);
        let snapshot = snapshot(1, vec![first.clone(), waiting.clone()]);

        assert_eq!(
            queued_message(&snapshot, &first),
            "Queued run 1 in group reviews (0/1 running)"
        );
        assert_eq!(
            queued_message(&snapshot, &waiting),
            "Queued run 2 in group reviews (0/1 running)"
        );
    }

    #[test]
    fn the_table_pads_each_column_to_its_widest_cell() {
        assert_eq!(
            groups_table(&sample(), &BTreeMap::new(), false),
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
            groups_table(&groups, &BTreeMap::new(), false),
            "\
GROUP           STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
nightly-builds  running  2         0        0       0"
        );
    }

    #[test]
    fn a_worker_group_shows_its_requester_after_its_name() {
        let groups = [
            group("triage", GroupStatus::Running, [5, 1, 0, 4]),
            group("work-ab12cd34", GroupStatus::Running, [2, 1, 0, 0]),
        ];
        let requesters = BTreeMap::from([("work-ab12cd34".to_string(), "alice".to_string())]);

        assert_eq!(
            groups_table(&groups, &requesters, false),
            "\
GROUP                  STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
triage                 running  5         1        0       4
work-ab12cd34 (alice)  running  2         1        0       0"
        );
    }

    #[test]
    fn colour_dims_the_header_and_colours_only_the_status() {
        let table = groups_table(&sample()[..2], &BTreeMap::new(), true);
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
    fn the_outcomes_report_lists_each_outcome_as_json_and_no_text() {
        let report = ActionReport {
            outcomes: vec![
                Outcome {
                    id: Some(RunId(51)),
                    kind: OutcomeKind::Ok,
                    message: "Killed run 51 (reviews)".to_string(),
                },
                Outcome {
                    id: Some(RunId(52)),
                    kind: OutcomeKind::Refused,
                    message: "run 52 already ended (success)".to_string(),
                },
                Outcome {
                    id: Some(RunId(99)),
                    kind: OutcomeKind::NotFound,
                    message: "no run 99 (runs 51-52 exist; removed runs are gone for good)"
                        .to_string(),
                },
                Outcome {
                    id: None,
                    kind: OutcomeKind::Ok,
                    message: "Removed 2 finished runs".to_string(),
                },
            ],
            data: Some(ReportData::Outcomes),
        };

        assert_eq!(
            report.json().unwrap(),
            r#"{"results":[{"id":51,"outcome":"ok","message":"Killed run 51 (reviews)"},{"id":52,"outcome":"refused","message":"run 52 already ended (success)"},{"id":99,"outcome":"not_found","message":"no run 99 (runs 51-52 exist; removed runs are gone for good)"},{"id":null,"outcome":"ok","message":"Removed 2 finished runs"}]}"#
        );
        assert_eq!(report.text(false, None), None);
        assert_eq!(report.exit_code(), 1);
    }

    #[tokio::test]
    async fn a_run_the_daemon_refused_leaves_no_record() {
        let daemon = TestDaemon::start().await;
        let paths = daemon.paths();
        let id = records::allocate_id(paths).unwrap();
        records::write_stdin(paths, id, b"input").unwrap();

        let error = discard_record_on_error(paths, id, Err::<(), _>(anyhow!("refused"))).await;

        assert_eq!(error.unwrap_err().to_string(), "refused");
        assert_eq!(records::read_stdin(paths, id).unwrap(), None);
    }

    #[tokio::test]
    async fn a_run_queued_before_its_answer_was_lost_keeps_its_record() {
        let daemon = TestDaemon::start().await;
        let paths = daemon.paths();
        let id = records::allocate_id(paths).unwrap();
        records::write_stdin(paths, id, b"input").unwrap();
        daemon
            .add_stashed(&[("COYOTE_RUN_ID", &id.to_string())])
            .await;

        let error =
            discard_record_on_error(paths, id, Err::<(), _>(anyhow!("socket closed"))).await;

        assert_eq!(error.unwrap_err().to_string(), "socket closed");
        assert_eq!(
            records::read_stdin(paths, id).unwrap(),
            Some(b"input".to_vec())
        );
    }

    #[tokio::test]
    async fn a_failed_add_keeps_the_record_when_the_daemon_cannot_be_asked() {
        let dir = TempDir::new("runs-add-unreachable");
        let paths = RunsPaths::under(&dir.path);
        let id = records::allocate_id(&paths).unwrap();
        records::write_stdin(&paths, id, b"input").unwrap();

        let error = discard_record_on_error(&paths, id, Err::<(), _>(anyhow!("no daemon"))).await;

        assert!(error.is_err());
        assert_eq!(
            records::read_stdin(&paths, id).unwrap(),
            Some(b"input".to_vec())
        );
    }

    #[tokio::test]
    async fn a_queued_run_keeps_its_record() {
        let dir = TempDir::new("runs-add-queued");
        let paths = RunsPaths::under(&dir.path);
        let id = records::allocate_id(&paths).unwrap();
        records::write_stdin(&paths, id, b"input").unwrap();

        discard_record_on_error(&paths, id, Ok(())).await.unwrap();

        assert_eq!(
            records::read_stdin(&paths, id).unwrap(),
            Some(b"input".to_vec())
        );
    }

    #[test]
    fn the_groups_report_prints_the_table_or_the_json() {
        let requesters = BTreeMap::from([("triage".to_string(), "alice".to_string())]);
        let report = ActionReport {
            outcomes: Vec::new(),
            data: Some(ReportData::Groups(sample(), requesters.clone())),
        };

        assert_eq!(
            report.text(false, None),
            Some(groups_table(&sample(), &requesters, false))
        );
        assert_eq!(report.json(), Some(groups_json(&sample())));
        assert_eq!(report.exit_code(), 0);
    }
}
