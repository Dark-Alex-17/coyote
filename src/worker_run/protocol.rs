//! The versioned contract between the coyote that starts a work task and the coyote that
//! runs it: the run plan read from stdin, the run outcome left in a file, and the
//! arguments that select the stage.

use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::RUN_STATE_DIR;
use crate::mesh::work::isolation::{Isolation, WorkerBoxName};
use crate::mesh::{CappedReadError, read_capped_nofollow};

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Bumped on any change a coyote of the previous version would misread, so a box running
/// an older or newer coyote is refused by name instead of half-understood.
pub(crate) const PROTOCOL_VERSION: u32 = 1;

pub(crate) const OUTCOME_FILE_MAX_BYTES: u64 = 64 * 1024;

/// One peer message is at most 128 KiB (`MAX_FETCHED_MESSAGE_BYTES`) and its content at
/// most 4000 characters, so twice the message cap leaves room for the profile's templates.
pub(crate) const PLAN_MAX_BYTES: u64 = 256 * 1024;

const OUTCOME_FILE_NAME: &str = "outcome.json";

const TASK_ID_MAX_BYTES: usize = 64;

const RUN_FLAG: &str = "--worker-run";
const TASK_FLAG: &str = "--worker-task";
const BOX_FLAG: &str = "--worker-box";
const LOCAL_FLAG: &str = "--worker-local";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunPlan {
    pub(crate) v: u32,
    pub(crate) profile: String,
    pub(crate) steps: Vec<Step>,
    /// The work session the executor resumes, or creates when it does not exist yet.
    pub(crate) session: String,
    pub(crate) interaction: InteractionPolicy,
    /// Unix seconds after which the task must not start; `null` means it never expires.
    /// The key itself is required, so a plan that forgot it fails instead of never expiring.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) expires_at_secs: Option<u64>,
    /// Each path param the profile declared and the task set, by name, as its `/`-joined
    /// path relative to the session directory. The launch stage confines each one again
    /// right before the run starts, since the tree may have changed since rendering.
    pub(crate) path_params: BTreeMap<String, String>,
}

/// A run never blocks on human input: a request for it is denied and the question ends
/// the run, to be carried back in the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InteractionPolicy {
    Deny,
}

/// One step with every substitution already applied; the profile compiler owns which
/// command verbs may appear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Step {
    Prompt {
        text: String,
    },
    /// `verb` is the dot-command name without its dot, e.g. `agent`.
    Command {
        verb: String,
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunOutcome {
    pub(crate) v: u32,
    pub(crate) status: RunOutcomeStatus,
    /// The last model text, followed by the question when one ended the run.
    pub(crate) content: String,
    pub(crate) usage: RunUsage,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) interaction_question: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunOutcomeStatus {
    Answered,
    Failed,
    /// The launch stage found the task past `expires_at_secs` and did not start it.
    Expired,
}

/// The same fields as the host's run usage record, kept separate so this contract does
/// not move when that record does; the launch stage maps one onto the other field for
/// field.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunUsage {
    pub(crate) turns: u64,
    pub(crate) tool_calls: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) input_tokens: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) output_tokens: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) cache_read_input_tokens: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) cache_creation_input_tokens: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) cost_usd: Option<f64>,
}

/// Why a plan or an outcome could not be taken. Callers fail the run on every one.
#[derive(Debug)]
pub(crate) enum ProtocolError {
    VersionMismatch {
        expected: u32,
        found: u32,
    },
    Malformed(serde_json::Error),
    Unreadable {
        path: PathBuf,
        source: CappedReadError,
    },
    Stdin(CappedReadError),
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { expected, found } => write!(
                f,
                "The worker run speaks protocol version {found} but this coyote speaks version {expected}, so the box runs a different coyote. Update the box image or sandbox kit to match this coyote."
            ),
            Self::Malformed(err) => write!(f, "The worker-run document is not valid: {err}"),
            Self::Unreadable { path, source } => write!(
                f,
                "Failed to read the worker-run outcome '{}': {source}",
                path.display()
            ),
            Self::Stdin(source) => {
                write!(f, "Failed to read the worker-run plan from stdin: {source}")
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::VersionMismatch { .. } => None,
            Self::Malformed(err) => Some(err),
            Self::Unreadable { source, .. } | Self::Stdin(source) => Some(source),
        }
    }
}

/// Reads only `v`, ignoring every other field, so a document from another version is
/// reported as a mismatch even when it carries fields this version does not know.
#[derive(Deserialize)]
struct VersionProbe {
    v: u32,
}

fn from_versioned_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtocolError> {
    let probe: VersionProbe = serde_json::from_slice(bytes).map_err(ProtocolError::Malformed)?;
    if probe.v != PROTOCOL_VERSION {
        return Err(ProtocolError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            found: probe.v,
        });
    }
    serde_json::from_slice(bytes).map_err(ProtocolError::Malformed)
}

