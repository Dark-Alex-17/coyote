//! The hidden `--worker-run` branch point: a coyote started with these arguments runs one
//! stage of a work task instead of the interactive client.

mod exec;
pub(crate) mod protocol;

pub(crate) use protocol::is_worker_flag;

use anyhow::{Result, bail};
use protocol::{PROTOCOL_VERSION, WorkerRunInvocation, WorkerRunStage};
use std::ffi::OsString;

const HEADLESS_FLAG: &str = "--headless";
const RUN_CHILD_FLAG: &str = "--runs-child-of";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkerRunArgs {
    pub(crate) run_child_of: Option<u64>,
    pub(crate) invocation: WorkerRunInvocation,
}

/// Claims `args`, the process arguments without the program name, when the first of them
/// is a worker-run flag. The `--headless --runs-child-of <id>` the runs wrapper writes
/// before a queued argv is skipped first. A worker-run flag in any other place is left to
/// clap, so a queued invocation carrying one reaches the queued-run refusal.
pub(crate) fn split_worker_run_args(args: &[OsString]) -> Result<Option<WorkerRunArgs>> {
    let mut rest = args;
    if let [flag, tail @ ..] = rest
        && flag == HEADLESS_FLAG
    {
        rest = tail;
    }
    let mut run_child_of = None;
    if let [flag, id, tail @ ..] = rest
        && flag == RUN_CHILD_FLAG
        && let Some(id) = id.to_str().and_then(|id| id.parse().ok())
    {
        run_child_of = Some(id);
        rest = tail;
    }
    if !rest.first().is_some_and(|arg| is_worker_flag(arg)) {
        return Ok(None);
    }
    Ok(
        WorkerRunInvocation::parse(rest)?.map(|invocation| WorkerRunArgs {
            run_child_of,
            invocation,
        }),
    )
}

