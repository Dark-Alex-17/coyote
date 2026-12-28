//! The worker's box lifecycle and the only place the worker runs `sbx`. Every operation
//! takes a [`WorkerBoxName`], so a box outside the `coyote-work-` namespace cannot be
//! named here.

use super::mesh::MeshSandboxPlan;
use super::mixins::{self, DiscoveredKit};
use super::{
    AGENT_SESSIONS_DIR_NAME, AGENTS_DIR_NAME, ConfigOverride, CopyPolicy, MIN_SBX_VERSION,
    SBX_BINARY, STAGING_DIR_PREFIX, StdinMode, bail_if_nested, check_kits, check_sbx_version,
    copy_config_entries_excluding, copy_host_files_with, create_sandbox_with, exec_args, exit_code,
    kit, parse_sbx_version, resolve_kit_path, select_config_override, setup_command_for,
};
use crate::config::{AppConfig, CONFIG_FILE_NAME, VAULT_DATA_FILE_NAME, paths};
use crate::mesh::work::isolation::{IsolationKind, WorkerBoxName, staged_config_dir};
use crate::runs::format::strip_control;
use crate::utils::fs::{create_private_dir_all, write_private_atomic};
use crate::worker_run::protocol::{PROTOCOL_VERSION, WorkerRunInvocation};

use anyhow::{Context, Result, anyhow, bail};
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, FileType};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Stdout kept from one `exec`; the rest is read and dropped so the box never blocks
/// on a full pipe.
const EXEC_STDOUT_CAP: usize = 64 * 1024;

const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const KILL_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
/// Long enough for `sbx exec` to start a stopped box before the version prints.
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// Long enough for `sbx exec` to start a stopped box before the marker is checked.
const MARKER_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

const STOPPED_STATUS: &str = "stopped";

/// Written in the box as the last step of `prepare`, so a box without it never finished
/// setup. It lives outside the copied config dir, so no config copy can bring it along.
const READY_MARKER: &str = "/home/agent/.coyote-box-ready";

/// What the kill script exits with when there is no pidfile or no such process, kept
/// apart from the 1 that `sbx` itself exits with on failure.
const NOT_RUNNING_EXIT: i32 = 3;

/// The worker may run in a terminal, but no one answers there, so a setup `sbx` call
/// gets no stdin to prompt on.
const WORKER_SETUP_STDIN: StdinMode = StdinMode::Null;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExecOutput {
    pub(crate) code: i32,
    /// At most `EXEC_STDOUT_CAP` bytes of the box process's stdout.
    pub(crate) stdout: Vec<u8>,
    /// Whether stdout ran past `EXEC_STDOUT_CAP` and the rest was dropped.
    pub(crate) truncated: bool,
}

/// A box as `sbx ls` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoxState {
    Absent,
    Stopped,
    /// Listed with any status but stopped.
    Running,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KillOutcome {
    Signalled,
    /// The box, its pidfile or the process it names is already gone.
    NotRunning,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    Ready {
        version: u32,
    },
    VersionMismatch {
        expected: u32,
        found: u32,
    },
    /// The box's coyote exited non-zero on `--worker-run=probe`, as a build without the
    /// run protocol does on the unknown flag.
    LacksRunProtocol {
        exit_code: i32,
    },
    /// The probe exited 0 but did not print a version number.
    UnreadableVersion,
}

const KIT_FIX: &str = "the box needs a coyote image or kit with the host's worker run protocol (see \"Sandbox dev kit for worker runs\" in CONTRIBUTING.md)";

impl ProbeOutcome {
    pub(crate) fn ensure_ready(self) -> Result<u32> {
        match self {
            Self::Ready { version } => Ok(version),
            Self::VersionMismatch { expected, found } => bail!(
                "The worker box's coyote speaks run protocol {found}, but this coyote speaks {expected}; {KIT_FIX}"
            ),
            Self::LacksRunProtocol { exit_code } => bail!(
                "The worker box's coyote exited with {exit_code} on `--worker-run=probe`, so it has no worker run protocol; {KIT_FIX}"
            ),
            Self::UnreadableVersion => bail!(
                "The worker box's coyote did not print a run protocol version on `--worker-run=probe`; {KIT_FIX}"
            ),
        }
    }
}

/// The sandbox a run of `kind` gets, or `None` for a run that is not boxed.
fn sandbox_plan(kind: IsolationKind) -> Option<(CopyPolicy, MeshSandboxPlan)> {
    match kind {
        IsolationKind::Box => Some((CopyPolicy::WorkerRun, MeshSandboxPlan::Withheld)),
        IsolationKind::Local => None,
    }
}

/// The worker's startup check: unlike the interactive launch, it fails closed.
pub(crate) fn ensure_sbx_ready() -> Result<()> {
    bail_if_nested()?;
    Sbx::default().ensure_ready()
}

/// What `prepare` left behind: the canonical workspace, the spelling every later `-w`
/// must use, and whether the box was created by this call rather than reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prepared {
    pub(crate) workspace: PathBuf,
    pub(crate) created: bool,
}

/// Creates the box on `workspace`, an absolute session dir that exists. An existing box
/// that finished setup is reused and one that did not is created again, so calling
/// this again is safe.
pub(crate) fn prepare(name: &WorkerBoxName, workspace: &Path) -> Result<Prepared> {
    Sbx::default().prepare(name, workspace)
}

/// Runs `coyote <args>` in the box from `cwd` with `stdin` piped in, without a TTY.
/// There is no deadline here: the caller owns the run's deadline and stops a run with
/// `kill_in_box` then `stop` from another thread, which makes the `sbx exec` client exit.
pub(crate) fn exec(
    name: &WorkerBoxName,
    cwd: &Path,
    args: &[OsString],
    stdin: &[u8],
) -> Result<ExecOutput> {
    Sbx::default().exec(name, cwd, args, stdin)
}

/// Sends SIGTERM to the process whose pid the in-box `pidfile` holds. Killing the
/// `sbx exec` client leaves the in-box process running, so this runs before `stop`.
pub(crate) fn kill_in_box(name: &WorkerBoxName, pidfile: &Path) -> Result<KillOutcome> {
    Sbx::default().kill_in_box(name, pidfile)
}

pub(crate) fn stop(name: &WorkerBoxName) -> Result<()> {
    Sbx::default().stop(name)
}

pub(crate) fn remove(name: &WorkerBoxName) -> Result<()> {
    Sbx::default().remove(name)
}

pub(crate) fn probe(name: &WorkerBoxName, workspace: &Path) -> Result<ProbeOutcome> {
    Sbx::default().probe(name, workspace)
}

/// The `sbx` binary to run; tests point it at a stub so the process PATH stays as it is.
struct Sbx {
    program: String,
}

impl Default for Sbx {
    fn default() -> Self {
        Self {
            program: SBX_BINARY.to_string(),
        }
    }
}

