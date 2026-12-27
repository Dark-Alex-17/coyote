//! The launch stage: the runs queue starts it as a task's run, in the session dir, with
//! the run plan on stdin. It starts the exec stage in the task's box or as a local coyote,
//! then leaves a run outcome in the task's outcome dir and the run's usage in its host run
//! record, whatever the inner stage did.

use super::protocol::{
    PROTOCOL_VERSION, ProtocolError, RunOutcome, RunOutcomeStatus, RunPlan, RunUsage, TaskRun,
    WorkerRunInvocation, WorkerTaskId, outcome_rel_path,
};
use crate::config::paths;
use crate::mesh::work::area::{InvalidParams, RUN_STATE_DIR, confine_in};
use crate::mesh::work::fields::is_expired;
use crate::mesh::work::isolation::{Isolation, WorkerBoxName};
use crate::mesh::{redact_hashes, write_atomically};
use crate::runs::exec::write_child_usage;
use crate::runs::model;
use crate::sandbox::worker_box;
use crate::utils::get_env_name;

use anyhow::{Context, Result, bail};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const PLAN_UNREADABLE: &str = "The worker could not read the run plan.";
const BOX_FIX: &str = "The worker needs a box image or sandbox kit with a coyote that speaks it.";

/// Where the inner stage runs.
enum Inner<'a> {
    Box(&'a WorkerBoxName),
    /// `exe` is the running coyote outside tests, which pass a script. `config_dir` is
    /// the owner's config dir, the one this stage resolves.
    Local {
        exe: PathBuf,
        config_dir: PathBuf,
        state_dir: &'a Path,
    },
}

/// Runs the launch stage from the session dir and returns the outcome status as its
/// stdout line. A failed run is an error, after its outcome and usage are written.
pub(super) fn run(run: &TaskRun) -> Result<String> {
    let session_dir =
        env::current_dir().context("Failed to read the session dir of the worker run")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let inner = match &run.isolation {
        Isolation::Box(name) => Inner::Box(name),
        Isolation::Local(state_dir) => Inner::Local {
            exe: env::current_exe().context("Failed to find the running coyote executable")?,
            config_dir: paths::config_dir(),
            state_dir,
        },
    };
    let outcome = launch(run, &session_dir, &inner, io::stdin().lock(), now)?;
    settle(&outcome, write_child_usage)
}

/// Records the outcome's usage with `write_usage`, then maps its status to the stage's
/// stdout line or error. The usage, and so the token debit the runs surfaces show, is
/// advisory: it is what the inner stage reported in its outcome, which nothing on the
/// host can check.
fn settle(
    outcome: &RunOutcome,
    write_usage: impl FnOnce(&model::RunUsage) -> Result<()>,
) -> Result<String> {
    if let Err(err) = write_usage(&host_usage(&outcome.usage)) {
        error!("{err:#}");
    }
    match outcome.status {
        RunOutcomeStatus::Answered => Ok("answered".to_string()),
        RunOutcomeStatus::Expired => Ok("expired".to_string()),
        RunOutcomeStatus::Failed => bail!("The worker run failed; its outcome says why."),
    }
}

/// Every outcome this returns is also on disk. One that does not come from the inner stage
/// is written before it starts or after it has exited, so the two never write together.
fn launch(
    run: &TaskRun,
    session_dir: &Path,
    inner: &Inner,
    stdin: impl Read,
    now: u64,
) -> Result<RunOutcome> {
    let task = &run.task;
    fresh_outcome_dir(session_dir, task)?;
    let plan = match RunPlan::read_capped(stdin) {
        Ok(plan) => plan,
        Err(err) => {
            warn!("The worker run plan was refused: {}", describe(&err));
            return write_outcome(session_dir, task, failed(PLAN_UNREADABLE.to_string()));
        }
    };
    if is_expired(plan.expires_at_secs, now) {
        let expired = launch_outcome(RunOutcomeStatus::Expired, String::new());
        return write_outcome(session_dir, task, expired);
    }
    if let Some(param) = plan
        .path_params
        .iter()
        .find_map(|(param, path)| confine_in(session_dir, path).is_err().then_some(param))
    {
        debug!("Path param `{param}` is outside the work area");
        return write_outcome(session_dir, task, failed(InvalidParams.to_string()));
    }
    let argv = WorkerRunInvocation::Exec(run.clone()).to_argv();
    let code = match run_inner(inner, session_dir, &argv, &plan.to_json()?) {
        Ok(code) => code,
        Err(err) => {
            warn!("The inner stage of the worker run did not run");
            debug!("{}", redact_hashes(&format!("{err:#}")));
            None
        }
    };
    match read_outcome(session_dir, task) {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            let why = err
                .as_ref()
                .map_or_else(|| "its outcome dir was replaced".to_string(), describe);
            warn!("The worker run left no outcome this coyote can read, exit code {code:?}: {why}");
            reclaim_outcome_file(session_dir, task)?;
            let content = unread_content(inner, err.as_ref());
            write_outcome(session_dir, task, failed(content))
        }
    }
}

