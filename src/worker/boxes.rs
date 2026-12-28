//! The sandbox lifecycle of each work session: `ensure` creates the box and probes it
//! once, `stop` ends a run and stops the box, `remove` deletes it. A `Local` session has
//! no box, so none of them runs `sbx` for it; its `ensure` stages the owner's config into
//! the session's state dir instead.

use crate::mesh::work::area::WorkArea;
use crate::mesh::work::isolation::{Isolation, WorkerBoxName};
use crate::sandbox::worker_box::{self, KillOutcome, Prepared, ProbeOutcome};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Context, Result};
use log::{debug, warn};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Where a running task's in-box process writes its pid, in the task's run state dir.
const PIDFILE_NAME: &str = "pid";

/// The box's probe found no usable run protocol, so no retry helps until its image or
/// kit changes. Prepare and probe I/O failures stay untyped, so a downcast tells them apart.
#[derive(Debug)]
pub(crate) struct BoxNotReady {
    name: WorkerBoxName,
    hint: String,
}

impl fmt::Display for BoxNotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Worker box '{}' cannot run work: {}",
            self.name.as_str(),
            self.hint
        )
    }
}

impl std::error::Error for BoxNotReady {}

pub(crate) trait BoxRuntime {
    fn prepare(&self, name: &WorkerBoxName, workspace: &Path) -> Result<Prepared>;
    fn probe(&self, name: &WorkerBoxName, workspace: &Path) -> Result<ProbeOutcome>;
    fn kill_in_box(&self, name: &WorkerBoxName, pidfile: &Path) -> Result<KillOutcome>;
    fn stop(&self, name: &WorkerBoxName) -> Result<()>;
    fn remove(&self, name: &WorkerBoxName) -> Result<()>;
    fn stage_local(&self, state_dir: &Path) -> Result<()>;
}

pub(crate) struct SbxRuntime;

impl BoxRuntime for SbxRuntime {
    fn prepare(&self, name: &WorkerBoxName, workspace: &Path) -> Result<Prepared> {
        worker_box::prepare(name, workspace)
    }

    fn probe(&self, name: &WorkerBoxName, workspace: &Path) -> Result<ProbeOutcome> {
        worker_box::probe(name, workspace)
    }

    fn kill_in_box(&self, name: &WorkerBoxName, pidfile: &Path) -> Result<KillOutcome> {
        worker_box::kill_in_box(name, pidfile)
    }

    fn stop(&self, name: &WorkerBoxName) -> Result<()> {
        worker_box::stop(name)
    }

    fn remove(&self, name: &WorkerBoxName) -> Result<()> {
        worker_box::remove(name)
    }

    fn stage_local(&self, state_dir: &Path) -> Result<()> {
        worker_box::stage_local(state_dir)
    }
}

/// A session's `ensure`, `stop` and `remove` calls must not overlap; the caller
/// serializes them per session.
pub(crate) struct Boxes<R: BoxRuntime = SbxRuntime> {
    runtime: R,
    /// Boxes whose probe found the run protocol. The lock is never held across an `sbx` call.
    probed: Mutex<HashSet<WorkerBoxName>>,
}

impl Default for Boxes {
    fn default() -> Self {
        Self::with_runtime(SbxRuntime)
    }
}

impl<R: BoxRuntime> Boxes<R> {
    pub(crate) fn with_runtime(runtime: R) -> Self {
        Self {
            runtime,
            probed: Mutex::new(HashSet::new()),
        }
    }

    /// Returns the workspace every run in the session must use: the canonical session
    /// dir a box mounts, or the session dir itself for a `Local` session, whose config is
    /// staged afresh on every call. A box is prepared on every call, which recreates one
    /// that never finished setup, and probed until a probe finds the run protocol; a box
    /// created afresh is probed again. A failed probe is a [`BoxNotReady`] naming the
    /// image or kit it needs.
    pub(crate) fn ensure(&self, isolation: &Isolation, area: &WorkArea) -> Result<PathBuf> {
        let name = match isolation {
            Isolation::Local(state_dir) => {
                self.runtime.stage_local(state_dir)?;
                return Ok(area.session_dir().to_path_buf());
            }
            Isolation::Box(name) => name,
        };
        let Prepared { workspace, created } = self.runtime.prepare(name, area.session_dir())?;
        if created {
            self.probed().remove(name);
        } else if self.probed().contains(name) {
            return Ok(workspace);
        }
        let version = self
            .runtime
            .probe(name, &workspace)?
            .ensure_ready()
            .map_err(|err| BoxNotReady {
                name: name.clone(),
                hint: format!("{err:#}"),
            })?;
        debug!(
            "Worker box '{}' speaks run protocol {version}",
            name.as_str()
        );
        self.probed().insert(name.clone());
        Ok(workspace)
    }