impl RunPlan {
    pub(crate) fn from_json(bytes: &[u8]) -> Result<Self, ProtocolError> {
        from_versioned_json(bytes)
    }

    /// Reads at most `PLAN_MAX_BYTES` from `input`, so a plan larger than that is
    /// refused without being buffered whole.
    pub(crate) fn read_capped(input: impl Read) -> Result<Self, ProtocolError> {
        let mut bytes = Vec::new();
        input
            .take(PLAN_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| ProtocolError::Stdin(CappedReadError::Io(err)))?;
        if bytes.len() as u64 > PLAN_MAX_BYTES {
            return Err(ProtocolError::Stdin(CappedReadError::TooLarge {
                cap: PLAN_MAX_BYTES,
            }));
        }
        Self::from_json(&bytes)
    }

    pub(crate) fn to_json(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).context("Failed to serialize the worker-run plan")?;
        if bytes.len() as u64 > PLAN_MAX_BYTES {
            bail!(
                "The worker-run plan is {} bytes, over the {PLAN_MAX_BYTES}-byte limit the launch stage reads.",
                bytes.len()
            );
        }
        Ok(bytes)
    }
}

impl RunOutcome {
    pub(crate) fn from_json(bytes: &[u8]) -> Result<Self, ProtocolError> {
        from_versioned_json(bytes)
    }

    pub(crate) fn to_json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).context("Failed to serialize the worker-run outcome")
    }

    /// Reads `outcome.json` from `dir`, the directory that holds it. The box writes that
    /// file, so a link is refused rather than followed and the size is capped.
    pub(crate) fn read_from(dir: &Path) -> Result<Self, ProtocolError> {
        let path = dir.join(OUTCOME_FILE_NAME);
        let bytes = read_capped_nofollow(&path, OUTCOME_FILE_MAX_BYTES)
            .map_err(|source| ProtocolError::Unreadable { path, source })?;
        Self::from_json(&bytes)
    }
}

/// Where a task's outcome lives, relative to the session directory.
pub(crate) fn outcome_rel_path(task: &WorkerTaskId) -> PathBuf {
    Path::new(RUN_STATE_DIR)
        .join(task.as_segment())
        .join(OUTCOME_FILE_NAME)
}

/// A task id in the peer message-id alphabet without `:`. It names a directory under the
/// session directory, so it must also be a one-segment wire path: that refuses `.`, `..`,
/// a trailing dot and Windows device names on every platform.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WorkerTaskId(WirePath);