pub(super) fn outcome_dir(session_dir: &Path, task: &WorkerTaskId) -> PathBuf {
    let mut dir = session_dir.join(outcome_rel_path(task));
    dir.pop();
    dir
}

pub(super) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn outcome_dir_is_real(session_dir: &Path, task: &WorkerTaskId) -> bool {
    is_real_dir(&session_dir.join(RUN_STATE_DIR)) && is_real_dir(&outcome_dir(session_dir, task))
}

/// Removes whatever is at `path` without following a link: a link or a file is unlinked,
/// a directory is removed with its contents.
fn remove_entry(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };
    removed.with_context(|| format!("Failed to remove '{}'", path.display()))
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir(path).with_context(|| format!("Failed to create '{}'", path.display()))
}

/// Makes the task's outcome dir a new, empty, real directory, so nothing left there
/// before the run is read as its outcome. The run state dir is replaced only when it is
/// not a real directory, since it holds the other tasks' dirs. Both take the umask, so an
/// in-box stage running as another user can write its outcome and pid file.
fn fresh_outcome_dir(session_dir: &Path, task: &WorkerTaskId) -> Result<()> {
    let state = session_dir.join(RUN_STATE_DIR);
    if !is_real_dir(&state) {
        remove_entry(&state)?;
        create_dir(&state)?;
    }
    let dir = outcome_dir(session_dir, task);
    remove_entry(&dir)?;
    create_dir(&dir)?;
    if !outcome_dir_is_real(session_dir, task) {
        bail!(
            "The outcome dir '{}' was replaced while it was created",
            dir.display()
        );
    }
    Ok(())
}

/// Clears the way for an error outcome. The task dir stays when it is a real directory,
/// since the in-box stage keeps its pid file there.
fn reclaim_outcome_file(session_dir: &Path, task: &WorkerTaskId) -> Result<()> {
    if outcome_dir_is_real(session_dir, task) {
        remove_entry(&session_dir.join(outcome_rel_path(task)))
    } else {
        fresh_outcome_dir(session_dir, task)
    }
}

/// `None` when the run state dir or the task dir is no longer a real directory. They are
/// checked right before the read, which opens only the last component no-follow; no
/// openat-style walk guards the parents in between.
fn read_outcome(
    session_dir: &Path,
    task: &WorkerTaskId,
) -> Result<RunOutcome, Option<ProtocolError>> {
    if !outcome_dir_is_real(session_dir, task) {
        return Err(None);
    }
    RunOutcome::read_from(&outcome_dir(session_dir, task)).map_err(Some)
}

fn write_outcome(
    session_dir: &Path,
    task: &WorkerTaskId,
    outcome: RunOutcome,
) -> Result<RunOutcome> {
    write_atomically(
        &session_dir.join(outcome_rel_path(task)),
        &outcome.to_json()?,
    )?;
    Ok(outcome)
}

fn launch_outcome(status: RunOutcomeStatus, content: String) -> RunOutcome {
    RunOutcome {
        v: PROTOCOL_VERSION,
        status,
        content,
        usage: RunUsage::default(),
        interaction_question: None,
    }
}

fn failed(content: String) -> RunOutcome {
    launch_outcome(RunOutcomeStatus::Failed, content)
}