    /// Stopping the box alone is not enough to end `running_task`: killing the `sbx exec`
    /// client leaves the in-box process running, so it is signalled through its pidfile
    /// first. The box is stopped even when that signal fails.
    pub(crate) fn stop(
        &self,
        isolation: &Isolation,
        area: &WorkArea,
        running_task: Option<&WorkerTaskId>,
    ) -> Result<()> {
        let Isolation::Box(name) = isolation else {
            return Ok(());
        };
        if let Some(task) = running_task {
            match pidfile(area, task).and_then(|pidfile| self.runtime.kill_in_box(name, &pidfile)) {
                Ok(KillOutcome::Signalled) => {}
                Ok(KillOutcome::NotRunning) => {
                    debug!("Worker box '{}' had no run to signal", name.as_str());
                }
                Err(err) => warn!(
                    "Could not signal the run in worker box '{}'; stopping the box anyway: {err:#}",
                    name.as_str()
                ),
            }
        }
        self.runtime.stop(name)
    }

    /// The memo is cleared first, so a box whose removal fails is probed again.
    pub(crate) fn remove(&self, isolation: &Isolation) -> Result<()> {
        let Isolation::Box(name) = isolation else {
            return Ok(());
        };
        self.probed().remove(name);
        self.runtime.remove(name)
    }

    /// A panic elsewhere cannot leave the set half-written, so a poisoned lock is still sound.
    fn probed(&self) -> MutexGuard<'_, HashSet<WorkerBoxName>> {
        self.probed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn runtime(&self) -> &R {
        &self.runtime
    }
}

/// The box mounts the canonical session dir, the path `prepare` returns, so the in-box
/// pidfile lies under that spelling rather than the one the area holds.
fn pidfile(area: &WorkArea, task: &WorkerTaskId) -> Result<PathBuf> {
    let session = area.session_dir();
    let state = area.outcome_dir(task);
    let relative = state
        .strip_prefix(session)
        .context("A task's run state dir lies outside its session dir")?;
    let canonical = fs::canonicalize(session)
        .with_context(|| format!("Work session dir {} does not exist", session.display()))?;
    Ok(canonical.join(relative).join(PIDFILE_NAME))
}