impl Sbx {
    fn ensure_ready(&self) -> Result<()> {
        which::which(&self.program).map_err(|_| {
            anyhow!(
                "`{}` binary not found in PATH.\n\n\
                 Install Docker Sandboxes:\n  https://docs.docker.com/ai/sandboxes/get-started/",
                self.program
            )
        })?;
        let mut command = Command::new(&self.program);
        command
            .arg("version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let finished = run_to_deadline(&mut command, "sbx version", &[], Some(VERSION_TIMEOUT))
            .with_context(|| format!("Could not run `sbx version`; {}", sbx_upgrade_fix()))?;
        if !finished.status.success() {
            bail!(
                "`sbx version` exited with {}; {}",
                finished.status,
                sbx_upgrade_fix()
            );
        }
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&finished.stdout),
            String::from_utf8_lossy(&finished.stderr)
        );
        let Some(version) = parse_sbx_version(&output) else {
            bail!(
                "`sbx version` printed no version Coyote can read; {}",
                sbx_upgrade_fix()
            );
        };
        check_sbx_version(Some(version))
    }

    fn prepare(&self, name: &WorkerBoxName, workspace: &Path) -> Result<Prepared> {
        let workspace = canonical_dir(workspace)?;
        if self.box_state(name)? != BoxState::Absent {
            if self.has_ready_marker(name) {
                debug!("Worker box '{}' already exists", name.as_str());
                return Ok(Prepared {
                    workspace,
                    created: false,
                });
            }
            warn!(
                "Worker box '{}' never finished setup; creating it again",
                name.as_str()
            );
            self.remove(name).with_context(|| {
                format!(
                    "Could not remove worker box '{}', which never finished setup",
                    name.as_str()
                )
            })?;
        }
        let (policy, plan) =
            sandbox_plan(IsolationKind::Box).context("A boxed worker run has no sandbox plan")?;
        let config = worker_config(name, &plan)?;
        let kit_path = resolve_kit_path()?;
        let (kits, withheld) = without_credential_kits(mixins::discover_for_worker()?);
        for kit in &withheld {
            warn!(
                "Worker box '{}' does not get the sbx kit at {}: it declares a credential",
                name.as_str(),
                kit.dir.display()
            );
        }
        check_kits(&kit_path, &kits, None, &BTreeMap::new())?;
        create_sandbox_with(
            &self.program,
            WORKER_SETUP_STDIN,
            name.as_str(),
            &kit_path,
            &kits,
            None,
            &workspace,
        )?;
        if let Err(err) = copy_host_files_with(
            &self.program,
            WORKER_SETUP_STDIN,
            name.as_str(),
            Some(&config),
            policy,
        )
        .and_then(|_| self.write_ready_marker(name))
        {
            if let Err(rm_err) = self.remove(name) {
                warn!(
                    "Could not remove worker box '{}' after its setup failed: {rm_err:#}",
                    name.as_str()
                );
            }
            return Err(err);
        }
        Ok(Prepared {
            workspace,
            created: true,
        })
    }

    /// A check that fails counts as no marker, so the box is created again.
    fn has_ready_marker(&self, name: &WorkerBoxName) -> bool {
        match self.run_bounded(
            &["exec", name.as_str(), "test", "-f", READY_MARKER],
            MARKER_TIMEOUT,
        ) {
            Ok(status) => status.success(),
            Err(err) => {
                warn!(
                    "Could not check worker box '{}' for its ready marker: {err:#}",
                    name.as_str()
                );
                false
            }
        }
    }

    fn write_ready_marker(&self, name: &WorkerBoxName) -> Result<()> {
        let status = self.run_bounded(
            &["exec", name.as_str(), "touch", READY_MARKER],
            MARKER_TIMEOUT,
        )?;
        if !status.success() {
            bail!(
                "Marking worker box '{}' ready failed: sbx exec exited with {status}",
                name.as_str()
            );
        }
        Ok(())
    }

    fn exec(
        &self,
        name: &WorkerBoxName,
        cwd: &Path,
        args: &[OsString],
        stdin: &[u8],
    ) -> Result<ExecOutput> {
        self.exec_inner(name, cwd, args, stdin, None)
    }

    fn exec_inner(
        &self,
        name: &WorkerBoxName,
        cwd: &Path,
        args: &[OsString],
        stdin: &[u8],
        limit: Option<Duration>,
    ) -> Result<ExecOutput> {
        let cwd = canonical_dir(cwd)?;
        let argv = exec_args(name.as_str(), &cwd, false, args);
        debug!(
            "sbx exec in worker box '{}' with {} argument(s) and {} byte(s) of stdin",
            name.as_str(),
            args.len(),
            stdin.len()
        );
        let mut command = Command::new(&self.program);
        command
            .args(&argv)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let finished = run_to_deadline(&mut command, "sbx exec", stdin, limit)?;
        for line in box_stderr_lines(&finished.stderr) {
            eprintln!("{line}");
        }
        Ok(ExecOutput {
            code: exit_code(finished.status),
            stdout: finished.stdout,
            truncated: finished.truncated,
        })
    }

    fn kill_in_box(&self, name: &WorkerBoxName, pidfile: &Path) -> Result<KillOutcome> {
        if self.box_state(name)? != BoxState::Running {
            return Ok(KillOutcome::NotRunning);
        }
        let pidfile = pidfile
            .to_str()
            .ok_or_else(|| anyhow!("Pidfile path is not valid UTF-8: {}", pidfile.display()))?;
        let script = kill_script(pidfile);
        debug!("sbx exec {}: {script}", name.as_str());
        let status = self
            .run_bounded(&["exec", name.as_str(), "sh", "-c", &script], KILL_TIMEOUT)
            .context("Could not stop the worker run")?;
        match exit_code(status) {
            0 => Ok(KillOutcome::Signalled),
            NOT_RUNNING_EXIT => Ok(KillOutcome::NotRunning),
            _ => bail!(
                "Stopping the worker run in box '{}' failed: sbx exec exited with {status}",
                name.as_str()
            ),
        }
    }

    fn stop(&self, name: &WorkerBoxName) -> Result<()> {
        self.run_unless_settled(name, &["stop", name.as_str()], |state| {
            state != BoxState::Running
        })
    }

    fn remove(&self, name: &WorkerBoxName) -> Result<()> {
        self.run_unless_settled(name, &["rm", "-f", name.as_str()], |state| {
            state == BoxState::Absent
        })
    }

    fn probe(&self, name: &WorkerBoxName, workspace: &Path) -> Result<ProbeOutcome> {
        let output = self.exec_inner(
            name,
            workspace,
            &WorkerRunInvocation::Probe.to_argv(),
            &[],
            Some(PROBE_TIMEOUT),
        )?;
        Ok(probe_outcome(&output))
    }

    /// Runs `args` unless the box is already `settled`, and treats a failed run as done
    /// when the box is settled afterwards, as when another caller got there first.
    fn run_unless_settled(
        &self,
        name: &WorkerBoxName,
        args: &[&str],
        settled: fn(BoxState) -> bool,
    ) -> Result<()> {
        let before = self.box_state(name)?;
        if settled(before) {
            debug!(
                "Worker box '{}' is {before:?}; skipping `sbx {}`",
                name.as_str(),
                args[0]
            );
            return Ok(());
        }
        debug!("sbx {}", args.join(" "));
        let status = self.run_bounded(args, TEARDOWN_TIMEOUT)?;
        if status.success() || settled(self.box_state(name)?) {
            return Ok(());
        }
        bail!("`sbx {}` exited with {status}", args.join(" "))
    }

    fn box_state(&self, name: &WorkerBoxName) -> Result<BoxState> {
        let mut command = Command::new(&self.program);
        command
            .arg("ls")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let listed = run_to_deadline(&mut command, "sbx ls", &[], Some(LIST_TIMEOUT))?;
        if !listed.status.success() {
            bail!("`sbx ls` exited with {}", listed.status);
        }
        if listed.truncated {
            bail!("`sbx ls` printed more than {EXEC_STDOUT_CAP} bytes");
        }
        Ok(box_state_in(
            &String::from_utf8_lossy(&listed.stdout),
            name.as_str(),
        ))
    }

    fn run_bounded<S: AsRef<OsStr>>(&self, args: &[S], limit: Duration) -> Result<ExitStatus> {
        let what = format!("sbx {}", args[0].as_ref().to_string_lossy());
        let mut command = setup_command_for(&self.program, WORKER_SETUP_STDIN, args);
        Ok(run_to_deadline(&mut command, &what, &[], Some(limit))?.status)
    }
}

/// The kits a worker box gets, and those withheld because they declare a credential:
/// any code in the box could send requests that the sbx proxy signs with the owner's
/// secret.
fn without_credential_kits(kits: Vec<DiscoveredKit>) -> (Vec<DiscoveredKit>, Vec<DiscoveredKit>) {
    kits.into_iter()
        .partition(|found| !found.declares(kit::CAP_CREDENTIAL))
}

fn sbx_upgrade_fix() -> String {
    let (major, minor, patch) = MIN_SBX_VERSION;
    format!(
        "install or upgrade Docker Sandboxes to sbx v{major}.{minor}.{patch} or newer \
         (https://docs.docker.com/ai/sandboxes/get-started/)"
    )
}

/// `name`'s state in `sbx ls` output, whose first two columns are the name and status.
fn box_state_in(listing: &str, name: &str) -> BoxState {
    let status = listing.lines().skip(1).find_map(|line| {
        let mut columns = line.split_whitespace();
        (columns.next() == Some(name)).then(|| columns.next().unwrap_or_default())
    });
    match status {
        None => BoxState::Absent,
        Some(status) if status.eq_ignore_ascii_case(STOPPED_STATUS) => BoxState::Stopped,
        Some(_) => BoxState::Running,
    }
}

struct Finished {
    status: ExitStatus,
    stdout: Vec<u8>,
    truncated: bool,
    stderr: Vec<u8>,
}

/// Runs `command`, writing `stdin` to it when its stdin is piped and keeping capped
/// stdout and stderr when they are piped. Past `limit` the client is killed and this
/// fails. The bound relies on the sbx client's pipes closing when it is killed, since
/// the readers wait for end of file.
fn run_to_deadline(
    command: &mut Command,
    what: &str,
    stdin: &[u8],
    limit: Option<Duration>,
) -> Result<Finished> {
    let mut child = command
        .spawn()
        .with_context(|| format!("Failed to spawn `{what}`"))?;
    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();
    let (written, read, read_err, waited) = thread::scope(|scope| {
        let writer = scope.spawn(move || match child_stdin {
            Some(mut pipe) => match pipe.write_all(stdin) {
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                written => written,
            },
            None => Ok(()),
        });
        let reader = scope.spawn(move || match child_stdout {
            Some(pipe) => read_capped(pipe, EXEC_STDOUT_CAP),
            None => Ok((Vec::new(), false)),
        });
        let err_reader = scope.spawn(move || match child_stderr {
            Some(pipe) => read_capped(pipe, EXEC_STDOUT_CAP),
            None => Ok((Vec::new(), false)),
        });
        let waited = wait_with_deadline(&mut child, limit);
        (writer.join(), reader.join(), err_reader.join(), waited)
    });
    let status = waited.with_context(|| format!("Failed to wait for `{what}`"))?;
    let Some(status) = status else {
        bail!(
            "`{what}` did not finish within {}s, so the sbx client was killed",
            limit.unwrap_or_default().as_secs()
        );
    };
    written
        .map_err(|_| anyhow!("The stdin writer for `{what}` panicked"))?
        .with_context(|| format!("Failed to write stdin to `{what}`"))?;
    let (stdout, truncated) = read
        .map_err(|_| anyhow!("The stdout reader for `{what}` panicked"))?
        .with_context(|| format!("Failed to read stdout from `{what}`"))?;
    let (stderr, _) = read_err
        .map_err(|_| anyhow!("The stderr reader for `{what}` panicked"))?
        .with_context(|| format!("Failed to read stderr from `{what}`"))?;
    Ok(Finished {
        status,
        stdout,
        truncated,
        stderr,
    })
}

/// Waits for `child`, or with a `limit` kills it once the limit passes and returns
/// `None`.
fn wait_with_deadline(
    child: &mut Child,
    limit: Option<Duration>,
) -> io::Result<Option<ExitStatus>> {
    let Some(limit) = limit else {
        return child.wait().map(Some);
    };
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// `path` resolved through symlinks: `sbx exec -w` only accepts the workspace spelled
/// exactly as `sbx create` was given it.
fn canonical_dir(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!(
            "A worker box workspace must be an absolute path, not {}",
            path.display()
        );
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("Worker box workspace {} does not exist", path.display()))?;
    if !canonical.is_dir() {
        bail!("Worker box workspace {} is not a directory", path.display());
    }
    Ok(canonical)
}