/// The exit code of the inner stage, `None` when a signal ended it.
fn run_inner(inner: &Inner, cwd: &Path, argv: &[OsString], stdin: &[u8]) -> Result<Option<i32>> {
    match inner {
        Inner::Box(name) => {
            // The box's stdout may carry model text, so only its size is kept.
            let output = worker_box::exec(name, cwd, argv, stdin)?;
            debug!(
                "The worker box run printed {} byte(s) on stdout",
                output.stdout.len()
            );
            Ok(Some(output.code))
        }
        Inner::Local {
            exe,
            config_dir,
            state_dir,
        } => {
            let mut child = local_command(exe, config_dir, state_dir, cwd, argv)
                .spawn()
                .with_context(|| format!("Failed to start '{}'", exe.display()))?;
            let mut pipe = child
                .stdin
                .take()
                .context("The local worker run has no stdin pipe")?;
            // The plan is written from another thread while this one waits, so a child
            // that exits without reading it all cannot block the launch.
            let status = thread::scope(|scope| {
                let writer = scope.spawn(move || pipe.write_all(stdin));
                let status = child.wait();
                if let Ok(Err(err)) = writer.join() {
                    debug!("The local worker run did not read all of its plan: {err}");
                }
                status
            })
            .context("Failed to wait for the local worker run")?;
            Ok(status.code())
        }
    }
}

/// The exec stage as a local coyote: it reads the owner's config dir, while its cache dir
/// and every global-scope sessions dir are under the session's state dir
/// (`paths::worker_run_state_dir`), so it never sees or writes the owner's sessions. A
/// sessions dir override it would inherit is dropped; nothing else is added to the
/// environment. It stays in the launch stage's process group: the runs wrapper starts the
/// launch stage in a group of its own (`process_group(0)` in `src/runs/exec.rs`) and
/// `stop_child` there signals that whole group with `killpg`.
fn local_command(
    exe: &Path,
    config_dir: &Path,
    state_dir: &Path,
    cwd: &Path,
    argv: &[OsString],
) -> Command {
    let mut command = Command::new(exe);
    command
        .args(argv)
        .current_dir(cwd)
        .env(get_env_name("config_dir"), config_dir)
        .env(get_env_name("cache_dir"), state_dir)
        .env(get_env_name("worker_state_dir"), state_dir)
        .env_remove(get_env_name("sessions_dir"))
        .stdin(Stdio::piped());
    command
}

/// The outcome content when the inner stage left none this coyote can read. It names
/// what to change and never carries text from the outcome file.
fn unread_content(inner: &Inner, err: Option<&ProtocolError>) -> String {
    match (inner, err) {
        (Inner::Box(_), Some(ProtocolError::VersionMismatch { expected, found })) => format!(
            "The worker's box left a run outcome in worker run protocol {found}, but this coyote speaks protocol {expected}. {BOX_FIX}"
        ),
        (Inner::Box(_), _) => format!(
            "The worker's box did not leave a run outcome this coyote can read, so its coyote does not speak worker run protocol {PROTOCOL_VERSION}. {BOX_FIX}"
        ),
        (Inner::Local { .. }, Some(ProtocolError::VersionMismatch { expected, found })) => {
            format!(
                "The worker's local run left a run outcome in worker run protocol {found}, but this coyote speaks protocol {expected}."
            )
        }
        (Inner::Local { .. }, _) => format!(
            "The worker's local run did not leave a run outcome this coyote can read, so the coyote it ran does not speak worker run protocol {PROTOCOL_VERSION}."
        ),
    }
}

/// Host-side detail for a log line. A malformed document is never shown, since serde's
/// message quotes the document.
fn describe(err: &ProtocolError) -> String {
    match err {
        ProtocolError::VersionMismatch { expected, found } => {
            format!("protocol version {found}, not {expected}")
        }
        ProtocolError::Malformed(err) => {
            debug!(
                "The worker-run document fails as {:?} at line {}, column {}",
                err.classify(),
                err.line(),
                err.column()
            );
            "not a valid document".to_string()
        }
        ProtocolError::Unreadable { source, .. } | ProtocolError::Stdin(source) => {
            redact_hashes(&source.to_string())
        }
    }
}