/// A runtime that records every call and runs no `sbx`.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use crate::worker_run::protocol::PROTOCOL_VERSION;
    use std::collections::VecDeque;
    use std::sync::Arc;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Call {
        Prepare(String, PathBuf),
        Probe(String, PathBuf),
        Kill(String, PathBuf),
        Stop(String),
        Remove(String),
    }

    #[derive(Default)]
    pub(crate) struct Fake {
        pub(crate) calls: Mutex<Vec<Call>>,
        pub(crate) probes: Mutex<VecDeque<ProbeOutcome>>,
        pub(crate) kill: Mutex<Option<Result<KillOutcome>>>,
        pub(crate) fail_prepare: Mutex<bool>,
        /// The next prepare reports a box it created rather than one it reused.
        pub(crate) create_next: Mutex<bool>,
        pub(crate) fail_remove: Mutex<bool>,
        /// How many of the next stops fail.
        pub(crate) fail_stop: Mutex<usize>,
        /// Runs inside the next stop, before it returns.
        pub(crate) on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Runs inside the next remove, before it returns.
        pub(crate) on_remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// A lock every remove tries to take, recording in `lock_free_on_remove` whether
        /// it was free.
        pub(crate) lock_probed_on_remove: Mutex<Option<Arc<Mutex<()>>>>,
        pub(crate) lock_free_on_remove: Mutex<Vec<bool>>,
        /// The state dirs of local sessions staged so far; no `sbx` call, so not in `calls`.
        pub(crate) staged: Mutex<Vec<PathBuf>>,
        pub(crate) fail_stage: Mutex<bool>,
    }

    impl Fake {
        fn record(&self, call: Call) {
            self.calls.lock().unwrap().push(call);
        }

        pub(crate) fn take_calls(&self) -> Vec<Call> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl BoxRuntime for Fake {
        fn prepare(&self, name: &WorkerBoxName, workspace: &Path) -> Result<Prepared> {
            self.record(Call::Prepare(name.as_str().into(), workspace.into()));
            if std::mem::take(&mut *self.fail_prepare.lock().unwrap()) {
                anyhow::bail!("sbx create failed");
            }
            Ok(Prepared {
                workspace: fs::canonicalize(workspace)?,
                created: std::mem::take(&mut *self.create_next.lock().unwrap()),
            })
        }

        fn probe(&self, name: &WorkerBoxName, workspace: &Path) -> Result<ProbeOutcome> {
            self.record(Call::Probe(name.as_str().into(), workspace.into()));
            Ok(self
                .probes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ProbeOutcome::Ready {
                    version: PROTOCOL_VERSION,
                }))
        }

        fn kill_in_box(&self, name: &WorkerBoxName, pidfile: &Path) -> Result<KillOutcome> {
            self.record(Call::Kill(name.as_str().into(), pidfile.into()));
            self.kill
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Ok(KillOutcome::Signalled))
        }

        fn stop(&self, name: &WorkerBoxName) -> Result<()> {
            self.record(Call::Stop(name.as_str().into()));
            let mut fail_stop = self.fail_stop.lock().unwrap();
            if *fail_stop > 0 {
                *fail_stop -= 1;
                anyhow::bail!("sbx stop failed");
            }
            drop(fail_stop);
            if let Some(during) = self.on_stop.lock().unwrap().take() {
                during();
            }
            Ok(())
        }

        fn remove(&self, name: &WorkerBoxName) -> Result<()> {
            self.record(Call::Remove(name.as_str().into()));
            if let Some(lock) = &*self.lock_probed_on_remove.lock().unwrap() {
                let free = lock.try_lock().is_ok();
                self.lock_free_on_remove.lock().unwrap().push(free);
            }
            if std::mem::take(&mut *self.fail_remove.lock().unwrap()) {
                anyhow::bail!("sbx rm failed");
            }
            if let Some(during) = self.on_remove.lock().unwrap().take() {
                during();
            }
            Ok(())
        }

        fn stage_local(&self, state_dir: &Path) -> Result<()> {
            self.staged.lock().unwrap().push(state_dir.into());
            if std::mem::take(&mut *self.fail_stage.lock().unwrap()) {
                anyhow::bail!("staging failed");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Call, Fake};
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::area::RUN_STATE_DIR;
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use crate::worker_run::protocol::PROTOCOL_VERSION;

    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";
    const DESTINATION: &str = "00112233445566778899aabbccddeeff";
    const TASK: &str = "t1";

    struct Session {
        _tmp: TempDir,
        area: WorkArea,
        workspace: PathBuf,
        isolation: Isolation,
        boxes: Boxes<Fake>,
    }

    impl Session {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let key = WorkSessionKey::new(
                &parse_hash(IDENTITY).unwrap(),
                &parse_hash(DESTINATION).unwrap(),
                "thread-one",
                IsolationKind::Box,
            );
            let area = WorkArea::new(&tmp.path, &parse_hash(IDENTITY).unwrap(), &key);
            fs::create_dir_all(area.session_dir()).unwrap();
            let workspace = fs::canonicalize(area.session_dir()).unwrap();
            Self {
                _tmp: tmp,
                area,
                workspace,
                isolation: Isolation::Box(key.box_name()),
                boxes: Boxes::with_runtime(Fake::default()),
            }
        }

        fn name(&self) -> String {
            match &self.isolation {
                Isolation::Box(name) => name.as_str().to_string(),
                Isolation::Local(_) => unreachable!(),
            }
        }

        fn ensure(&self) -> Result<PathBuf> {
            self.boxes.ensure(&self.isolation, &self.area)
        }

        fn calls(&self) -> Vec<Call> {
            self.boxes.runtime.take_calls()
        }

        fn prepare(&self) -> Call {
            Call::Prepare(self.name(), self.area.session_dir().to_path_buf())
        }

        fn probe(&self) -> Call {
            Call::Probe(self.name(), self.workspace.clone())
        }
    }

    fn task() -> WorkerTaskId {
        WorkerTaskId::parse(TASK).unwrap()
    }

    #[test]
    fn the_first_ensure_prepares_and_probes_and_later_ones_only_prepare() {
        let session = Session::new("boxes-ensure-once");

        assert_eq!(session.ensure().unwrap(), session.workspace);
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);

        assert_eq!(session.ensure().unwrap(), session.workspace);
        assert_eq!(session.calls(), [session.prepare()]);
    }

    #[test]
    fn a_box_prepare_created_afresh_is_probed_again() {
        let session = Session::new("boxes-ensure-created");
        session.ensure().unwrap();
        session.calls();

        *session.boxes.runtime.create_next.lock().unwrap() = true;
        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);

        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare()]);
    }

    #[test]
    fn a_failed_probe_is_box_not_ready_naming_the_kit_and_is_probed_again() {
        let session = Session::new("boxes-ensure-mismatch");
        session.boxes.runtime.probes.lock().unwrap().extend([
            ProbeOutcome::LacksRunProtocol { exit_code: 2 },
            ProbeOutcome::VersionMismatch {
                expected: PROTOCOL_VERSION,
                found: PROTOCOL_VERSION + 1,
            },
        ]);

        for _ in 0..2 {
            let err = session.ensure().unwrap_err();
            let not_ready = err.downcast_ref::<BoxNotReady>().expect("a typed error");
            assert_eq!(not_ready.name.as_str(), session.name());
            let text = format!("{err:#}");
            assert!(text.contains(&session.name()), "{text}");
            assert!(text.contains("coyote image or kit"), "{text}");
            assert_eq!(session.calls(), [session.prepare(), session.probe()]);
        }

        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);
        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare()]);
    }

    #[test]
    fn a_failed_prepare_is_not_box_not_ready() {
        let session = Session::new("boxes-ensure-prepare-fails");
        *session.boxes.runtime.fail_prepare.lock().unwrap() = true;

        let err = session.ensure().unwrap_err();
        assert!(err.downcast_ref::<BoxNotReady>().is_none(), "{err:#}");
        assert_eq!(session.calls(), [session.prepare()]);

        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);
    }

    #[test]
    fn remove_forgets_the_probe_so_the_next_ensure_probes_again() {
        let session = Session::new("boxes-remove");
        session.ensure().unwrap();
        session.calls();

        session.boxes.remove(&session.isolation).unwrap();
        assert_eq!(session.calls(), [Call::Remove(session.name())]);

        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);
    }

    #[test]
    fn a_failed_remove_still_forgets_the_probe() {
        let session = Session::new("boxes-remove-fails");
        session.ensure().unwrap();
        session.calls();
        *session.boxes.runtime.fail_remove.lock().unwrap() = true;

        session.boxes.remove(&session.isolation).unwrap_err();
        assert_eq!(session.calls(), [Call::Remove(session.name())]);

        session.ensure().unwrap();
        assert_eq!(session.calls(), [session.prepare(), session.probe()]);
    }

    #[test]
    fn stop_signals_the_running_task_through_its_pidfile_before_stopping() {
        let session = Session::new("boxes-stop-running");

        session
            .boxes
            .stop(&session.isolation, &session.area, Some(&task()))
            .unwrap();

        let pidfile = session.workspace.join(RUN_STATE_DIR).join(TASK).join("pid");
        assert_eq!(
            session.calls(),
            [
                Call::Kill(session.name(), pidfile),
                Call::Stop(session.name())
            ]
        );
    }

    #[test]
    fn stop_still_stops_when_the_run_is_gone_or_cannot_be_signalled() {
        let session = Session::new("boxes-stop-kill-fails");
        let outcomes: [Result<KillOutcome>; 2] = [
            Ok(KillOutcome::NotRunning),
            Err(anyhow::anyhow!("exec failed")),
        ];

        for outcome in outcomes {
            *session.boxes.runtime.kill.lock().unwrap() = Some(outcome);

            session
                .boxes
                .stop(&session.isolation, &session.area, Some(&task()))
                .unwrap();

            let calls = session.calls();
            assert!(matches!(calls[0], Call::Kill(..)), "{calls:?}");
            assert_eq!(calls[1..], [Call::Stop(session.name())]);
        }
    }

    #[test]
    fn stop_with_no_running_task_only_stops() {
        let session = Session::new("boxes-stop-idle");

        session
            .boxes
            .stop(&session.isolation, &session.area, None)
            .unwrap();

        assert_eq!(session.calls(), [Call::Stop(session.name())]);
    }

    #[test]
    fn a_local_session_runs_in_its_session_dir_with_its_config_staged_and_no_sbx_call() {
        let mut session = Session::new("boxes-local");
        let state = session.area.session_dir().join("state");
        session.isolation = Isolation::Local(state.clone());

        assert_eq!(session.ensure().unwrap(), session.area.session_dir());
        assert_eq!(session.ensure().unwrap(), session.area.session_dir());
        session
            .boxes
            .stop(&session.isolation, &session.area, Some(&task()))
            .unwrap();
        session.boxes.remove(&session.isolation).unwrap();

        assert!(session.calls().is_empty());
        assert_eq!(
            *session.boxes.runtime.staged.lock().unwrap(),
            [state.clone(), state]
        );
    }

    #[test]
    fn a_local_session_whose_staging_fails_gets_no_workspace() {
        let mut session = Session::new("boxes-local-stage-fails");
        session.isolation = Isolation::Local(session.area.session_dir().join("state"));
        *session.boxes.runtime.fail_stage.lock().unwrap() = true;

        let err = session.ensure().unwrap_err();

        assert!(format!("{err:#}").contains("staging failed"), "{err:#}");
        assert!(session.calls().is_empty());
    }
}