/// The config.yaml the box gets under `plan`. The worker run copy refuses to send the
/// host file as it is, so a host file that already fits is passed as the override.
fn worker_config(name: &WorkerBoxName, plan: &MeshSandboxPlan) -> Result<String> {
    let mut host = None;
    let choice = select_config_override(
        plan,
        name.as_str(),
        &paths::config_dir(),
        &paths::config_file(),
        |path| {
            let content = fs::read_to_string(path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            host = Some(content.clone());
            Ok(content)
        },
    );
    match choice {
        ConfigOverride::Replace(content) => Ok(content),
        ConfigOverride::Keep => host.context("The host config.yaml was not read"),
        ConfigOverride::Unavailable(warning) => bail!(
            "Worker box '{}' was not created because its config.yaml could not be written: {warning}",
            name.as_str()
        ),
    }
}

/// Where a worker run on the host finds the owner's OAuth tokens: `oauth` under its
/// cache dir, as `paths::oauth_tokens_dir` resolves it.
const STAGED_OAUTH_DIR_NAME: &str = "oauth";

/// Stages the owner's config for a worker run on the host whose state dir, also its cache
/// dir, is `state_dir`. The config dir `staged_config_dir(state_dir)` is refreshed from the
/// owner's: everything but sessions and mesh state, config.yaml with the mesh off and the
/// vault unlock pinned, and the vault data file, but never the vault password file; the
/// OAuth tokens go to `oauth`. The run's own sessions there are kept. Nothing is staged
/// when the owner has no config.yaml.
/// Staging dirs a crashed or failed staging left in `state_dir` are removed before and
/// after, since they may hold copies of owner files the run must not read.
pub(crate) fn stage_local(state_dir: &Path) -> Result<()> {
    sweep_staging_dirs(state_dir)?;
    let staged = stage_local_config(state_dir);
    let swept = sweep_staging_dirs(state_dir);
    staged.and(swept)
}

fn stage_local_config(state_dir: &Path) -> Result<()> {
    let config_dir = paths::config_dir();
    let host_file = config_dir.join(CONFIG_FILE_NAME);
    let host = fs::read_to_string(&host_file)
        .with_context(|| format!("Failed to read the owner config {}", host_file.display()))?;
    let (config, password_file) =
        pin_vault_unlock(&MeshSandboxPlan::Withheld.box_config(&host)?.unwrap_or(host))?;
    let mut password_files = vec![AppConfig::default().vault_password_file()];
    password_files.extend(password_file);
    let dest = staged_config_dir(state_dir);
    let mut cleared = false;
    copy_config_entries_excluding(
        &config_dir,
        Some(&config),
        CopyPolicy::LocalWorkerRun,
        &password_files,
        state_dir,
        |staged| {
            // Called only once everything is staged, so a failed staging leaves the
            // previous copy in place.
            if !cleared {
                clear_staged_config(&dest)?;
                cleared = true;
            }
            let name = staged
                .file_name()
                .with_context(|| format!("No file name in {}", staged.display()))?;
            move_merge(staged, &dest.join(name))
        },
    )?;
    stage_vault(&dest)?;
    stage_oauth_tokens(
        &paths::oauth_tokens_dir(),
        &state_dir.join(STAGED_OAUTH_DIR_NAME),
    )
}

/// Removes each direct child of `state_dir` named like a staging dir; a symlink is
/// removed itself, never followed.
fn sweep_staging_dirs(state_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(state_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to read {}", state_dir.display()));
        }
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_DIR_PREFIX)
        {
            remove_entry(&entry.path(), entry.file_type()?)?;
        }
    }
    Ok(())
}

/// `config` with the vault password file made absolute, so the run, with its own cwd and
/// HOME, unlocks the owner's vault with the file the owner's coyote would use, and that
/// absolute path. The run reads the file where it is; staging leaves it out of the copied
/// config dir. A secrets provider other than the local one is left as it is, with no path.
fn pin_vault_unlock(config: &str) -> Result<(String, Option<PathBuf>)> {
    let mut doc: Value = serde_yaml::from_str(config).context("Failed to parse config.yaml")?;
    let map = doc
        .as_mapping_mut()
        .context("config.yaml is not a mapping")?;
    let pinned = match map.get_mut("secrets_provider") {
        Some(provider) if !provider.is_null() => {
            if provider.get("type").and_then(Value::as_str) == Some("local")
                && let Some(file) = provider.get_mut("password_file")
                && let Some(path) = file.as_str()
            {
                let absolute = absolute_path(Path::new(path))?;
                *file = path_value(&absolute)?;
                Some(absolute)
            } else {
                None
            }
        }
        _ => {
            let configured = map
                .get("vault_password_file")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let resolved = AppConfig {
                vault_password_file: configured,
                ..AppConfig::default()
            }
            .vault_password_file();
            let absolute = absolute_path(&resolved)?;
            map.insert("vault_password_file".into(), path_value(&absolute)?);
            Some(absolute)
        }
    };
    let config = serde_yaml::to_string(&doc).context("Failed to serialize config.yaml")?;
    Ok((config, pinned))
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path).with_context(|| format!("Failed to resolve {}", path.display()))
}

fn path_value(path: &Path) -> Result<Value> {
    let text = path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    Ok(Value::from(text))
}

/// Empties the staged config dir `dir` for a fresh copy, keeping `sessions` and each
/// `agents/<name>/sessions`. An agent dir left with no sessions is removed. A symlink is
/// removed, never followed, so a run cannot point a later staging at another dir.
fn clear_staged_config(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(meta) => remove_entry(dir, meta.file_type())?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect {}", dir.display()));
        }
    }
    create_private_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    for entry in read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if entry.file_name() == AGENTS_DIR_NAME && file_type.is_dir() {
            for agent in read_dir(&path)? {
                let agent = agent?;
                let agent_path = agent.path();
                let agent_type = agent.file_type()?;
                if !agent_type.is_dir() {
                    remove_entry(&agent_path, agent_type)?;
                    continue;
                }
                remove_all_but_sessions(&agent_path)?;
                if read_dir(&agent_path)?.next().is_none() {
                    fs::remove_dir(&agent_path)
                        .with_context(|| format!("Failed to remove {}", agent_path.display()))?;
                }
            }
        } else if entry.file_name() != AGENT_SESSIONS_DIR_NAME {
            remove_entry(&path, file_type)?;
        }
    }
    Ok(())
}

fn remove_all_but_sessions(dir: &Path) -> Result<()> {
    for entry in read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() != AGENT_SESSIONS_DIR_NAME {
            remove_entry(&entry.path(), entry.file_type()?)?;
        }
    }
    Ok(())
}

fn read_dir(dir: &Path) -> Result<fs::ReadDir> {
    fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))
}

/// `file_type` is the entry's own type, as `DirEntry::file_type` reports it without
/// following a symlink.
fn remove_entry(path: &Path, file_type: FileType) -> Result<()> {
    if file_type.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("Failed to remove {}", path.display()))
}

/// Moves `from` to `to`, merging into a dir already there; anything else in the way is
/// an error.
fn move_merge(from: &Path, to: &Path) -> Result<()> {
    match fs::symlink_metadata(to) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::rename(from, to)
            .with_context(|| format!("Failed to move {} to {}", from.display(), to.display())),
        Ok(meta) if meta.is_dir() && fs::symlink_metadata(from)?.is_dir() => {
            for entry in read_dir(from)? {
                let entry = entry?;
                move_merge(&entry.path(), &to.join(entry.file_name()))?;
            }
            Ok(())
        }
        Ok(_) => bail!("{} is in the way of the staged config", to.display()),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect {}", to.display())),
    }
}

/// Copies the owner's vault data file, if there is one, into `dest`, where gman finds it
/// for a run whose `XDG_CONFIG_HOME` is the dir above `dest`. Its path is the one gman
/// resolves for the owner: the dir of gman's own config file.
fn stage_vault(dest: &Path) -> Result<()> {
    let owner = gman::config::get_config_file_path()
        .context("Failed to find the owner's vault")?
        .with_file_name(VAULT_DATA_FILE_NAME);
    let content = match fs::read(&owner) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", owner.display())),
    };
    let staged = dest.join(VAULT_DATA_FILE_NAME);
    write_private_atomic(&staged, content)
        .with_context(|| format!("Failed to write {}", staged.display()))
}

/// Replaces `dest` with an owner-only copy of each plain file in `owner`.
fn stage_oauth_tokens(owner: &Path, dest: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dest) {
        remove_entry(dest, meta.file_type())?;
    }
    let entries = match fs::read_dir(owner) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", owner.display())),
    };
    create_private_dir_all(dest).with_context(|| format!("Failed to create {}", dest.display()))?;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let from = entry.path();
        let content =
            fs::read(&from).with_context(|| format!("Failed to read {}", from.display()))?;
        let to = dest.join(entry.file_name());
        write_private_atomic(&to, content)
            .with_context(|| format!("Failed to write {}", to.display()))?;
    }
    Ok(())
}

/// Only a positive pid without leading zeros is signalled: `kill` on 0 or a negative
/// number would signal a whole process group.
fn kill_script(pidfile: &str) -> String {
    format!(
        "pid=$(cat {} 2>/dev/null) || exit {NOT_RUNNING_EXIT}; case $pid in ''|0*|*[!0-9]*) exit {NOT_RUNNING_EXIT};; esac; kill -TERM \"$pid\" 2>/dev/null || exit {NOT_RUNNING_EXIT}",
        shell_words::quote(pidfile)
    )
}

/// The first `cap` bytes of `reader`, and whether more followed and were dropped.
fn read_capped(mut reader: impl Read, cap: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    reader.by_ref().take(cap as u64).read_to_end(&mut kept)?;
    let dropped = io::copy(&mut reader, &mut io::sink())?;
    Ok((kept, dropped > 0))
}