fn host_usage(usage: &RunUsage) -> model::RunUsage {
    model::RunUsage {
        turns: usage.turns,
        tool_calls: usage.tool_calls,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_input_tokens: usage.cache_read_input_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        cost_usd: usage.cost_usd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::area::WorkArea;
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    const BOX: &str = "coyote-work-0123456789abcdef01234567";
    const SENTINEL: &str = "LAUNCH_STAGE_SENTINEL";

    fn task() -> WorkerTaskId {
        WorkerTaskId::parse("t1").unwrap()
    }

    #[test]
    fn the_forwarded_argv_carries_only_flags_ids_and_dirs() {
        let state = PathBuf::from("/state/abc");
        for (isolation, tail) in [
            (
                Isolation::Box(WorkerBoxName::parse(BOX).unwrap()),
                ["--worker-box", BOX],
            ),
            (
                Isolation::Local(state.clone()),
                ["--worker-local", "/state/abc"],
            ),
        ] {
            let argv = WorkerRunInvocation::Exec(TaskRun {
                task: task(),
                isolation,
            })
            .to_argv();
            let expected: Vec<OsString> = ["--worker-run=exec", "--worker-task", "t1"]
                .into_iter()
                .chain(tail)
                .map(OsString::from)
                .collect();
            assert_eq!(argv, expected);
        }
    }

    #[test]
    fn the_outcome_dir_is_the_work_area_outcome_dir() {
        let identity = parse_hash("0123456789abcdef0123456789abcdef").unwrap();
        let destination = parse_hash("00112233445566778899aabbccddeeff").unwrap();
        let session = WorkSessionKey::new(&identity, &destination, "thread", IsolationKind::Box);
        let area = WorkArea::new(Path::new("/work"), &identity, &session);
        assert_eq!(
            outcome_dir(area.session_dir(), &task()),
            area.outcome_dir(&task())
        );
    }

    #[test]
    fn the_local_command_adds_only_the_owner_config_and_state_dirs_and_no_wrapper_flag() {
        let state = PathBuf::from("/state/abc");
        let config = PathBuf::from("/owner/config");
        let argv = WorkerRunInvocation::Exec(TaskRun {
            task: task(),
            isolation: Isolation::Local(state.clone()),
        })
        .to_argv();
        let command = local_command(
            Path::new("/bin/coyote"),
            &config,
            &state,
            Path::new("/session"),
            &argv,
        );
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(
            args,
            argv.iter().map(OsString::as_os_str).collect::<Vec<_>>()
        );
        assert!(!args.contains(&OsStr::new("--runs-child-of")));
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();
        assert_eq!(
            envs,
            BTreeMap::from([
                (OsStr::new("COYOTE_CACHE_DIR"), Some(state.as_os_str())),
                (OsStr::new("COYOTE_CONFIG_DIR"), Some(config.as_os_str())),
                (OsStr::new("COYOTE_SESSIONS_DIR"), None),
                (
                    OsStr::new("COYOTE_WORKER_STATE_DIR"),
                    Some(state.as_os_str())
                ),
            ])
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/session")));
    }

    #[test]
    fn a_box_without_a_readable_outcome_names_the_image_or_kit_to_change() {
        let name = WorkerBoxName::parse(BOX).unwrap();
        let inner = Inner::Box(&name);
        let missing = unread_content(&inner, None);
        assert!(missing.contains("worker run protocol 1"), "{missing}");
        assert!(missing.contains("box image or sandbox kit"), "{missing}");
        let mismatch = unread_content(
            &inner,
            Some(&ProtocolError::VersionMismatch {
                expected: 1,
                found: 2,
            }),
        );
        assert!(mismatch.contains("protocol 2"), "{mismatch}");
        assert!(mismatch.contains("box image or sandbox kit"), "{mismatch}");
    }

    #[test]
    fn a_malformed_document_is_described_without_its_text() {
        let err =
            RunOutcome::from_json(format!("{{\"v\":1,\"{SENTINEL}\":1}}").as_bytes()).unwrap_err();
        assert!(matches!(err, ProtocolError::Malformed(_)));
        assert_eq!(describe(&err), "not a valid document");
    }

    #[test]
    fn host_usage_maps_every_field() {
        let usage = RunUsage {
            turns: 2,
            tool_calls: 3,
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: Some(5),
            cost_usd: Some(0.25),
        };
        assert_eq!(
            host_usage(&usage),
            model::RunUsage {
                turns: 2,
                tool_calls: 3,
                input_tokens: Some(100),
                output_tokens: Some(20),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: Some(5),
                cost_usd: Some(0.25),
            }
        );
    }

    /// Each test starts a shell script as the inner stage, in place of the coyote binary.
    #[cfg(unix)]
    mod spawned {
        use super::*;
        use crate::mesh::test_support::TempDir;
        use crate::runs::exec::write_usage_for;
        use crate::runs::model::RunId;
        use crate::runs::paths::RunsPaths;
        use crate::runs::records;
        use crate::worker_run::protocol::{
            InteractionPolicy, OUTCOME_FILE_MAX_BYTES, PLAN_MAX_BYTES, Step,
        };
        use std::os::unix::fs::{PermissionsExt, symlink};

        const NOW: u64 = 1_700_000_000;

        struct Fixture {
            tmp: TempDir,
            session: PathBuf,
            state: PathBuf,
            config: PathBuf,
        }

        impl Fixture {
            fn new(tag: &str) -> Self {
                let tmp = TempDir::new(tag);
                let session = tmp.path.join("session");
                let state = tmp.path.join("state");
                let config = tmp.path.join("config");
                for dir in [&session, &state, &config] {
                    fs::create_dir_all(dir).unwrap();
                }
                Self {
                    tmp,
                    session,
                    state,
                    config,
                }
            }

            fn path(&self, name: &str) -> PathBuf {
                self.tmp.path.join(name)
            }

            fn outcome_file(&self) -> PathBuf {
                self.session.join(outcome_rel_path(&task()))
            }

            fn task_dir(&self) -> PathBuf {
                outcome_dir(&self.session, &task())
            }

            fn stub(&self, body: &str) -> PathBuf {
                let exe = self.path("stub.sh");
                fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
                fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
                exe
            }

            fn launch(&self, exe: PathBuf, stdin: &[u8]) -> RunOutcome {
                let run = TaskRun {
                    task: task(),
                    isolation: Isolation::Local(self.state.clone()),
                };
                let inner = Inner::Local {
                    exe,
                    config_dir: self.config.clone(),
                    state_dir: &self.state,
                };
                launch(&run, &self.session, &inner, stdin, NOW).unwrap()
            }

            fn on_disk(&self) -> RunOutcome {
                RunOutcome::read_from(&self.task_dir()).unwrap()
            }
        }

        fn quoted(path: &Path) -> String {
            format!("'{}'", path.display())
        }

        fn plan(expires_at_secs: Option<u64>) -> RunPlan {
            RunPlan {
                v: PROTOCOL_VERSION,
                profile: "review".to_string(),
                steps: vec![Step::Prompt {
                    text: SENTINEL.to_string(),
                }],
                session: "w-0123456789abcdef01234567".to_string(),
                interaction: InteractionPolicy::Deny,
                expires_at_secs,
                path_params: BTreeMap::new(),
            }
        }

        fn answered() -> RunOutcome {
            RunOutcome {
                v: PROTOCOL_VERSION,
                status: RunOutcomeStatus::Answered,
                content: "Looks good.".to_string(),
                usage: RunUsage {
                    turns: 2,
                    tool_calls: 3,
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: Some(5),
                    cost_usd: Some(0.25),
                },
                interaction_question: None,
            }
        }

        fn assert_unread_by_local(outcome: &RunOutcome, case: &str) {
            assert_eq!(outcome.status, RunOutcomeStatus::Failed, "{case}");
            assert!(
                outcome
                    .content
                    .contains("local run did not leave a run outcome this coyote can read"),
                "{case}: {}",
                outcome.content
            );
            assert!(
                outcome.content.contains("worker run protocol 1"),
                "{case}: {}",
                outcome.content
            );
            assert_eq!(outcome.usage, RunUsage::default(), "{case}");
        }

        #[test]
        fn an_expired_plan_is_expired_without_starting_the_inner_stage() {
            let fixture = Fixture::new("launch-expired");
            let marker = fixture.path("started");
            let exe = fixture.stub(&format!("touch {}", quoted(&marker)));

            let outcome = fixture.launch(exe, &plan(Some(NOW - 1)).to_json().unwrap());

            assert_eq!(outcome.status, RunOutcomeStatus::Expired);
            assert_eq!(outcome.content, "");
            assert!(!marker.exists());
            assert_eq!(fixture.on_disk(), outcome);
        }

        #[test]
        fn a_local_run_gets_the_plan_on_stdin_and_its_outcome_is_read_back() {
            let fixture = Fixture::new("launch-local");
            let source = fixture.path("answer.json");
            fs::write(&source, answered().to_json().unwrap()).unwrap();
            let captured = fixture.path("stdin.json");
            let args = fixture.path("args.txt");
            let seen_env = fixture.path("env.txt");
            let exe = fixture.stub(&format!(
                "cat > {captured}\n\
                 printf '%s\\n' \"$@\" > {args}\n\
                 printf '%s\\n%s\\n%s\\n%s\\n' \"$(pwd -P)\" \"$COYOTE_CONFIG_DIR\" \"$COYOTE_CACHE_DIR\" \"$COYOTE_WORKER_STATE_DIR\" > {seen_env}\n\
                 cp {source} {outcome}",
                captured = quoted(&captured),
                args = quoted(&args),
                seen_env = quoted(&seen_env),
                source = quoted(&source),
                outcome = quoted(&fixture.outcome_file()),
            ));

            let outcome = fixture.launch(exe, &plan(Some(NOW)).to_json().unwrap());

            assert_eq!(outcome, answered());
            assert_eq!(
                RunPlan::from_json(&fs::read(&captured).unwrap()).unwrap(),
                plan(Some(NOW))
            );
            let args = fs::read_to_string(&args).unwrap();
            assert_eq!(
                args,
                format!(
                    "--worker-run=exec\n--worker-task\nt1\n--worker-local\n{}\n",
                    fixture.state.display()
                )
            );
            assert!(!args.contains(SENTINEL), "{args}");
            assert_eq!(
                fs::read_to_string(&seen_env).unwrap(),
                format!(
                    "{}\n{}\n{}\n{}\n",
                    fixture.session.display(),
                    fixture.config.display(),
                    fixture.state.display(),
                    fixture.state.display()
                )
            );

            let paths = RunsPaths::under(&fixture.tmp.path);
            let line = settle(&outcome, |usage| write_usage_for(&paths, RunId(7), usage)).unwrap();
            assert_eq!(line, "answered");
            assert_eq!(
                records::read_usage(&paths, RunId(7)).unwrap(),
                Some(model::RunUsage {
                    turns: 2,
                    tool_calls: 3,
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: Some(5),
                    cost_usd: Some(0.25),
                })
            );
        }

        #[test]
        fn a_symlinked_oversized_or_non_strict_outcome_is_an_error_outcome() {
            let mut oversized = answered().to_json().unwrap();
            oversized.resize(OUTCOME_FILE_MAX_BYTES as usize + 1, b' ');
            let mut extra = serde_json::to_value(answered()).unwrap();
            extra["extra"] = 1.into();
            for (case, bytes, verb) in [
                ("symlink", answered().to_json().unwrap(), "ln -s"),
                ("oversized", oversized, "cp"),
                ("extra field", serde_json::to_vec(&extra).unwrap(), "cp"),
            ] {
                let fixture = Fixture::new("launch-hostile");
                let source = fixture.path("planted.json");
                fs::write(&source, &bytes).unwrap();
                let exe = fixture.stub(&format!(
                    "cat > /dev/null\n{verb} {} {}",
                    quoted(&source),
                    quoted(&fixture.outcome_file())
                ));

                let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

                assert_unread_by_local(&outcome, case);
                let on_disk = fs::symlink_metadata(fixture.outcome_file()).unwrap();
                assert!(on_disk.is_file(), "{case}");
                assert_eq!(fixture.on_disk(), outcome, "{case}");
                assert_eq!(fs::read(&source).unwrap(), bytes, "{case}");
            }
        }

        #[test]
        fn an_outcome_of_another_version_names_both_versions() {
            let fixture = Fixture::new("launch-version");
            let source = fixture.path("v2.json");
            let mut v2 = serde_json::to_value(answered()).unwrap();
            v2["v"] = 2.into();
            fs::write(&source, serde_json::to_vec(&v2).unwrap()).unwrap();
            let exe = fixture.stub(&format!(
                "cat > /dev/null\ncp {} {}",
                quoted(&source),
                quoted(&fixture.outcome_file())
            ));

            let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

            assert_eq!(outcome.status, RunOutcomeStatus::Failed);
            assert!(
                outcome.content.contains("protocol 2")
                    && outcome.content.contains("speaks protocol 1"),
                "{}",
                outcome.content
            );
        }

        #[test]
        fn content_planted_before_the_run_is_never_read_as_its_outcome() {
            type Plant = fn(&Fixture, &Path);
            let cases: [(&str, Plant); 3] = [
                ("symlinked task dir", |fixture, outside| {
                    fs::create_dir_all(fixture.session.join(RUN_STATE_DIR)).unwrap();
                    symlink(outside, fixture.task_dir()).unwrap();
                }),
                ("file at the task dir", |fixture, _| {
                    fs::create_dir_all(fixture.session.join(RUN_STATE_DIR)).unwrap();
                    fs::write(fixture.task_dir(), answered().to_json().unwrap()).unwrap();
                }),
                ("symlinked run state dir", |fixture, outside| {
                    let parent = outside.parent().unwrap();
                    fs::rename(outside, parent.join("t1")).unwrap();
                    symlink(parent, fixture.session.join(RUN_STATE_DIR)).unwrap();
                }),
            ];
            for (case, plant) in cases {
                let fixture = Fixture::new("launch-planted");
                let outside = fixture.path("outside").join("task");
                fs::create_dir_all(&outside).unwrap();
                let planted = answered().to_json().unwrap();
                fs::write(outside.join("outcome.json"), &planted).unwrap();
                plant(&fixture, &outside);
                let exe = fixture.stub("cat > /dev/null");

                let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

                assert_unread_by_local(&outcome, case);
                assert!(is_real_dir(&fixture.session.join(RUN_STATE_DIR)), "{case}");
                assert!(is_real_dir(&fixture.task_dir()), "{case}");
                assert_eq!(fixture.on_disk(), outcome, "{case}");
                let left: Vec<Vec<u8>> = fs::read_dir(fixture.path("outside"))
                    .unwrap()
                    .map(|entry| fs::read(entry.unwrap().path().join("outcome.json")).unwrap())
                    .collect();
                assert_eq!(left, vec![planted], "{case}");
            }
        }

        #[test]
        fn a_stale_task_dir_is_recreated_empty_before_the_inner_stage_starts() {
            let fixture = Fixture::new("launch-stale");
            fs::create_dir_all(fixture.task_dir()).unwrap();
            fs::write(fixture.outcome_file(), answered().to_json().unwrap()).unwrap();
            fs::write(fixture.task_dir().join("pid"), "41\n").unwrap();
            let listing = fixture.path("listing.txt");
            let exe = fixture.stub(&format!(
                "cat > /dev/null\nls -A {} > {}",
                quoted(&fixture.task_dir()),
                quoted(&listing)
            ));

            let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

            assert_eq!(fs::read_to_string(&listing).unwrap(), "");
            assert_unread_by_local(&outcome, "stale task dir");
            assert_ne!(outcome, answered());
            assert_eq!(fixture.on_disk(), outcome);
        }

        #[test]
        fn the_task_dir_the_inner_stage_wrote_into_is_kept_after_a_failed_run() {
            let fixture = Fixture::new("launch-pid");
            let pid = fixture.task_dir().join("pid");
            let exe = fixture.stub(&format!("cat > /dev/null\necho 42 > {}", quoted(&pid)));

            let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

            assert_unread_by_local(&outcome, "no outcome");
            assert_eq!(fs::read_to_string(&pid).unwrap(), "42\n");
        }

        #[test]
        fn an_unreadable_plan_fails_without_starting_the_inner_stage_or_echoing_it() {
            for (case, stdin) in [
                (
                    "malformed",
                    format!("{{\"v\":1,\"profile\":\"{SENTINEL}").into_bytes(),
                ),
                ("oversized", vec![b' '; PLAN_MAX_BYTES as usize + 1]),
            ] {
                let fixture = Fixture::new("launch-bad-plan");
                let marker = fixture.path("started");
                let exe = fixture.stub(&format!("touch {}", quoted(&marker)));

                let outcome = fixture.launch(exe, &stdin);

                assert_eq!(outcome.status, RunOutcomeStatus::Failed, "{case}");
                assert_eq!(outcome.content, PLAN_UNREADABLE, "{case}");
                assert!(!marker.exists(), "{case}");
                assert_eq!(fixture.on_disk(), outcome, "{case}");
            }
        }

        #[test]
        fn a_path_param_that_left_the_work_area_fails_without_starting_the_inner_stage() {
            let fixture = Fixture::new("launch-path-param");
            let outside = fixture.path("outside");
            fs::create_dir_all(&outside).unwrap();
            symlink(&outside, fixture.session.join("data")).unwrap();
            let marker = fixture.path("started");
            let exe = fixture.stub(&format!("touch {}", quoted(&marker)));
            let mut plan = plan(None);
            plan.path_params
                .insert("src".to_string(), "data/in.csv".to_string());

            let outcome = fixture.launch(exe, &plan.to_json().unwrap());

            assert_eq!(outcome.status, RunOutcomeStatus::Failed);
            assert_eq!(outcome.content, InvalidParams.to_string());
            assert!(!marker.exists());
        }

        #[test]
        fn an_outcome_dir_swapped_for_a_link_during_the_run_is_not_read() {
            let fixture = Fixture::new("launch-swapped");
            let outside = fixture.path("outside");
            let outside_task = outside.join("t1");
            fs::create_dir_all(&outside_task).unwrap();
            let planted = answered().to_json().unwrap();
            fs::write(outside_task.join("outcome.json"), &planted).unwrap();
            let state_dir = fixture.session.join(RUN_STATE_DIR);
            for (case, swapped, target) in [
                ("task dir", fixture.task_dir(), &outside_task),
                ("run state dir", state_dir.clone(), &outside),
            ] {
                let exe = fixture.stub(&format!(
                    "cat > /dev/null\nrm -rf {swapped}\nln -s {target} {swapped}",
                    swapped = quoted(&swapped),
                    target = quoted(target),
                ));

                let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

                assert_unread_by_local(&outcome, case);
                assert!(is_real_dir(&state_dir), "{case}");
                assert!(is_real_dir(&fixture.task_dir()), "{case}");
                assert_eq!(fixture.on_disk(), outcome, "{case}");
                assert_eq!(
                    fs::read(outside_task.join("outcome.json")).unwrap(),
                    planted,
                    "{case}"
                );
            }
        }

        /// The outcome dir is new for each run, so an outcome in it can only come from the
        /// inner stage, whatever its exit code.
        #[test]
        fn an_answered_outcome_stands_when_the_inner_stage_then_exits_non_zero() {
            let fixture = Fixture::new("launch-exit");
            let source = fixture.path("answer.json");
            fs::write(&source, answered().to_json().unwrap()).unwrap();
            let exe = fixture.stub(&format!(
                "cat > /dev/null\ncp {} {}\nexit 3",
                quoted(&source),
                quoted(&fixture.outcome_file())
            ));

            let outcome = fixture.launch(exe, &plan(None).to_json().unwrap());

            assert_eq!(outcome, answered());
        }

        #[test]
        fn a_failed_outcome_is_an_error_after_its_usage_is_written() {
            let tmp = TempDir::new("launch-settle-failed");
            let paths = RunsPaths::under(&tmp.path);

            let err = settle(&failed("no".to_string()), |usage| {
                write_usage_for(&paths, RunId(7), usage)
            })
            .unwrap_err();

            assert_eq!(err.to_string(), "The worker run failed; its outcome says why.");
            assert_eq!(
                records::read_usage(&paths, RunId(7)).unwrap(),
                Some(model::RunUsage::default())
            );
        }
    }
}