/// Runs the selected stage and returns the line it prints on stdout, empty for none.
/// The probe prints the protocol version alone, for the host to compare with its own;
/// exec prints nothing and leaves its outcome in a file.
pub(crate) async fn run(invocation: &WorkerRunInvocation) -> Result<String> {
    match invocation.stage {
        WorkerRunStage::Probe => Ok(PROTOCOL_VERSION.to_string()),
        WorkerRunStage::Exec => exec::run(invocation).await.map(|()| String::new()),
        WorkerRunStage::Launch => bail!(
            "This build of coyote cannot run the {} stage of a worker run.",
            invocation.stage.as_str()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::work::isolation::{Isolation, WorkerBoxName};
    use crate::runs::actions::{OutcomeKind, RunsAction, perform};
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::records::{self, RunMeta};
    use crate::runs::submit::{EnvBase, SubmitRequest};
    use crate::testing::TestConfigDirGuard;
    use protocol::WorkerTaskId;
    use serial_test::serial;

    const BOX: &str = "coyote-work-0123456789abcdef01234567";

    const STAGES: [WorkerRunStage; 3] = [
        WorkerRunStage::Launch,
        WorkerRunStage::Exec,
        WorkerRunStage::Probe,
    ];

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn invocation(stage: WorkerRunStage) -> WorkerRunInvocation {
        let task_run = stage != WorkerRunStage::Probe;
        WorkerRunInvocation {
            stage,
            task: task_run.then(|| WorkerTaskId::parse("t1").unwrap()),
            isolation: task_run.then(|| Isolation::Box(WorkerBoxName::parse(BOX).unwrap())),
        }
    }

    #[test]
    fn to_argv_output_is_claimed_with_or_without_the_wrapper_prefix() {
        for stage in STAGES {
            let argv = invocation(stage).to_argv();
            for (prefix, run_child_of) in [
                (os(&[]), None),
                (os(&["--runs-child-of", "7"]), Some(7)),
                (os(&["--headless", "--runs-child-of", "7"]), Some(7)),
            ] {
                let args = [prefix.clone(), argv.clone()].concat();
                assert_eq!(
                    split_worker_run_args(&args).unwrap(),
                    Some(WorkerRunArgs {
                        run_child_of,
                        invocation: invocation(stage),
                    }),
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn an_argv_not_led_by_a_worker_run_flag_is_left_to_clap() {
        for args in [
            &[][..],
            &["hi"],
            &["--headless", "hi"],
            &["--runs-child-of", "7", "hi"],
            &["hi", "--worker-run=probe"],
            &["--worker", "--worker-run=probe"],
            &["--run", "--worker-run=launch", "--worker-task", "t1"],
            &["runs", "submit", "--", "--worker-run=launch"],
            &["runs", "submit", "--label", "x", "--", "--worker-run=probe"],
            &["--runs-child-of", "x", "--worker-run=probe"],
        ] {
            assert_eq!(split_worker_run_args(&os(args)).unwrap(), None, "{args:?}");
        }
    }

    #[test]
    fn a_malformed_worker_run_argv_is_claimed_and_refused() {
        for (args, reason) in [
            (
                &[
                    "--worker-run=bogus",
                    "--worker-task",
                    "t1",
                    "--worker-box",
                    BOX,
                ][..],
                "launch, exec or probe",
            ),
            (&["--worker-run=launch"], "--worker-task <id> is missing"),
            (
                &["--headless", "--runs-child-of", "7", "--worker-run=exec"],
                "--worker-task <id> is missing",
            ),
            (&["--worker-run=probe", "hi"], "not a worker-run argument"),
        ] {
            let err = split_worker_run_args(&os(args)).unwrap_err().to_string();
            assert!(err.contains(reason), "{args:?}: {err}");
        }
    }

    #[tokio::test]
    async fn the_probe_prints_the_protocol_version_alone() {
        assert_eq!(
            run(&invocation(WorkerRunStage::Probe)).await.unwrap(),
            PROTOCOL_VERSION.to_string()
        );
    }

    #[tokio::test]
    async fn launch_is_refused_by_name_in_this_build() {
        let err = run(&invocation(WorkerRunStage::Launch))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot run the launch stage"), "{err}");
    }

    /// Exec reads the test's stdin and silences its stdout, so its arm is covered by
    /// the binary suite; here the queued argv only has to claim the exec stage.
    #[tokio::test]
    async fn a_queued_child_argv_reaches_the_arm_of_its_stage() {
        for stage in STAGES {
            let args = [
                os(&["--headless", "--runs-child-of", "3"]),
                invocation(stage).to_argv(),
            ]
            .concat();
            let claimed = split_worker_run_args(&args).unwrap().unwrap();
            assert_eq!(claimed.invocation.stage, stage);
            match stage {
                WorkerRunStage::Probe => {
                    assert_eq!(run(&claimed.invocation).await.unwrap(), "1")
                }
                WorkerRunStage::Launch => assert!(
                    run(&claimed.invocation)
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("the launch stage")
                ),
                WorkerRunStage::Exec => {}
            }
        }
    }

    /// A stashed run never starts, and `daemon.json` names the current
    /// version so `connect_or_start` keeps the test daemon instead of
    /// replacing it.
    #[tokio::test]
    #[serial]
    async fn a_submit_built_in_code_keeps_its_worker_run_argv_through_the_queue() {
        let _config = TestConfigDirGuard::new("worker-run-submit");
        let daemon = TestDaemon::start().await;
        let paths = daemon.paths();
        let info =
            serde_json::json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
        std::fs::write(paths.daemon_info(), info.to_string()).unwrap();
        let argv: Vec<String> = invocation(WorkerRunStage::Launch)
            .to_argv()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        let request = SubmitRequest {
            argv: argv.clone(),
            cwd: paths.dir().to_path_buf(),
            env_base: EnvBase::Empty,
            stashed: true,
            ..SubmitRequest::from_meta(&RunMeta::default(), None)
        };

        let report = perform(paths, RunsAction::Submit(Box::new(request)))
            .await
            .unwrap();

        assert_eq!(report.outcomes.len(), 1, "{report:?}");
        assert_eq!(report.outcomes[0].kind, OutcomeKind::Ok, "{report:?}");
        let id = report.outcomes[0].id.unwrap();
        let stored = records::read_meta(paths, id).unwrap().unwrap().argv;
        assert_eq!(stored, argv);
        assert_eq!(stored[0], "--worker-run=launch");
    }
}