impl WorkerTaskId {
    pub(crate) fn parse(id: &str) -> Result<Self> {
        let in_alphabet = id.len() <= TASK_ID_MAX_BYTES
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        let Some(segment) = WirePath::parse_segment(id).filter(|_| in_alphabet) else {
            bail!(
                "A worker task id is 1 to {TASK_ID_MAX_BYTES} characters from [0-9A-Za-z_.-], not only dots, not ending in `.`, and not a Windows device name such as CON or COM0; refusing {id:?}."
            );
        };
        Ok(Self(segment))
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The id as one path component, to join onto a directory.
    pub(crate) fn as_segment(&self) -> PathBuf {
        self.0.to_relative_path()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerRunStage {
    Launch,
    Exec,
    Probe,
}

impl WorkerRunStage {
    pub(crate) fn parse(stage: &str) -> Result<Self> {
        match stage {
            "launch" => Ok(Self::Launch),
            "exec" => Ok(Self::Exec),
            "probe" => Ok(Self::Probe),
            _ => bail!("A worker-run stage is launch, exec or probe; refusing {stage:?}."),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Exec => "exec",
            Self::Probe => "probe",
        }
    }
}

/// The task a launch or exec stage runs and where it runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskRun {
    pub(crate) task: WorkerTaskId,
    pub(crate) isolation: Isolation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerRunInvocation {
    Probe,
    Launch(TaskRun),
    Exec(TaskRun),
}

impl WorkerRunInvocation {
    pub(crate) fn stage(&self) -> WorkerRunStage {
        match self {
            Self::Probe => WorkerRunStage::Probe,
            Self::Launch(_) => WorkerRunStage::Launch,
            Self::Exec(_) => WorkerRunStage::Exec,
        }
    }

    pub(crate) fn task(&self) -> Option<&WorkerTaskId> {
        match self {
            Self::Probe => None,
            Self::Launch(run) | Self::Exec(run) => Some(&run.task),
        }
    }

    pub(crate) fn to_argv(&self) -> Vec<OsString> {
        let mut argv = vec![OsString::from(format!(
            "{RUN_FLAG}={}",
            self.stage().as_str()
        ))];
        if let Self::Launch(run) | Self::Exec(run) = self {
            argv.extend([TASK_FLAG.into(), run.task.as_str().into()]);
            match &run.isolation {
                Isolation::Box(name) => argv.extend([BOX_FLAG.into(), name.as_str().into()]),
                Isolation::Local(dir) => {
                    argv.extend([LOCAL_FLAG.into(), dir.clone().into_os_string()])
                }
            }
        }
        argv
    }

    /// `Ok(None)` when no worker-run flag is present. Otherwise `args` must be exactly the
    /// arguments `to_argv` writes, in any order; anything else is refused rather than
    /// guessed at. The caller strips the runs wrapper's own flags first, so `args` holds
    /// only the worker-run arguments.
    pub(crate) fn parse(args: &[OsString]) -> Result<Option<Self>> {
        if !args.iter().any(|arg| is_worker_flag(arg)) {
            return Ok(None);
        }
        let mut stage = None;
        let mut task = None;
        let mut isolation = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if let Some(value) = arg
                .as_encoded_bytes()
                .strip_prefix(format!("{RUN_FLAG}=").as_bytes())
            {
                let value = std::str::from_utf8(value)
                    .map_err(|_| anyhow!("{RUN_FLAG} was given a stage that is not UTF-8."))?;
                if stage.replace(WorkerRunStage::parse(value)?).is_some() {
                    bail!("{RUN_FLAG} was given more than once.");
                }
            } else if arg == RUN_FLAG {
                bail!("{RUN_FLAG} takes its stage after `=`, as in {RUN_FLAG}=exec.");
            } else if arg == TASK_FLAG {
                // A peer may send an id that starts with `-`, so the task value is not
                // screened for looking like a flag; `WorkerTaskId::parse` validates it.
                let value = args
                    .next()
                    .ok_or_else(|| anyhow!("{TASK_FLAG} requires a value."))?;
                let id = WorkerTaskId::parse(utf8(TASK_FLAG, value)?)?;
                if task.replace(id).is_some() {
                    bail!("{TASK_FLAG} was given more than once.");
                }
            } else if arg == BOX_FLAG {
                let name =
                    WorkerBoxName::parse(utf8(BOX_FLAG, flag_value(BOX_FLAG, args.next())?)?)?;
                set_isolation(&mut isolation, Isolation::Box(name))?;
            } else if arg == LOCAL_FLAG {
                let dir = Path::new(flag_value(LOCAL_FLAG, args.next())?);
                if !dir.is_absolute() || dir.components().any(|c| c == Component::ParentDir) {
                    bail!(
                        "{LOCAL_FLAG} takes an absolute state directory with no `..` component; refusing {dir:?}."
                    );
                }
                set_isolation(&mut isolation, Isolation::Local(dir.to_path_buf()))?;
            } else if let Some(flag) = [TASK_FLAG, BOX_FLAG, LOCAL_FLAG]
                .into_iter()
                .find(|flag| has_value_suffix(arg, flag))
            {
                bail!("{flag} takes its value as the next argument, not after `=`.");
            } else {
                bail!("{arg:?} is not a worker-run argument.");
            }
        }
        let stage = stage.ok_or_else(|| anyhow!("{RUN_FLAG}=<stage> is missing."))?;
        Ok(Some(match stage {
            WorkerRunStage::Probe => {
                if task.is_some() || isolation.is_some() {
                    bail!("{RUN_FLAG}=probe runs no task, so it takes no other argument.");
                }
                Self::Probe
            }
            WorkerRunStage::Launch => Self::Launch(task_run(task, isolation)?),
            WorkerRunStage::Exec => Self::Exec(task_run(task, isolation)?),
        }))
    }
}

fn task_run(task: Option<WorkerTaskId>, isolation: Option<Isolation>) -> Result<TaskRun> {
    let task = task.ok_or_else(|| anyhow!("{TASK_FLAG} <id> is missing."))?;
    let isolation =
        isolation.ok_or_else(|| anyhow!("One of {BOX_FLAG} or {LOCAL_FLAG} is missing."))?;
    Ok(TaskRun { task, isolation })
}

/// `--worker` alone is a different flag, so only the exact names, or a name followed by
/// `=`, count.
pub(crate) fn is_worker_flag(arg: &OsStr) -> bool {
    [RUN_FLAG, TASK_FLAG, BOX_FLAG, LOCAL_FLAG]
        .into_iter()
        .any(|flag| arg == flag || has_value_suffix(arg, flag))
}

fn has_value_suffix(arg: &OsStr, flag: &str) -> bool {
    arg.as_encoded_bytes()
        .strip_prefix(flag.as_bytes())
        .is_some_and(|rest| rest.starts_with(b"="))
}

fn flag_value<'a>(flag: &str, value: Option<&'a OsString>) -> Result<&'a OsStr> {
    let value = value.ok_or_else(|| anyhow!("{flag} requires a value."))?;
    if value.as_encoded_bytes().starts_with(b"--") {
        bail!("{flag} requires a value (got {value:?}, which looks like a flag).");
    }
    Ok(value)
}