/// The box process's capped stderr as the lines to show on the worker's own stderr.
/// Peer-influenced text runs in the box, so every line loses its control and invisible
/// characters and none can drive the worker's terminal.
fn box_stderr_lines(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(strip_control)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn probe_outcome(output: &ExecOutput) -> ProbeOutcome {
    if output.code != 0 {
        return ProbeOutcome::LacksRunProtocol {
            exit_code: output.code,
        };
    }
    let version = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    match version {
        Some(version) if version == PROTOCOL_VERSION => ProbeOutcome::Ready { version },
        Some(found) => ProbeOutcome::VersionMismatch {
            expected: PROTOCOL_VERSION,
            found,
        },
        None => ProbeOutcome::UnreadableVersion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "coyote-work-0123456789abcdef01234567";

    fn name() -> WorkerBoxName {
        WorkerBoxName::parse(NAME).unwrap()
    }

    #[test]
    fn a_box_name_without_the_worker_prefix_cannot_be_formed() {
        assert!(WorkerBoxName::parse("my-box").is_err());
        assert!(WorkerBoxName::parse("coyote-live-0123456789abcdef01234567").is_err());
        assert_eq!(name().as_str(), NAME);
    }

    #[test]
    fn a_boxed_run_gets_the_worker_run_copy_and_no_mesh() {
        assert_eq!(
            sandbox_plan(IsolationKind::Box),
            Some((CopyPolicy::WorkerRun, MeshSandboxPlan::Withheld))
        );
    }

    #[test]
    fn a_local_run_has_no_sandbox() {
        assert_eq!(sandbox_plan(IsolationKind::Local), None);
    }

    #[test]
    fn worker_setup_calls_get_no_stdin_even_from_a_terminal() {
        assert_eq!(WORKER_SETUP_STDIN, StdinMode::Null);
    }

    #[test]
    fn the_probe_reads_its_version_from_stdout() {
        let output = |code, stdout: &str| ExecOutput {
            code,
            stdout: stdout.as_bytes().to_vec(),
            truncated: false,
        };

        assert_eq!(
            probe_outcome(&output(0, &format!("{PROTOCOL_VERSION}\n"))),
            ProbeOutcome::Ready {
                version: PROTOCOL_VERSION
            }
        );
        assert_eq!(
            probe_outcome(&output(0, "999\n")),
            ProbeOutcome::VersionMismatch {
                expected: PROTOCOL_VERSION,
                found: 999
            }
        );
        assert_eq!(
            probe_outcome(&output(2, "")),
            ProbeOutcome::LacksRunProtocol { exit_code: 2 }
        );
        assert_eq!(
            probe_outcome(&output(0, "coyote 1.2.3\n")),
            ProbeOutcome::UnreadableVersion
        );
    }

    #[test]
    fn a_probe_failure_names_the_kit_fix() {
        for outcome in [
            ProbeOutcome::VersionMismatch {
                expected: 1,
                found: 2,
            },
            ProbeOutcome::LacksRunProtocol { exit_code: 2 },
            ProbeOutcome::UnreadableVersion,
        ] {
            let err = outcome.ensure_ready().unwrap_err().to_string();
            assert!(err.contains("Sandbox dev kit for worker runs"), "{err}");
        }
        assert_eq!(
            ProbeOutcome::Ready { version: 1 }.ensure_ready().unwrap(),
            1
        );
    }

    #[test]
    fn the_kill_script_quotes_the_pidfile_and_signals_only_a_positive_pid() {
        assert_eq!(
            kill_script("/tmp/run dir/worker.pid"),
            format!(
                "pid=$(cat '/tmp/run dir/worker.pid' 2>/dev/null) || exit {NOT_RUNNING_EXIT}; case $pid in ''|0*|*[!0-9]*) exit {NOT_RUNNING_EXIT};; esac; kill -TERM \"$pid\" 2>/dev/null || exit {NOT_RUNNING_EXIT}"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_kill_script_refuses_a_pidfile_that_holds_no_positive_pid() {
        let scratch = crate::testing::ScratchDirGuard::new("worker-box-kill-script");
        let pidfile = scratch.path.join("run.pid");
        let run = || {
            let status = Command::new("sh")
                .args(["-c", &kill_script(pidfile.to_str().unwrap())])
                .status()
                .unwrap();
            exit_code(status)
        };

        assert_eq!(run(), NOT_RUNNING_EXIT);
        for content in ["", "0", "00", "-1", "1 2", "abc", "12x"] {
            fs::write(&pidfile, content).unwrap();
            assert_eq!(run(), NOT_RUNNING_EXIT, "{content:?}");
        }

        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        fs::write(&pidfile, sleeper.id().to_string()).unwrap();
        assert_eq!(run(), 0);
        assert!(!sleeper.wait().unwrap().success());
    }

    #[test]
    fn read_capped_keeps_the_cap_and_drains_the_rest() {
        let input = vec![7u8; 10];
        let mut reader = io::Cursor::new(input);

        assert_eq!(read_capped(&mut reader, 4).unwrap(), (vec![7u8; 4], true));
        assert_eq!(reader.position(), 10);
        assert_eq!(
            read_capped(io::Cursor::new(vec![7u8; 4]), 4).unwrap(),
            (vec![7u8; 4], false)
        );
    }

    #[test]
    fn box_stderr_loses_its_control_characters_and_blank_lines() {
        let stderr = b"warn: \x1b[31mred\x1b[0m\r\n\n  \x07\nbidi \xe2\x80\xaeevil\n\xff tail";

        assert_eq!(
            box_stderr_lines(stderr),
            ["warn: [31mred[0m", "bidi evil", "\u{FFFD} tail"]
        );
    }

    #[test]
    fn the_box_state_comes_from_the_status_column() {
        let listing = format!("SANDBOX STATUS\nother running\n{NAME} stopped\n");

        assert_eq!(box_state_in(&listing, NAME), BoxState::Stopped);
        assert_eq!(box_state_in(&listing, "other"), BoxState::Running);
        assert_eq!(box_state_in(&listing, "missing"), BoxState::Absent);
        assert_eq!(
            box_state_in(&format!("{NAME} stopped\n"), NAME),
            BoxState::Absent
        );
    }

    #[test]
    fn kits_that_declare_a_credential_are_withheld_from_a_worker_box() {
        let discovered = |handle: &str, capabilities: &[&str]| {
            let entries: Vec<String> = capabilities
                .iter()
                .map(|cap| format!("  - type: {cap}\n"))
                .collect();
            DiscoveredKit {
                dir: PathBuf::from(format!("/kits/{handle}")),
                handle: handle.to_string(),
                label: "config".to_string(),
                summary: kit::KitSummary::default(),
                doc: serde_yaml::from_str(&format!("capabilities:\n{}", entries.concat())).unwrap(),
            }
        };
        let kits = vec![
            discovered("net", &[kit::CAP_NETWORK_POLICY]),
            discovered("cred", &[kit::CAP_NETWORK_POLICY, kit::CAP_CREDENTIAL]),
            discovered("hooks", &[kit::CAP_LIFECYCLE]),
        ];

        let (kept, withheld) = without_credential_kits(kits);

        let handles = |kits: &[DiscoveredKit]| -> Vec<String> {
            kits.iter().map(|kit| kit.handle.clone()).collect()
        };
        assert_eq!(handles(&kept), ["net", "hooks"]);
        assert_eq!(handles(&withheld), ["cred"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_call_past_its_deadline_is_killed_and_reported() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let started = Instant::now();

        let err = run_to_deadline(&mut command, "sleep", &[], Some(Duration::from_millis(200)))
            .err()
            .unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(err.to_string().contains("did not finish within"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_call_inside_its_deadline_returns_its_status() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 4"]);

        let finished =
            run_to_deadline(&mut command, "sh", &[], Some(Duration::from_secs(30))).unwrap();

        assert_eq!(exit_code(finished.status), 4);
    }

    #[cfg(unix)]
    mod stubbed {
        use super::*;
        use crate::config::{CONFIG_FILE_NAME, VAULT_DATA_FILE_NAME};
        use crate::testing::{ScratchDirGuard, TestConfigDirGuard};
        use serde_yaml::Value;
        use serial_test::serial;
        use std::os::unix::fs::PermissionsExt;

        const CALL_END: &str = "\u{1e}";

        /// A stand-in for `sbx`, run by absolute path. It logs each call's argv, keeps
        /// the box list in `boxes`, copies what `cp` sends into `box/`, saves exec's
        /// stdin to `stdin`, answers the probe with the contents of `version`, and logs
        /// any call whose stdin is a terminal to `tty`. `stop` fails on a box that is
        /// not running, as the worst case of the real one; `stop_refuse` makes it fail
        /// on a running box, `stop_exit` makes it exit with that code after stopping,
        /// `rm_refuse` makes `rm` fail, and `cp_exit` makes `cp` exit with that code.
        /// The box's ready marker is the `marker` file: `exec touch` writes it unless
        /// `touch_exit` is set, `exec test -f` checks it, and `rm` deletes it. `version`
        /// is not logged; it prints `sbx_version`, prints `sbx_version_stderr` to
        /// stderr, and exits with the code in `sbx_version_exit`. A coyote exec prints
        /// `stderr` to stderr before `stdout`.
        const STUB_BODY: &str = r#"
if [ "$1" = version ]; then
    [ -f "$dir/sbx_version" ] && cat "$dir/sbx_version"
    [ -f "$dir/sbx_version_stderr" ] && cat "$dir/sbx_version_stderr" >&2
    [ -f "$dir/sbx_version_exit" ] && exit "$(cat "$dir/sbx_version_exit")"
    exit 0
fi
{ for arg in "$@"; do printf '%s\n' "$arg"; done; printf '\036\n'; } >> "$dir/calls"
[ -t 0 ] && echo "$1" >> "$dir/tty"
case "$1" in
ls)
    echo 'SANDBOX STATUS'
    [ -f "$dir/boxes" ] && cat "$dir/boxes"
    exit 0 ;;
create)
    echo "$3 running" >> "$dir/boxes" ;;
stop)
    grep -q "^$2 running\$" "$dir/boxes" 2>/dev/null || { echo "sandbox $2 is not running" >&2; exit 1; }
    [ -f "$dir/stop_refuse" ] && exit 1
    sed "s/^$2 running\$/$2 stopped/" "$dir/boxes" > "$dir/boxes.next"
    mv "$dir/boxes.next" "$dir/boxes"
    [ -f "$dir/stop_exit" ] && exit "$(cat "$dir/stop_exit")"
    exit 0 ;;
rm)
    grep -q "^$3 " "$dir/boxes" 2>/dev/null || { echo "sandbox $3 not found" >&2; exit 1; }
    [ -f "$dir/rm_refuse" ] && exit 1
    grep -v "^$3 " "$dir/boxes" > "$dir/boxes.next"
    mv "$dir/boxes.next" "$dir/boxes"
    rm -f "$dir/marker" ;;
cp)
    [ -f "$dir/cp_exit" ] && exit "$(cat "$dir/cp_exit")"
    mkdir -p "$dir/box"
    cp -R "$2" "$dir/box/" ;;
exec)
    shift
    interactive=
    while :; do
        case "$1" in
        -i) interactive=1; shift ;;
        -w) shift 2 ;;
        *) break ;;
        esac
    done
    shift
    case "$1" in
    test)
        [ -f "$dir/marker" ]
        exit ;;
    touch)
        [ -f "$dir/touch_exit" ] && exit "$(cat "$dir/touch_exit")"
        : > "$dir/marker"
        exit 0 ;;
    esac
    if [ "$1" != coyote ]; then
        [ -f "$dir/sh_exit" ] && exit "$(cat "$dir/sh_exit")"
        exit 0
    fi
    [ -n "$interactive" ] && cat > "$dir/stdin"
    if [ "$2" = --worker-run=probe ]; then
        [ -f "$dir/version" ] || { echo "error: unexpected argument '--worker-run' found" >&2; exit 2; }
        cat "$dir/version"
        exit 0
    fi
    [ -f "$dir/stderr" ] && cat "$dir/stderr" >&2
    [ -f "$dir/stdout" ] && cat "$dir/stdout"
    [ -f "$dir/exit" ] && exit "$(cat "$dir/exit")"
    exit 0 ;;