fn utf8<'a>(flag: &str, value: &'a OsStr) -> Result<&'a str> {
    value
        .to_str()
        .ok_or_else(|| anyhow!("{flag} was given a value that is not UTF-8: {value:?}."))
}

fn set_isolation(slot: &mut Option<Isolation>, isolation: Isolation) -> Result<()> {
    if slot.replace(isolation).is_some() {
        bail!("Pass exactly one of {BOX_FLAG} or {LOCAL_FLAG}, once.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::fs;

    const BOX: &str = "coyote-work-0123456789abcdef01234567";

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn state_dir() -> PathBuf {
        std::env::temp_dir().join("work-state").join("abc")
    }

    fn plan(expires_at_secs: Option<u64>) -> RunPlan {
        RunPlan {
            v: PROTOCOL_VERSION,
            profile: "review".to_string(),
            steps: vec![
                Step::Prompt {
                    text: "Review the diff.".to_string(),
                },
                Step::Command {
                    verb: "agent".to_string(),
                    args: vec!["reviewer".to_string()],
                },
            ],
            session: "w-0123456789abcdef01234567".to_string(),
            interaction: InteractionPolicy::Deny,
            expires_at_secs,
            path_params: BTreeMap::from([("src".to_string(), "data/in.csv".to_string())]),
        }
    }

    fn outcome(status: RunOutcomeStatus, interaction_question: Option<String>) -> RunOutcome {
        RunOutcome {
            v: PROTOCOL_VERSION,
            status,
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
            interaction_question,
        }
    }

    fn outcome_json() -> serde_json::Value {
        serde_json::to_value(outcome(RunOutcomeStatus::Answered, None)).unwrap()
    }

    fn assert_malformed(result: Result<impl std::fmt::Debug, ProtocolError>, case: &str) {
        assert!(
            matches!(result, Err(ProtocolError::Malformed(_))),
            "{case}: {result:?}"
        );
    }

    #[test]
    fn the_protocol_version_is_pinned() {
        assert_eq!(PROTOCOL_VERSION, 1);
    }

    #[test]
    fn argv_round_trips_for_every_stage_and_isolation() {
        for id in ["01J9.task-1_b", "--abc", "-", "---", "--worker-box"] {
            let task = WorkerTaskId::parse(id).unwrap();
            for isolation in [
                Isolation::Box(WorkerBoxName::parse(BOX).unwrap()),
                Isolation::Local(state_dir()),
            ] {
                let run = TaskRun {
                    task: task.clone(),
                    isolation,
                };
                for inv in [
                    WorkerRunInvocation::Launch(run.clone()),
                    WorkerRunInvocation::Exec(run),
                ] {
                    let stage = inv.stage();
                    assert_eq!(WorkerRunStage::parse(stage.as_str()).unwrap(), stage);
                    assert_eq!(inv.task(), Some(&task));
                    assert_eq!(
                        WorkerRunInvocation::parse(&inv.to_argv()).unwrap(),
                        Some(inv)
                    );
                }
            }
        }
        let probe = WorkerRunInvocation::Probe;
        assert_eq!(
            WorkerRunStage::parse(probe.stage().as_str()).unwrap(),
            probe.stage()
        );
        assert_eq!(probe.task(), None);
        assert_eq!(
            WorkerRunInvocation::parse(&probe.to_argv()).unwrap(),
            Some(probe)
        );
    }

    #[test]
    fn to_argv_writes_the_stage_with_equals_and_values_as_separate_arguments() {
        let inv = WorkerRunInvocation::Exec(TaskRun {
            task: WorkerTaskId::parse("t1").unwrap(),
            isolation: Isolation::Box(WorkerBoxName::parse(BOX).unwrap()),
        });
        assert_eq!(
            inv.to_argv(),
            os(&[
                "--worker-run=exec",
                "--worker-task",
                "t1",
                "--worker-box",
                BOX
            ])
        );
    }

    #[test]
    fn to_argv_writes_only_the_stage_for_a_probe() {
        assert_eq!(
            WorkerRunInvocation::Probe.to_argv(),
            os(&["--worker-run=probe"])
        );
    }

    #[test]
    fn parse_accepts_the_arguments_in_any_order() {
        let parsed = WorkerRunInvocation::parse(&os(&[
            "--worker-box",
            BOX,
            "--worker-task",
            "t1",
            "--worker-run=launch",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            parsed,
            WorkerRunInvocation::Launch(TaskRun {
                task: WorkerTaskId::parse("t1").unwrap(),
                isolation: Isolation::Box(WorkerBoxName::parse(BOX).unwrap()),
            })
        );
    }

    #[test]
    fn parse_refuses_a_probe_that_names_a_task_or_an_isolation() {
        let local = state_dir().into_os_string().into_string().unwrap();
        for args in [
            &["--worker-run=probe", "--worker-task", "t1"][..],
            &["--worker-run=probe", "--worker-box", BOX],
            &["--worker-run=probe", "--worker-local", &local],
            &[
                "--worker-task",
                "t1",
                "--worker-box",
                BOX,
                "--worker-run=probe",
            ],
        ] {
            let err = WorkerRunInvocation::parse(&os(args))
                .unwrap_err()
                .to_string();
            assert!(err.contains("takes no other argument"), "{args:?}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_local_dir_round_trips() {
        use std::os::unix::ffi::OsStringExt;
        let dir = PathBuf::from(OsString::from_vec(b"/tmp/st\xffate".to_vec()));
        let inv = WorkerRunInvocation::Launch(TaskRun {
            task: WorkerTaskId::parse("t1").unwrap(),
            isolation: Isolation::Local(dir),
        });
        assert_eq!(
            WorkerRunInvocation::parse(&inv.to_argv()).unwrap(),
            Some(inv)
        );
    }

    #[cfg(unix)]
    #[test]
    fn parse_refuses_non_utf8_stage_task_and_box() {
        use std::os::unix::ffi::OsStringExt;
        let bad = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
        for args in [
            vec![
                bad(b"--worker-run=ex\xffec"),
                "--worker-task".into(),
                "t1".into(),
                "--worker-box".into(),
                BOX.into(),
            ],
            vec![
                "--worker-run=exec".into(),
                "--worker-task".into(),
                bad(b"t\xff1"),
                "--worker-box".into(),
                BOX.into(),
            ],
            vec![
                "--worker-run=exec".into(),
                "--worker-task".into(),
                "t1".into(),
                "--worker-box".into(),
                bad(b"coyote-work-\xff"),
            ],
        ] {
            let err = WorkerRunInvocation::parse(&args).unwrap_err().to_string();
            assert!(err.contains("not UTF-8"), "{args:?}: {err}");
        }
    }

    #[test]
    fn parse_ignores_an_argv_without_worker_run_flags() {
        for args in [
            os(&[]),
            os(&["--worker"]),
            os(&["--worker", "--model", "x"]),
            os(&["chat", "--worker-runner"]),
        ] {
            assert!(
                WorkerRunInvocation::parse(&args).unwrap().is_none(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn parse_refuses_malformed_or_partial_arguments() {
        let local = state_dir().into_os_string().into_string().unwrap();
        let cases: &[(&[&str], &str)] = &[
            (
                &["--worker-run=exec", "--worker-task", "t1"],
                "missing isolation",
            ),
            (&["--worker-run=exec", "--worker-box", BOX], "missing task"),
            (&["--worker-run=launch"], "launch alone"),
            (&["--worker-run=exec"], "exec alone"),
            (
                &["--worker-task", "t1", "--worker-box", BOX],
                "missing stage",
            ),
            (
                &["--worker-run", "--worker-task", "t1", "--worker-box", BOX],
                "stage without =",
            ),
            (
                &["--worker-run=", "--worker-task", "t1", "--worker-box", BOX],
                "empty stage",
            ),
            (
                &[
                    "--worker-run=run",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                ],
                "unknown stage",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                ],
                "duplicate stage",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-task",
                    "t2",
                    "--worker-box",
                    BOX,
                ],
                "duplicate task",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                    "--worker-box",
                    BOX,
                ],
                "duplicate box",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                    "--worker-local",
                    &local,
                ],
                "both isolations",
            ),
            (
                &["--worker-run=exec", "--worker-box", BOX, "--worker-task"],
                "missing task value",
            ),
            (
                &["--worker-run=exec", "--worker-task", "t1", "--worker-box"],
                "missing box value",
            ),
            (
                &["--worker-run=exec", "--worker-task", "t1", "--worker-local"],
                "missing local value",
            ),
            (
                &["--worker-run=exec", "--worker-task", "--worker-box", BOX],
                "flag-like task value leaves the box name stray",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    "--worker-task",
                ],
                "flag as box value",
            ),
            (
                &["--worker-run=exec", "--worker-task=t1", "--worker-box", BOX],
                "task = form",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    &format!("--worker-box={BOX}"),
                ],
                "box = form",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    &format!("--worker-local={local}"),
                ],
                "local = form",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                    "--",
                ],
                "separator",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                    "extra",
                ],
                "positional",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                    "--worker",
                ],
                "sibling flag",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "..",
                    "--worker-box",
                    BOX,
                ],
                "invalid task",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    "coyote-work-x",
                ],
                "invalid box",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-local",
                    "",
                ],
                "empty local",
            ),
            (
                &[
                    "--worker-run=exec",
                    "--worker-task",
                    "t1",
                    "--worker-local",
                    "state",
                ],
                "relative local",
            ),
        ];
        for (args, case) in cases {
            assert!(
                WorkerRunInvocation::parse(&os(args)).is_err(),
                "{case}: {args:?}"
            );
        }

        let dotted = state_dir().join("..").join("escape");
        let args = vec![
            OsString::from("--worker-run=exec"),
            "--worker-task".into(),
            "t1".into(),
            "--worker-local".into(),
            dotted.into_os_string(),
        ];
        let err = WorkerRunInvocation::parse(&args).unwrap_err().to_string();
        assert!(err.contains("no `..` component"), "{err}");
    }

    #[test]
    fn worker_task_ids_accept_only_the_message_id_alphabet() {
        for valid in ["t1", "01J9.task-1_b", ".hidden", &"a".repeat(64)] {
            assert_eq!(WorkerTaskId::parse(valid).unwrap().as_str(), valid);
        }
        for invalid in [
            "",
            ".",
            "..",
            "...",
            "a.",
            "C:",
            "t:x",
            "CON",
            "com1.txt",
            "a/b",
            "a\\b",
            "caf\u{e9}",
            "a b",
            &"a".repeat(65),
        ] {
            let err = WorkerTaskId::parse(invalid).unwrap_err().to_string();
            assert!(err.contains("[0-9A-Za-z_.-]"), "{invalid:?}: {err}");
        }
    }

    #[test]
    fn worker_task_ids_refuse_names_windows_would_reinterpret() {
        for refused in [
            "", "C:", "t:x", "a/b", "a\\b", "a\0b", ".", "..", "...", "....", "a.", "a ", "CON",
            "con", "Con.txt", "nul", "nul.txt", "PRN.json", "aux", "COM0", "COM1", "com9.log",
            "LPT0", "LPT1", "lpt9.a.b",
        ] {
            assert!(WorkerTaskId::parse(refused).is_err(), "{refused:?}");
        }
        for accepted in [
            "COM10",
            "LPT",
            "console",
            "nul1",
            "a.b",
            ".hidden",
            "-",
            "--abc",
            "01J9.task-1_b",
        ] {
            assert!(WorkerTaskId::parse(accepted).is_ok(), "{accepted:?}");
        }
    }

    fn joins_as_one_child(base: &Path, name: &str) -> bool {
        let joined = base.join(name);
        joined.parent() == Some(base) && joined.file_name() == Some(OsStr::new(name))
    }

    #[test]
    fn accepted_task_ids_stay_one_component_under_the_dir() {
        let base = state_dir();
        let long = "a".repeat(64);
        for id in [
            "t1",
            "COM10",
            "LPT",
            "console",
            "nul1",
            "a.b",
            ".hidden",
            "-",
            "--abc",
            "01J9.task-1_b",
            &long,
        ] {
            let task = WorkerTaskId::parse(id).unwrap();
            assert!(joins_as_one_child(&base, id), "{id:?}");
            let rel = outcome_rel_path(&task);
            let components: Vec<_> = rel.components().collect();
            assert_eq!(components.len(), 3, "{id:?}");
            assert!(
                components.iter().all(|c| matches!(c, Component::Normal(_))),
                "{id:?}"
            );
        }
    }

    #[test]
    fn every_short_accepted_task_id_joins_as_one_child() {
        let base = state_dir();
        let alphabet = ['a', '.', ':', '-', '/', '\\', ' ', 'C'];
        let mut names = vec![String::new()];
        for _ in 0..3 {
            names = names
                .iter()
                .flat_map(|prefix| {
                    alphabet.iter().map(move |c| {
                        let mut name = prefix.clone();
                        name.push(*c);
                        name
                    })
                })
                .chain(names.iter().cloned())
                .collect();
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 1 + 8 + 64 + 512);
        for name in names.iter().filter(|n| WorkerTaskId::parse(n).is_ok()) {
            assert!(joins_as_one_child(&base, name), "{name:?}");
        }
    }

    #[test]
    fn outcome_rel_path_is_pinned_and_stays_under_the_dir() {
        let task = WorkerTaskId::parse("t1").unwrap();
        let rel = outcome_rel_path(&task);
        assert_eq!(
            rel,
            Path::new(".coyote-work").join("t1").join("outcome.json")
        );
        let session = state_dir();
        assert!(session.join(&rel).starts_with(&session));
    }

    #[test]
    fn plans_round_trip_through_json() {
        for expires in [Some(1_700_000_000), None] {
            let plan = plan(expires);
            assert_eq!(RunPlan::from_json(&plan.to_json().unwrap()).unwrap(), plan);
        }
        let json = serde_json::to_value(plan(None)).unwrap();
        assert_eq!(json["interaction"], "deny");
        assert_eq!(json["steps"][0]["kind"], "prompt");
        assert_eq!(json["steps"][1]["kind"], "command");
        assert!(json["expires_at_secs"].is_null());
        assert_eq!(json["path_params"]["src"], "data/in.csv");
    }

    #[test]
    fn a_plan_without_path_params_is_refused() {
        let mut plan = serde_json::to_value(plan(None)).unwrap();
        plan.as_object_mut().unwrap().remove("path_params");
        assert_malformed(
            RunPlan::from_json(&serde_json::to_vec(&plan).unwrap()),
            "missing path_params",
        );
    }

    #[test]
    fn read_capped_takes_a_plan_of_exactly_the_cap_and_refuses_one_byte_more() {
        let mut bytes = plan(None).to_json().unwrap();
        bytes.resize(PLAN_MAX_BYTES as usize, b' ');
        assert_eq!(RunPlan::read_capped(&bytes[..]).unwrap(), plan(None));

        bytes.push(b' ');
        assert!(matches!(
            RunPlan::read_capped(&bytes[..]),
            Err(ProtocolError::Stdin(CappedReadError::TooLarge {
                cap: PLAN_MAX_BYTES
            }))
        ));
        assert_malformed(RunPlan::read_capped(&b"{\"v\":1"[..]), "truncated");
    }

    #[test]
    fn to_json_refuses_a_plan_the_launch_stage_would_not_read() {
        let mut big = plan(None);
        big.steps = vec![Step::Prompt {
            text: "x".repeat(PLAN_MAX_BYTES as usize),
        }];
        let err = big.to_json().unwrap_err().to_string();
        assert!(err.contains("byte limit"), "{err}");
    }

    #[test]
    fn outcomes_round_trip_through_json_with_every_status() {
        for (status, spelling) in [
            (RunOutcomeStatus::Answered, "answered"),
            (RunOutcomeStatus::Failed, "failed"),
            (RunOutcomeStatus::Expired, "expired"),
        ] {
            for question in [Some("Which branch?".to_string()), None] {
                let outcome = outcome(status, question);
                let bytes = outcome.to_json().unwrap();
                assert_eq!(RunOutcome::from_json(&bytes).unwrap(), outcome);
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(json["status"], spelling);
            }
        }
    }

    #[test]
    fn another_version_is_a_mismatch_even_with_unknown_fields() {
        let mut plan = serde_json::to_value(plan(None)).unwrap();
        let mut outcome = outcome_json();
        for doc in [&mut plan, &mut outcome] {
            doc["v"] = 2.into();
        }
        let mut plan_extra = plan.clone();
        plan_extra["new_field"] = true.into();
        let mut outcome_extra = outcome.clone();
        outcome_extra["new_field"] = true.into();

        for doc in [&plan, &plan_extra] {
            let bytes = serde_json::to_vec(doc).unwrap();
            assert!(matches!(
                RunPlan::from_json(&bytes),
                Err(ProtocolError::VersionMismatch {
                    expected: 1,
                    found: 2
                })
            ));
        }
        for doc in [&outcome, &outcome_extra] {
            let bytes = serde_json::to_vec(doc).unwrap();
            let err = RunOutcome::from_json(&bytes).unwrap_err();
            assert!(matches!(
                err,
                ProtocolError::VersionMismatch {
                    expected: 1,
                    found: 2
                }
            ));
            assert!(
                err.to_string()
                    .contains("Update the box image or sandbox kit")
            );
        }
    }

    #[test]
    fn documents_are_parsed_strictly() {
        let mut plan_extra = serde_json::to_value(plan(None)).unwrap();
        plan_extra["extra"] = 1.into();
        assert_malformed(
            RunPlan::from_json(&serde_json::to_vec(&plan_extra).unwrap()),
            "plan field",
        );

        let mut step_extra = serde_json::to_value(plan(None)).unwrap();
        step_extra["steps"][0]["extra"] = 1.into();
        assert_malformed(
            RunPlan::from_json(&serde_json::to_vec(&step_extra).unwrap()),
            "step field",
        );

        let mut outcome_extra = outcome_json();
        outcome_extra["extra"] = 1.into();
        assert_malformed(
            RunOutcome::from_json(&serde_json::to_vec(&outcome_extra).unwrap()),
            "outcome field",
        );

        let mut usage_extra = outcome_json();
        usage_extra["usage"]["extra"] = 1.into();
        assert_malformed(
            RunOutcome::from_json(&serde_json::to_vec(&usage_extra).unwrap()),
            "usage field",
        );

        let bytes = outcome(RunOutcomeStatus::Answered, None).to_json().unwrap();
        assert_malformed(
            RunOutcome::from_json(&bytes[..bytes.len() - 1]),
            "truncated",
        );

        let mut unversioned = outcome_json();
        unversioned.as_object_mut().unwrap().remove("v");
        assert_malformed(
            RunOutcome::from_json(&serde_json::to_vec(&unversioned).unwrap()),
            "missing v",
        );
        let mut text_version = outcome_json();
        text_version["v"] = "1".into();
        assert_malformed(
            RunOutcome::from_json(&serde_json::to_vec(&text_version).unwrap()),
            "text v",
        );
    }

    #[test]
    fn optional_values_must_be_written_even_when_null() {
        let mut plan_without_expiry = serde_json::to_value(plan(Some(1))).unwrap();
        plan_without_expiry
            .as_object_mut()
            .unwrap()
            .remove("expires_at_secs");
        assert_malformed(
            RunPlan::from_json(&serde_json::to_vec(&plan_without_expiry).unwrap()),
            "missing expires_at_secs",
        );

        let mut without_question = outcome_json();
        without_question
            .as_object_mut()
            .unwrap()
            .remove("interaction_question");
        assert_malformed(
            RunOutcome::from_json(&serde_json::to_vec(&without_question).unwrap()),
            "missing interaction_question",
        );

        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cost_usd",
        ] {
            let mut without_usage_key = outcome_json();
            without_usage_key["usage"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            assert_malformed(
                RunOutcome::from_json(&serde_json::to_vec(&without_usage_key).unwrap()),
                key,
            );
        }

        let mut plan_null = serde_json::to_value(plan(Some(1))).unwrap();
        plan_null["expires_at_secs"] = serde_json::Value::Null;
        assert_eq!(
            RunPlan::from_json(&serde_json::to_vec(&plan_null).unwrap()).unwrap(),
            plan(None)
        );

        let mut outcome_null = serde_json::to_value(outcome(
            RunOutcomeStatus::Answered,
            Some("Which branch?".to_string()),
        ))
        .unwrap();
        outcome_null["interaction_question"] = serde_json::Value::Null;
        outcome_null["usage"]["cost_usd"] = serde_json::Value::Null;
        let parsed = RunOutcome::from_json(&serde_json::to_vec(&outcome_null).unwrap()).unwrap();
        assert_eq!(parsed.interaction_question, None);
        assert_eq!(parsed.usage.cost_usd, None);
    }

    #[test]
    fn read_from_returns_a_valid_outcome() {
        let tmp = TempDir::new("worker-run-outcome");
        let outcome = outcome(RunOutcomeStatus::Expired, None);
        fs::write(tmp.path.join("outcome.json"), outcome.to_json().unwrap()).unwrap();
        assert_eq!(RunOutcome::read_from(&tmp.path).unwrap(), outcome);
    }

    #[test]
    fn read_from_takes_a_file_of_exactly_the_cap_and_refuses_one_byte_more() {
        let tmp = TempDir::new("worker-run-outcome-cap");
        let path = tmp.path.join("outcome.json");
        let mut bytes = outcome(RunOutcomeStatus::Answered, None).to_json().unwrap();
        bytes.resize(OUTCOME_FILE_MAX_BYTES as usize, b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(RunOutcome::read_from(&tmp.path).is_ok());

        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            RunOutcome::read_from(&tmp.path),
            Err(ProtocolError::Unreadable {
                source: CappedReadError::TooLarge { .. },
                ..
            })
        ));
    }

    #[test]
    fn read_from_refuses_a_missing_or_non_strict_file() {
        let tmp = TempDir::new("worker-run-outcome-bad");
        assert!(matches!(
            RunOutcome::read_from(&tmp.path),
            Err(ProtocolError::Unreadable {
                source: CappedReadError::NotFound,
                ..
            })
        ));

        let path = tmp.path.join("outcome.json");
        let mut extra = outcome_json();
        extra["extra"] = 1.into();
        fs::write(&path, serde_json::to_vec(&extra).unwrap()).unwrap();
        assert_malformed(RunOutcome::read_from(&tmp.path), "unknown field");

        fs::write(&path, b"{\"v\":1,\"status\":").unwrap();
        assert_malformed(RunOutcome::read_from(&tmp.path), "truncated");
    }

    #[cfg(unix)]
    #[test]
    fn read_from_refuses_a_symlinked_outcome() {
        let tmp = TempDir::new("worker-run-outcome-symlink");
        let target = tmp.path.join("target.json");
        fs::write(
            &target,
            outcome(RunOutcomeStatus::Answered, None).to_json().unwrap(),
        )
        .unwrap();
        let dir = tmp.path.join("task");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("outcome.json")).unwrap();
        assert!(matches!(
            RunOutcome::read_from(&dir),
            Err(ProtocolError::Unreadable {
                source: CappedReadError::Symlink,
                ..
            })
        ));
    }
}