*)
    echo "unexpected sbx call: $1" >&2
    exit 64 ;;
esac
"#;

        struct Stub {
            scratch: ScratchDirGuard,
            sbx: Sbx,
        }

        impl Stub {
            fn new(label: &str) -> Self {
                let scratch = ScratchDirGuard::new(label);
                let path = scratch.path.join("sbx");
                let dir = scratch.path.to_str().unwrap();
                fs::write(
                    &path,
                    format!("#!/bin/sh\ndir={}\n{STUB_BODY}", shell_words::quote(dir)),
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                wait_until_runnable(&path);
                let sbx = Sbx {
                    program: path.to_str().unwrap().to_string(),
                };
                Self { scratch, sbx }
            }

            fn root(&self) -> &Path {
                &self.scratch.path
            }

            fn set(&self, file: &str, content: impl AsRef<[u8]>) {
                fs::write(self.root().join(file), content).unwrap();
            }

            fn add_box(&self) {
                self.set("boxes", format!("{NAME} running\n"));
            }

            fn listed(&self) -> String {
                fs::read_to_string(self.root().join("boxes")).unwrap_or_default()
            }

            fn calls(&self) -> Vec<Vec<String>> {
                assert!(
                    !self.root().join("tty").exists(),
                    "an sbx call saw a terminal on stdin"
                );
                let log = fs::read_to_string(self.root().join("calls")).unwrap_or_default();
                let calls: Vec<Vec<String>> = log
                    .split_terminator(&format!("{CALL_END}\n"))
                    .map(|call| call.lines().map(str::to_string).collect())
                    .collect();
                for call in &calls {
                    assert_ne!(call[0], "run", "{call:?}");
                    assert!(
                        !call
                            .iter()
                            .any(|arg| matches!(arg.as_str(), "-t" | "-it" | "--tty")),
                        "{call:?}"
                    );
                    if call[0] != "ls" {
                        assert!(
                            call.iter()
                                .any(|arg| arg == NAME || arg.starts_with(&format!("{NAME}:"))),
                            "{call:?}"
                        );
                    }
                    assert!(
                        call.iter().all(|arg| !arg.starts_with("coyote-work-")
                            || arg == NAME
                            || arg.starts_with(&format!("{NAME}:"))),
                        "{call:?}"
                    );
                }
                calls
            }

            fn sent_to_box(&self) -> Vec<String> {
                let mut entries: Vec<String> = fs::read_dir(self.root().join("box"))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                entries.sort();
                entries
            }
        }

        /// The stub was open for writing a moment ago, and a child forked by another
        /// test thread can hold that descriptor until it execs, so running it fails
        /// with ETXTBSY until then.
        fn wait_until_runnable(path: &Path) {
            for _ in 0..20 {
                match Command::new(path).arg("version").status() {
                    Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy => {
                        thread::sleep(std::time::Duration::from_millis(50));
                    }
                    status => {
                        assert!(status.unwrap().success());
                        return;
                    }
                }
            }
            panic!("the sbx stub at {} never became runnable", path.display());
        }

        fn args(list: &[&str]) -> Vec<String> {
            list.iter().map(|arg| arg.to_string()).collect()
        }

        fn write_host_config_dir(config: &TestConfigDirGuard) {
            let dir = &config.path;
            fs::write(
                dir.join(CONFIG_FILE_NAME),
                "model: openai:gpt-4o\nmesh:\n  enabled: true\n  worker:\n    profiles: {}\n",
            )
            .unwrap();
            fs::write(dir.join(VAULT_DATA_FILE_NAME), "secret: x\n").unwrap();
            fs::create_dir_all(dir.join("mesh")).unwrap();
            fs::write(dir.join("mesh").join("identity"), "id").unwrap();
            let agent = dir.join("agents").join("a");
            fs::create_dir_all(agent.join("sessions")).unwrap();
            fs::write(agent.join("config.yaml"), "x: 1\n").unwrap();
            fs::write(agent.join("sessions").join("s.yaml"), "history\n").unwrap();
            fs::create_dir_all(dir.join("roles")).unwrap();
            fs::write(dir.join("roles").join("r.md"), "role\n").unwrap();
            fs::create_dir_all(dir.join("functions")).unwrap();
            fs::write(dir.join("functions").join("f.sh"), "#!/bin/sh\n").unwrap();
            fs::create_dir_all(dir.join("skills").join("s")).unwrap();
            fs::write(dir.join("skills").join("s").join("SKILL.md"), "skill\n").unwrap();
            let oauth = paths::oauth_tokens_dir();
            fs::create_dir_all(&oauth).unwrap();
            fs::write(oauth.join("openai_oauth_tokens.json"), "{}").unwrap();
        }

        /// A workspace reached through a symlinked parent, so its canonical spelling
        /// differs from the one passed in.
        fn symlinked_workspace(root: &Path) -> (PathBuf, PathBuf) {
            let real = root.join("real");
            fs::create_dir_all(real.join("ws")).unwrap();
            std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
            let given = root.join("link").join("ws");
            let canonical = fs::canonicalize(&given).unwrap();
            assert_ne!(given, canonical);
            (given, canonical)
        }

        #[test]
        #[serial]
        fn prepare_creates_the_box_on_the_canonical_workspace_with_the_worker_config() {
            let config = TestConfigDirGuard::new("worker-box-prepare");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare");
            let (given, canonical) = symlinked_workspace(stub.root());
            let canonical_str = canonical.to_str().unwrap();

            let prepared = stub.sbx.prepare(&name(), &given).unwrap();

            assert_eq!(
                prepared,
                Prepared {
                    workspace: canonical.clone(),
                    created: true,
                }
            );
            let calls = stub.calls();
            let kit = resolve_kit_path().unwrap();
            assert_eq!(calls[0], args(&["ls"]));
            assert_eq!(
                calls[1],
                args(&[
                    "create",
                    "--name",
                    NAME,
                    kit.to_str().unwrap(),
                    canonical_str
                ])
            );
            let config_dest = format!("{NAME}:/home/agent/.config/coyote/");
            let mut sources: Vec<String> = calls
                .iter()
                .filter(|call| call[0] == "cp")
                .map(|call| {
                    assert_eq!(call.len(), 3, "{call:?}");
                    assert_eq!(call[2], config_dest);
                    Path::new(&call[1])
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            sources.sort();
            assert_eq!(
                sources,
                ["agents", "config.yaml", "functions", "roles", "skills"]
            );
            assert!(
                !calls.iter().flatten().any(|arg| arg.contains("oauth")),
                "{calls:?}"
            );
            let [.., copy_tail, mark] = calls.as_slice() else {
                panic!("{calls:?}");
            };
            assert_eq!(copy_tail[..4], args(&["exec", NAME, "sh", "-c"]));
            assert_eq!(*mark, args(&["exec", NAME, "touch", READY_MARKER]));
            assert!(stub.root().join("marker").is_file());

            assert_eq!(
                stub.sent_to_box(),
                ["agents", "config.yaml", "functions", "roles", "skills"]
            );
            let box_dir = stub.root().join("box");
            assert!(
                box_dir
                    .join("agents")
                    .join("a")
                    .join("config.yaml")
                    .is_file()
            );
            assert!(!box_dir.join("agents").join("a").join("sessions").exists());
            let written: Value =
                serde_yaml::from_str(&fs::read_to_string(box_dir.join(CONFIG_FILE_NAME)).unwrap())
                    .unwrap();
            assert_eq!(written["mesh"]["enabled"], Value::Bool(false));
            assert!(written["mesh"].get("worker").is_none(), "{written:?}");
            assert_eq!(written["model"], Value::from("openai:gpt-4o"));
        }

        #[test]
        #[serial]
        fn prepare_sends_a_host_config_that_already_fits_as_it_is() {
            let config = TestConfigDirGuard::new("worker-box-prepare-fits");
            write_host_config_dir(&config);
            let host = "mesh:\n  enabled: false\n";
            fs::write(config.path.join(CONFIG_FILE_NAME), host).unwrap();
            let stub = Stub::new("worker-box-prepare-fits");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            stub.sbx.prepare(&name(), &workspace).unwrap();

            assert_eq!(
                fs::read_to_string(stub.root().join("box").join(CONFIG_FILE_NAME)).unwrap(),
                host
            );
        }

        #[test]
        #[serial]
        fn prepare_reuses_an_existing_box_marked_ready() {
            let config = TestConfigDirGuard::new("worker-box-prepare-again");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-again");
            stub.add_box();
            stub.set("marker", "");
            let (given, canonical) = symlinked_workspace(stub.root());

            assert_eq!(
                stub.sbx.prepare(&name(), &given).unwrap(),
                Prepared {
                    workspace: canonical,
                    created: false,
                }
            );

            assert_eq!(
                stub.calls(),
                [
                    args(&["ls"]),
                    args(&["exec", NAME, "test", "-f", READY_MARKER])
                ]
            );
        }

        #[test]
        #[serial]
        fn prepare_creates_an_existing_box_without_the_ready_marker_again() {
            let config = TestConfigDirGuard::new("worker-box-prepare-unmarked");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-unmarked");
            stub.add_box();
            let workspace = fs::canonicalize(stub.root()).unwrap();

            assert!(stub.sbx.prepare(&name(), &workspace).unwrap().created);

            let calls = stub.calls();
            assert_eq!(
                calls[..4],
                [
                    args(&["ls"]),
                    args(&["exec", NAME, "test", "-f", READY_MARKER]),
                    args(&["ls"]),
                    args(&["rm", "-f", NAME]),
                ]
            );
            assert_eq!(calls[4][0], "create", "{calls:?}");
            assert_eq!(
                *calls.last().unwrap(),
                args(&["exec", NAME, "touch", READY_MARKER])
            );
            assert_eq!(stub.listed(), format!("{NAME} running\n"));
            assert!(stub.root().join("marker").is_file());
        }

        #[test]
        #[serial]
        fn prepare_refuses_an_unmarked_box_it_cannot_remove() {
            let config = TestConfigDirGuard::new("worker-box-prepare-unmarked-stuck");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-unmarked-stuck");
            stub.add_box();
            stub.set("rm_refuse", "");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            let err = stub.sbx.prepare(&name(), &workspace).unwrap_err();

            assert!(
                format!("{err:#}").contains("never finished setup"),
                "{err:#}"
            );
            let calls = stub.calls();
            assert!(!calls.iter().any(|call| call[0] == "create"), "{calls:?}");
            assert_eq!(stub.listed(), format!("{NAME} running\n"));
        }

        const NETWORK_ONLY_MIXIN: &str = r#"# syntax=docker/sandbox-kit:3
schemaVersion: "3"
kind: mixin
capabilities:
  - type: com.docker.sandbox/network-policy@1
    config:
      runtime:
        allow: [api.example.com]
"#;

        const CREDENTIAL_MIXIN: &str = r#"# syntax=docker/sandbox-kit:3
schemaVersion: "3"
kind: mixin
capabilities:
  - type: com.docker.sandbox/network-policy@1
    config:
      runtime:
        allow: [api.example.com]
  - type: com.docker.sandbox/credential@1
    config:
      service: example
      apiKey:
        name: EXAMPLE_KEY
        proxyManaged: true
        inject:
          - domain: api.example.com
            header: Authorization
            format: Bearer %s
"#;

        fn write_config_kit(config: &TestConfigDirGuard, handle: &str, yaml: &str) -> PathBuf {
            let dir = paths::kits_dir(&config.path).join(handle);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{handle}.yaml")), yaml).unwrap();
            dir
        }

        #[test]
        #[serial]
        fn prepare_attaches_no_kit_that_declares_a_credential() {
            let config = TestConfigDirGuard::new("worker-box-prepare-kits");
            write_host_config_dir(&config);
            let net = write_config_kit(&config, "net", NETWORK_ONLY_MIXIN);
            let cred = write_config_kit(&config, "cred", CREDENTIAL_MIXIN);
            let stub = Stub::new("worker-box-prepare-kits");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            stub.sbx.prepare(&name(), &workspace).unwrap();

            let calls = stub.calls();
            let create = calls.iter().find(|call| call[0] == "create").unwrap();
            let kits: Vec<&str> = create
                .windows(2)
                .filter(|pair| pair[0] == "--kit")
                .map(|pair| pair[1].as_str())
                .collect();
            assert_eq!(kits, [net.to_str().unwrap()]);
            assert!(
                !create.iter().any(|arg| arg == cred.to_str().unwrap()),
                "{create:?}"
            );
        }

        #[test]
        #[serial]
        fn prepare_removes_the_box_when_the_config_copy_fails() {
            let config = TestConfigDirGuard::new("worker-box-prepare-cp-fails");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-cp-fails");
            stub.set("cp_exit", "1");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            assert!(stub.sbx.prepare(&name(), &workspace).is_err());

            let calls = stub.calls();
            let first_cp = calls.iter().position(|call| call[0] == "cp").unwrap();
            assert!(
                calls[first_cp..].contains(&args(&["rm", "-f", NAME])),
                "{calls:?}"
            );
            assert_eq!(stub.listed(), "");
        }

        #[test]
        #[serial]
        fn prepare_removes_the_box_when_the_ready_marker_cannot_be_written() {
            let config = TestConfigDirGuard::new("worker-box-prepare-mark-fails");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-mark-fails");
            stub.set("touch_exit", "1");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            assert!(stub.sbx.prepare(&name(), &workspace).is_err());

            let calls = stub.calls();
            let mark = calls
                .iter()
                .position(|call| *call == args(&["exec", NAME, "touch", READY_MARKER]))
                .unwrap();
            assert!(
                calls[mark..].contains(&args(&["rm", "-f", NAME])),
                "{calls:?}"
            );
            assert_eq!(stub.listed(), "");
        }

        #[test]
        #[serial]
        fn prepare_reuses_an_existing_stopped_box_marked_ready() {
            let config = TestConfigDirGuard::new("worker-box-prepare-stopped");
            write_host_config_dir(&config);
            let stub = Stub::new("worker-box-prepare-stopped");
            stub.set("boxes", format!("{NAME} stopped\n"));
            stub.set("marker", "");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            stub.sbx.prepare(&name(), &workspace).unwrap();

            assert_eq!(
                stub.calls(),
                [
                    args(&["ls"]),
                    args(&["exec", NAME, "test", "-f", READY_MARKER])
                ]
            );
        }

        #[test]
        #[serial]
        fn prepare_without_a_host_config_creates_nothing() {
            let _config = TestConfigDirGuard::new("worker-box-prepare-no-config");
            let stub = Stub::new("worker-box-prepare-no-config");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            let err = stub.sbx.prepare(&name(), &workspace).unwrap_err();

            assert!(format!("{err:#}").contains("config.yaml"), "{err:#}");
            assert_eq!(stub.calls(), [args(&["ls"])]);
        }

        #[test]
        fn prepare_refuses_a_relative_or_missing_workspace() {
            let stub = Stub::new("worker-box-prepare-bad-ws");

            let relative = stub.sbx.prepare(&name(), Path::new("ws")).unwrap_err();
            let missing = stub
                .sbx
                .prepare(&name(), &stub.root().join("missing"))
                .unwrap_err();

            assert!(relative.to_string().contains("absolute"), "{relative}");
            assert!(missing.to_string().contains("does not exist"), "{missing}");
            assert!(stub.calls().is_empty());
        }

        #[test]
        fn exec_pipes_stdin_through_and_returns_the_exit_status() {
            let stub = Stub::new("worker-box-exec");
            stub.set("stdout", "out\n");
            stub.set("exit", "7");
            let (given, canonical) = symlinked_workspace(stub.root());
            let stdin = b"{\"v\":1}\nplan bytes\n";
            let forwarded = [OsString::from("--worker-run=exec"), OsString::from("x")];

            let output = stub.sbx.exec(&name(), &given, &forwarded, stdin).unwrap();

            assert_eq!(
                output,
                ExecOutput {
                    code: 7,
                    stdout: b"out\n".to_vec(),
                    truncated: false,
                }
            );
            assert_eq!(fs::read(stub.root().join("stdin")).unwrap(), stdin);
            assert_eq!(
                stub.calls(),
                [args(&[
                    "exec",
                    "-i",
                    "-w",
                    canonical.to_str().unwrap(),
                    NAME,
                    "coyote",
                    "--worker-run=exec",
                    "x"
                ])]
            );
        }

        #[test]
        fn exec_keeps_only_the_capped_stdout() {
            let stub = Stub::new("worker-box-exec-cap");
            stub.set("stdout", vec![b'a'; EXEC_STDOUT_CAP + 4096]);
            let workspace = fs::canonicalize(stub.root()).unwrap();

            let output = stub.sbx.exec(&name(), &workspace, &[], &[]).unwrap();

            assert_eq!(output.code, 0);
            assert_eq!(output.stdout, vec![b'a'; EXEC_STDOUT_CAP]);
            assert!(output.truncated);
        }

        #[test]
        fn exec_keeps_its_stdout_when_the_box_floods_stderr_past_the_cap() {
            let stub = Stub::new("worker-box-exec-stderr");
            stub.set("stderr", vec![b'e'; EXEC_STDOUT_CAP * 2]);
            stub.set("stdout", "out\n");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            let output = stub.sbx.exec(&name(), &workspace, &[], &[]).unwrap();

            assert_eq!(output.code, 0);
            assert_eq!(output.stdout, b"out\n");
            assert!(!output.truncated);
        }

        #[test]
        fn kill_in_box_signals_the_pid_in_the_pidfile() {
            let stub = Stub::new("worker-box-kill");
            stub.add_box();
            let pidfile = Path::new("/tmp/coyote work/run.pid");

            assert_eq!(
                stub.sbx.kill_in_box(&name(), pidfile).unwrap(),
                KillOutcome::Signalled
            );

            assert_eq!(
                stub.calls(),
                [
                    args(&["ls"]),
                    args(&[
                        "exec",
                        NAME,
                        "sh",
                        "-c",
                        &kill_script("/tmp/coyote work/run.pid")
                    ])
                ]
            );
        }

        #[test]
        fn kill_in_box_reports_a_run_that_is_already_gone() {
            let stub = Stub::new("worker-box-kill-gone");
            stub.add_box();
            stub.set("sh_exit", NOT_RUNNING_EXIT.to_string());
            let pidfile = Path::new("/tmp/run.pid");

            assert_eq!(
                stub.sbx.kill_in_box(&name(), pidfile).unwrap(),
                KillOutcome::NotRunning
            );

            stub.set("sh_exit", "1");
            assert!(stub.sbx.kill_in_box(&name(), pidfile).is_err());
        }

        #[test]
        fn kill_in_an_absent_box_reports_not_running() {
            let stub = Stub::new("worker-box-kill-absent");

            assert_eq!(
                stub.sbx
                    .kill_in_box(&name(), Path::new("/tmp/run.pid"))
                    .unwrap(),
                KillOutcome::NotRunning
            );
            assert_eq!(stub.calls(), [args(&["ls"])]);
        }

        #[test]
        fn stop_twice_then_remove_runs_stop_once() {
            let stub = Stub::new("worker-box-stop-rm");
            stub.add_box();

            stub.sbx.stop(&name()).unwrap();
            stub.sbx.stop(&name()).unwrap();
            stub.sbx.remove(&name()).unwrap();

            assert_eq!(
                stub.calls(),
                [
                    args(&["ls"]),
                    args(&["stop", NAME]),
                    args(&["ls"]),
                    args(&["ls"]),
                    args(&["rm", "-f", NAME]),
                ]
            );
            assert_eq!(stub.listed(), "");
        }

        #[test]
        fn a_stop_that_fails_but_leaves_the_box_stopped_succeeds() {
            let stub = Stub::new("worker-box-stop-fails-stopped");
            stub.add_box();
            stub.set("stop_exit", "1");

            stub.sbx.stop(&name()).unwrap();

            assert_eq!(
                stub.calls(),
                [args(&["ls"]), args(&["stop", NAME]), args(&["ls"])]
            );
            assert_eq!(stub.listed(), format!("{NAME} stopped\n"));
        }

        #[test]
        fn a_stop_that_fails_on_a_running_box_is_an_error() {
            let stub = Stub::new("worker-box-stop-refused");
            stub.add_box();
            stub.set("stop_refuse", "");

            let err = stub.sbx.stop(&name()).unwrap_err();

            assert!(err.to_string().contains("sbx stop"), "{err}");
        }

        #[test]
        fn kill_in_a_stopped_box_reports_not_running() {
            let stub = Stub::new("worker-box-kill-stopped");
            stub.set("boxes", format!("{NAME} stopped\n"));

            assert_eq!(
                stub.sbx
                    .kill_in_box(&name(), Path::new("/tmp/run.pid"))
                    .unwrap(),
                KillOutcome::NotRunning
            );
            assert_eq!(stub.calls(), [args(&["ls"])]);
        }

        #[test]
        fn stop_and_remove_succeed_on_an_absent_box() {
            let stub = Stub::new("worker-box-absent");

            stub.sbx.stop(&name()).unwrap();
            stub.sbx.remove(&name()).unwrap();

            assert_eq!(stub.calls(), [args(&["ls"]), args(&["ls"])]);
        }

        #[test]
        fn probe_reports_the_box_protocol_version() {
            let stub = Stub::new("worker-box-probe");
            let workspace = fs::canonicalize(stub.root()).unwrap();
            stub.set("version", format!("{PROTOCOL_VERSION}\n"));

            assert_eq!(
                stub.sbx.probe(&name(), &workspace).unwrap(),
                ProbeOutcome::Ready {
                    version: PROTOCOL_VERSION
                }
            );

            let calls = stub.calls();
            let mut expected = args(&[
                "exec",
                "-i",
                "-w",
                workspace.to_str().unwrap(),
                NAME,
                "coyote",
            ]);
            expected.extend(args(&["--worker-run=probe"]));
            assert_eq!(calls, [expected]);
        }

        #[test]
        fn probe_reports_a_version_mismatch() {
            let stub = Stub::new("worker-box-probe-mismatch");
            let workspace = fs::canonicalize(stub.root()).unwrap();
            stub.set("version", format!("{}\n", PROTOCOL_VERSION + 1));

            assert_eq!(
                stub.sbx.probe(&name(), &workspace).unwrap(),
                ProbeOutcome::VersionMismatch {
                    expected: PROTOCOL_VERSION,
                    found: PROTOCOL_VERSION + 1
                }
            );
        }

        #[test]
        fn probe_reports_a_coyote_without_the_run_protocol() {
            let stub = Stub::new("worker-box-probe-old");
            let workspace = fs::canonicalize(stub.root()).unwrap();

            assert_eq!(
                stub.sbx.probe(&name(), &workspace).unwrap(),
                ProbeOutcome::LacksRunProtocol { exit_code: 2 }
            );
        }

        #[test]
        fn ensure_ready_accepts_a_supported_sbx_version() {
            let stub = Stub::new("worker-box-ready");
            stub.set("sbx_version", "sbx version v0.46.0 abc\n");

            stub.sbx.ensure_ready().unwrap();

            assert!(stub.calls().is_empty());
        }

        #[test]
        fn ensure_ready_reads_a_version_printed_to_stderr() {
            let stub = Stub::new("worker-box-ready-stderr");
            stub.set("sbx_version_stderr", "sbx version v0.46.0 abc\n");

            stub.sbx.ensure_ready().unwrap();
        }

        #[test]
        fn ensure_ready_refuses_output_without_a_version() {
            let stub = Stub::new("worker-box-ready-unreadable");
            stub.set("sbx_version", "sbx version unknown\n");

            let err = stub.sbx.ensure_ready().unwrap_err();

            assert!(
                format!("{err:#}").contains("upgrade Docker Sandboxes"),
                "{err:#}"
            );
        }

        #[test]
        fn ensure_ready_refuses_a_failing_sbx_version() {
            let stub = Stub::new("worker-box-ready-exit");
            stub.set("sbx_version", "sbx version v0.46.0\n");
            stub.set("sbx_version_exit", "1");

            let err = stub.sbx.ensure_ready().unwrap_err();

            assert!(
                format!("{err:#}").contains("upgrade Docker Sandboxes"),
                "{err:#}"
            );
        }

        #[test]
        fn ensure_ready_refuses_an_old_sbx() {
            let stub = Stub::new("worker-box-ready-old");
            stub.set("sbx_version", "sbx version v0.44.9\n");

            let err = stub.sbx.ensure_ready().unwrap_err();

            assert!(err.to_string().contains("too old"), "{err}");
        }

        #[test]
        fn ensure_ready_refuses_a_missing_sbx() {
            let stub = Stub::new("worker-box-ready-missing");
            let sbx = Sbx {
                program: stub.root().join("missing").to_str().unwrap().to_string(),
            };

            let err = sbx.ensure_ready().unwrap_err();

            assert!(
                err.to_string().contains("Install Docker Sandboxes"),
                "{err}"
            );
        }
    }

    mod local_staging {
        use super::*;
        use crate::testing::{EnvVarGuard, ScratchDirGuard, TestConfigDirGuard};
        use serial_test::serial;

        /// An owner with a config dir, a vault under its own `XDG_CONFIG_HOME` and an
        /// OAuth token, and an empty worker state dir.
        struct Owner {
            config: TestConfigDirGuard,
            _xdg: EnvVarGuard,
            scratch: ScratchDirGuard,
            state: PathBuf,
        }

        impl Owner {
            fn new(label: &str) -> Self {
                let config = TestConfigDirGuard::new(label);
                let scratch = ScratchDirGuard::new(label);
                let xdg = EnvVarGuard::set("XDG_CONFIG_HOME", scratch.path.join("xdg"));
                let state = scratch.path.join("state");
                fs::create_dir(&state).unwrap();
                let owner = Self {
                    config,
                    _xdg: xdg,
                    scratch,
                    state,
                };
                owner.write(
                    CONFIG_FILE_NAME,
                    &format!(
                        "model: openai:gpt-4o\nvault_password_file: '{}'\nmesh:\n  enabled: true\n  worker:\n    profiles: {{}}\n",
                        owner.password_file().display()
                    ),
                );
                fs::write(owner.password_file(), "owner-password\n").unwrap();
                for (rel, content) in [
                    ("sessions/mine.yaml", "owner session\n"),
                    ("mesh/identity", "id"),
                    ("mesh/trust.yaml", "trusted: []\n"),
                    ("mesh-pins.yaml", "pins: []\n"),
                    ("agents/a/config.yaml", "x: 1\n"),
                    ("agents/a/sessions/s.yaml", "agent session\n"),
                    ("roles/r.md", "role\n"),
                    ("functions/f.sh", "#!/bin/sh\n"),
                    ("skills/s/SKILL.md", "skill\n"),
                    ("memory/m.md", "memory\n"),
                ] {
                    owner.write(rel, content);
                }
                let vault = owner.vault_file();
                fs::create_dir_all(vault.parent().unwrap()).unwrap();
                fs::write(&vault, "FAKE_KEY: sealed\n").unwrap();
                let oauth = paths::oauth_tokens_dir();
                fs::create_dir_all(&oauth).unwrap();
                fs::write(oauth.join("openai_oauth_tokens.json"), "{}").unwrap();
                owner
            }

            fn write(&self, rel: &str, content: &str) {
                let path = self.config.path.join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }

            fn password_file(&self) -> PathBuf {
                self.scratch.path.join("password")
            }

            fn vault_file(&self) -> PathBuf {
                gman::config::get_config_file_path()
                    .unwrap()
                    .with_file_name(VAULT_DATA_FILE_NAME)
            }

            fn staged(&self) -> PathBuf {
                staged_config_dir(&self.state)
            }

            fn stage(&self) {
                stage_local(&self.state).unwrap();
            }

            fn staged_config(&self) -> Value {
                serde_yaml::from_str(
                    &fs::read_to_string(self.staged().join(CONFIG_FILE_NAME)).unwrap(),
                )
                .unwrap()
            }

            fn pinned_password_file(&self) -> PathBuf {
                PathBuf::from(
                    self.staged_config()["vault_password_file"]
                        .as_str()
                        .unwrap(),
                )
            }
        }

        fn names(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        #[test]
        #[serial]
        fn stage_local_copies_the_owner_config_but_no_sessions_or_mesh_state() {
            let owner = Owner::new("stage-local-copy");

            owner.stage();

            let staged = owner.staged();
            assert_eq!(staged, owner.state.join("coyote"));
            assert_eq!(
                names(&staged),
                [
                    "agents",
                    "config.yaml",
                    "functions",
                    "memory",
                    "mesh-pins.yaml",
                    "roles",
                    "skills",
                    "vault.yml"
                ]
            );
            assert_eq!(names(&staged.join("agents").join("a")), ["config.yaml"]);
            assert_eq!(
                fs::read_to_string(staged.join("memory").join("m.md")).unwrap(),
                "memory\n"
            );
            assert_eq!(
                fs::read_to_string(staged.join(VAULT_DATA_FILE_NAME)).unwrap(),
                "FAKE_KEY: sealed\n"
            );
            assert_eq!(
                fs::read_to_string(owner.state.join("oauth").join("openai_oauth_tokens.json"))
                    .unwrap(),
                "{}"
            );
            let config = owner.staged_config();
            assert_eq!(config["mesh"]["enabled"], Value::Bool(false));
            assert!(config["mesh"].get("worker").is_none(), "{config:?}");
            assert_eq!(owner.pinned_password_file(), owner.password_file());
            assert_eq!(names(&owner.state), ["coyote", "oauth"]);
        }

        #[cfg(unix)]
        #[test]
        #[serial]
        fn stage_local_keeps_the_vault_and_tokens_owner_only() {
            use std::os::unix::fs::PermissionsExt;

            let owner = Owner::new("stage-local-modes");

            owner.stage();

            for path in [
                owner.staged().join(VAULT_DATA_FILE_NAME),
                owner.state.join("oauth").join("openai_oauth_tokens.json"),
            ] {
                let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{}", path.display());
            }
        }

        #[test]
        #[serial]
        fn stage_local_without_an_owner_vault_stages_none() {
            let owner = Owner::new("stage-local-no-vault");
            fs::remove_file(owner.vault_file()).unwrap();

            owner.stage();

            assert!(!owner.staged().join(VAULT_DATA_FILE_NAME).exists());
        }

        #[cfg(unix)]
        #[test]
        #[serial]
        fn stage_local_pins_a_relative_password_file_against_the_cwd() {
            let owner = Owner::new("stage-local-relative");
            let cwd = std::env::current_dir().unwrap();
            let up = "../".repeat(cwd.components().count());
            let relative = format!(
                "{up}{}",
                owner.password_file().strip_prefix("/").unwrap().display()
            );
            owner.write(
                CONFIG_FILE_NAME,
                &format!("model: openai:gpt-4o\nvault_password_file: '{relative}'\n"),
            );

            owner.stage();

            let pinned = owner.pinned_password_file();
            assert!(pinned.is_absolute(), "{}", pinned.display());
            assert_eq!(
                fs::canonicalize(pinned).unwrap(),
                fs::canonicalize(owner.password_file()).unwrap()
            );
        }

        #[test]
        #[serial]
        fn stage_local_pins_the_owner_default_password_file_when_none_is_set() {
            let owner = Owner::new("stage-local-default-password");
            owner.write(CONFIG_FILE_NAME, "model: openai:gpt-4o\n");

            owner.stage();

            assert_eq!(
                owner.pinned_password_file(),
                gman::config::Config::local_provider_password_file()
            );
        }

        #[test]
        #[serial]
        fn stage_local_pins_a_relative_local_provider_password_file() {
            let owner = Owner::new("stage-local-provider");
            owner.write(
                CONFIG_FILE_NAME,
                "model: openai:gpt-4o\nsecrets_provider:\n  type: local\n  password_file: pw\n",
            );

            owner.stage();

            let config = owner.staged_config();
            assert_eq!(
                config["secrets_provider"]["password_file"].as_str(),
                std::env::current_dir().unwrap().join("pw").to_str()
            );
            assert!(config.get("vault_password_file").is_none(), "{config:?}");
        }

        #[test]
        #[serial]
        fn stage_local_leaves_out_a_password_file_kept_in_the_config_dir() {
            let owner = Owner::new("stage-local-password-in-config");
            let password_file = owner.config.path.join("vault-password");
            owner.write("vault-password", "owner-password\n");
            owner.write(
                CONFIG_FILE_NAME,
                &format!(
                    "model: openai:gpt-4o\nvault_password_file: '{}'\n",
                    password_file.display()
                ),
            );

            owner.stage();

            assert!(
                !owner.staged().join("vault-password").exists(),
                "{:?}",
                names(&owner.staged())
            );
            assert!(owner.staged().join("memory").join("m.md").is_file());
            let pinned = owner.pinned_password_file();
            assert!(pinned.is_absolute(), "{}", pinned.display());
            assert_eq!(fs::read_to_string(pinned).unwrap(), "owner-password\n");
        }

        #[test]
        #[serial]
        fn stage_local_leaves_out_a_provider_password_file_in_a_config_subdir() {
            let owner = Owner::new("stage-local-password-in-subdir");
            owner.write("secrets/pw", "owner-password\n");
            owner.write("secrets/notes.md", "kept\n");
            let spelled = owner
                .config
                .path
                .join("memory")
                .join("..")
                .join("secrets")
                .join("pw");
            owner.write(
                CONFIG_FILE_NAME,
                &format!(
                    "model: openai:gpt-4o\nsecrets_provider:\n  type: local\n  password_file: '{}'\n",
                    spelled.display()
                ),
            );

            owner.stage();

            assert_eq!(names(&owner.staged().join("secrets")), ["notes.md"]);
            let pinned = PathBuf::from(
                owner.staged_config()["secrets_provider"]["password_file"]
                    .as_str()
                    .unwrap(),
            );
            assert!(pinned.is_absolute(), "{}", pinned.display());
            assert_eq!(fs::read_to_string(pinned).unwrap(), "owner-password\n");
        }

        #[test]
        #[serial]
        fn restaging_keeps_the_runs_sessions_and_refreshes_everything_else() {
            let owner = Owner::new("stage-local-restage");
            owner.write("agents/b/config.yaml", "y: 1\n");
            owner.write("roles/old.md", "old\n");
            owner.stage();
            let staged = owner.staged();
            fs::create_dir_all(staged.join("sessions")).unwrap();
            fs::write(staged.join("sessions").join("x.yaml"), "run session\n").unwrap();
            fs::create_dir_all(staged.join("agents").join("a").join("sessions")).unwrap();
            fs::write(
                staged
                    .join("agents")
                    .join("a")
                    .join("sessions")
                    .join("y.yaml"),
                "run agent session\n",
            )
            .unwrap();
            fs::write(staged.join("stray.txt"), "written by the run\n").unwrap();
            fs::remove_dir_all(owner.config.path.join("agents").join("a")).unwrap();
            fs::remove_dir_all(owner.config.path.join("agents").join("b")).unwrap();
            owner.write("agents/c/config.yaml", "z: 1\n");
            fs::remove_file(owner.config.path.join("roles").join("old.md")).unwrap();
            owner.write("roles/r.md", "edited role\n");

            owner.stage();

            assert_eq!(
                fs::read_to_string(staged.join("sessions").join("x.yaml")).unwrap(),
                "run session\n"
            );
            assert_eq!(names(&staged.join("agents")), ["a", "c"]);
            assert_eq!(names(&staged.join("agents").join("a")), ["sessions"]);
            assert_eq!(
                fs::read_to_string(staged.join("agents/a/sessions/y.yaml")).unwrap(),
                "run agent session\n"
            );
            assert_eq!(names(&staged.join("roles")), ["r.md"]);
            assert_eq!(
                fs::read_to_string(staged.join("roles").join("r.md")).unwrap(),
                "edited role\n"
            );
            assert!(!staged.join("stray.txt").exists());
            assert_eq!(names(&owner.state), ["coyote", "oauth"]);
        }

        #[test]
        #[serial]
        fn stage_local_without_an_owner_config_yaml_fails_and_leaves_the_staged_copy() {
            let owner = Owner::new("stage-local-missing");
            owner.stage();
            let before = fs::read_to_string(owner.staged().join(CONFIG_FILE_NAME)).unwrap();
            fs::remove_file(owner.config.path.join(CONFIG_FILE_NAME)).unwrap();

            let err = stage_local(&owner.state).unwrap_err();

            assert!(format!("{err:#}").contains("owner config"), "{err:#}");
            assert_eq!(
                fs::read_to_string(owner.staged().join(CONFIG_FILE_NAME)).unwrap(),
                before
            );
            assert!(owner.staged().join("roles").join("r.md").exists());
        }

        #[cfg(unix)]
        #[test]
        #[serial]
        fn a_symlink_in_the_state_dir_is_replaced_never_followed() {
            let owner = Owner::new("stage-local-symlink");
            let elsewhere = owner.scratch.path.join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            fs::write(elsewhere.join("keep.txt"), "keep\n").unwrap();
            std::os::unix::fs::symlink(&elsewhere, owner.staged()).unwrap();
            std::os::unix::fs::symlink(&elsewhere, owner.state.join("oauth")).unwrap();

            owner.stage();

            assert_eq!(names(&elsewhere), ["keep.txt"]);
            for dir in [owner.staged(), owner.state.join("oauth")] {
                assert!(
                    fs::symlink_metadata(&dir).unwrap().is_dir(),
                    "{}",
                    dir.display()
                );
            }
            assert!(owner.staged().join(CONFIG_FILE_NAME).is_file());
        }

        #[test]
        #[serial]
        fn stage_local_removes_leftover_staging_dirs_without_following_links() {
            let owner = Owner::new("stage-local-sweep");
            let leftover = owner.state.join(format!("{STAGING_DIR_PREFIX}x"));
            fs::create_dir(&leftover).unwrap();
            fs::write(leftover.join(CONFIG_FILE_NAME), "api_key: secret\n").unwrap();
            let elsewhere = owner.scratch.path.join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            fs::write(elsewhere.join("keep.txt"), "keep\n").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(
                &elsewhere,
                owner.state.join(format!("{STAGING_DIR_PREFIX}y")),
            )
            .unwrap();

            owner.stage();

            assert_eq!(names(&owner.state), ["coyote", "oauth"]);
            assert_eq!(names(&elsewhere), ["keep.txt"]);
        }
    }
}
