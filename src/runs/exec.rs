//! The hidden `--runs-exec` process the daemon starts for every run: it
//! runs the stored invocation as a child and timestamps its output lines
//! into the run's log.

use super::model::{RunId, RunUsage};
use super::paths::{RunsPaths, locator_names};
use super::records::{self, RunMeta};
use super::submit::EnvBase;
use crate::config::RunStatsSnapshot;
use crate::utils::SHELL;
use crate::vault::Vault;
use anyhow::{Context, Result, bail};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const RUN_ID_ENV: &str = "COYOTE_RUN_ID";
const RUN_CHILD_FLAG: &str = "--runs-child-of";
/// Replaces the run child's executable in debug builds, so a test can run
/// a script in its place.
#[cfg(debug_assertions)]
pub(crate) const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
/// How long the output of an exited child may still arrive, for a process
/// it left behind holding the pipes.
const OUTPUT_SETTLE: Duration = Duration::from_secs(1);
/// The exit code of a wrapper stopped by SIGTERM or SIGINT; the user-facing
/// `killed` status comes from the kill marker, not from this code.
#[cfg(unix)]
const STOPPED_EXIT_CODE: i32 = 143;

static RUN_CHILD_OF: OnceLock<RunId> = OnceLock::new();

/// Set from `--runs-child-of`, which only the wrapper passes: a nested
/// `coyote` inside a run inherits the run's environment but not the flag.
pub(crate) fn mark_run_child(id: u64) {
    let _ = RUN_CHILD_OF.set(RunId(id));
}

pub(crate) fn is_run_child() -> bool {
    RUN_CHILD_OF.get().is_some()
}

/// Writes `usage.json` for the run this process is the child of; any other
/// process has no run to write it for.
pub(crate) fn write_run_usage(stats: &RunStatsSnapshot) {
    let usage = RunUsage {
        turns: stats.model_calls,
        tool_calls: stats.tool_calls,
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        cache_read_input_tokens: stats.cache_read_input_tokens,
        cache_creation_input_tokens: stats.cache_creation_input_tokens,
        cost_usd: stats.total_cost_usd,
    };
    if let Err(err) = write_child_usage(&usage) {
        error!("{err:#}");
    }
}

/// Writes `usage` as the `usage.json` of the run this process is the child of, and does
/// nothing in any other process.
pub(crate) fn write_child_usage(usage: &RunUsage) -> Result<()> {
    let Some(&id) = RUN_CHILD_OF.get() else {
        return Ok(());
    };
    write_usage_for(&RunsPaths::resolve(), id, usage)
}

pub(crate) fn write_usage_for(paths: &RunsPaths, id: RunId, usage: &RunUsage) -> Result<()> {
    records::write_usage(paths, id, usage)
        .with_context(|| format!("Failed to write the usage of run {id}"))
}

/// The `--runs-exec` process: runs the run named by `COYOTE_RUN_ID` and
/// returns the exit code to leave with.
pub(crate) async fn run_exec() -> Result<i32> {
    let id = run_id()?;
    let paths = RunsPaths::resolve();
    let meta = records::read_meta(&paths, id)?
        .with_context(|| format!("Run {id} has no record in '{}'", paths.dir().display()))?;
    let deferred = match resolve_deferred(&meta.env.deferred, &meta.cwd).await {
        Ok(deferred) => deferred,
        Err(Unresolved { name, reason }) => {
            eprintln!("error: could not resolve {name}: {reason}");
            return Ok(1);
        }
    };
    let wrapper_env = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    let child_env = child_env(&meta, wrapper_env, deferred);
    let input = records::read_stdin(&paths, id)?;

    // Installed before the spawn, so no stop request can end the wrapper
    // with the default action and leave the child running.
    #[cfg(unix)]
    let mut stop = StopSignals::install()?;
    let mut child = spawn_child(id, &meta, child_env, input.is_some())?;
    #[cfg(unix)]
    let pgid = child.id().context("The run child has no pid")?;
    #[cfg(unix)]
    if let Err(err) = records::write_child_pgid(&paths, id, pgid) {
        eprintln!("error: {err:#}");
    }

    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        tokio::spawn(async move {
            // A child that exits without reading its input closes the pipe;
            // there is nothing left to deliver it to.
            let _ = pipe.write_all(&input).await;
        });
    }
    let pumps = [
        child
            .stdout
            .take()
            .map(|out| tokio::spawn(timestamp_lines(out, tokio::io::stdout()))),
        child
            .stderr
            .take()
            .map(|err| tokio::spawn(timestamp_lines(err, tokio::io::stderr()))),
    ];

    #[cfg(unix)]
    let code = tokio::select! {
        status = child.wait() => status.map(exit_code),
        () = stop.recv() => Ok(stop_child(&mut child, pgid).await),
    };
    #[cfg(not(unix))]
    let code = child.wait().await.map(exit_code);

    #[cfg(unix)]
    if let Err(err) = records::remove_child_pgid(&paths, id) {
        eprintln!("error: {err:#}");
    }
    for pump in pumps.into_iter().flatten() {
        // The log is the wrapper's own stdout and stderr; a write to it that
        // fails has nowhere else to be reported.
        let _ = tokio::time::timeout(OUTPUT_SETTLE, pump).await;
    }
    Ok(code?)
}

fn run_id() -> Result<RunId> {
    let raw = env::var(RUN_ID_ENV).with_context(|| format!("{RUN_ID_ENV} is not set"))?;
    raw.trim()
        .parse()
        .map(RunId)
        .with_context(|| format!("{RUN_ID_ENV} '{raw}' is not a run id"))
}

/// A deferred env spec that could not be resolved. Only the name and the
/// reason are kept: a value never reaches the log.
struct Unresolved {
    name: String,
    reason: String,
}

/// Resolves `NAME=cmd:...` and `NAME=vault:...` specs, in order, stopping at
/// the first that fails.
async fn resolve_deferred(
    specs: &[String],
    cwd: &Path,
) -> Result<Vec<(String, String)>, Unresolved> {
    let mut resolved = Vec::with_capacity(specs.len());
    for spec in specs {
        let (name, source) = spec.split_once('=').unwrap_or((spec, ""));
        let value = resolve_spec(source, cwd).await.map_err(|err| Unresolved {
            name: name.to_string(),
            reason: format!("{err:#}"),
        })?;
        resolved.push((name.to_string(), value));
    }
    Ok(resolved)
}

async fn resolve_spec(source: &str, cwd: &Path) -> Result<String> {
    if let Some(command) = source.strip_prefix("cmd:") {
        return run_spec_command(command, cwd).await;
    }
    if let Some(secret) = source.strip_prefix("vault:") {
        return Vault::init_bare()?.get_secret(secret, false);
    }
    bail!("'{source}' is neither a cmd: nor a vault: spec")
}

/// The command's stdout without its trailing line break. Its stderr is
/// dropped, since a failing credential helper may print what it was given.
async fn run_spec_command(command: &str, cwd: &Path) -> Result<String> {
    let output = Command::new(&SHELL.cmd)
        .args([SHELL.arg.as_str(), command])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .with_context(|| format!("could not start {}", SHELL.cmd))?;
    if !output.status.success() {
        bail!("'{command}' exited with {}", exit_code(output.status));
    }
    let value = String::from_utf8(output.stdout)
        .with_context(|| format!("'{command}' printed text that is not UTF-8"))?;
    Ok(value.trim_end_matches(['\n', '\r']).to_string())
}

/// The run child's environment: the wrapper's own unless `clear`, with
/// `vars` laid over it.
#[derive(Debug, PartialEq, Eq)]
struct ChildEnv {
    clear: bool,
    vars: Vec<(String, String)>,
}

/// A run that inherits the submitter's environment inherits the wrapper's,
/// with the resolved deferred entries over it. Any other run starts from a
/// cleared environment, so the `PUEUE_*` variables the engine gives the
/// wrapper never reach it. From the wrapper's environment it keeps only its
/// literal values, `COYOTE_RUN_ID`, by which the child and anything it
/// starts know their run, and the cache and config dir locators, without
/// which a nested `coyote` with no HOME finds neither its config nor the
/// runs queue.
fn child_env(
    meta: &RunMeta,
    wrapper_env: impl IntoIterator<Item = (String, String)>,
    deferred: Vec<(String, String)>,
) -> ChildEnv {
    match meta.env_base {
        EnvBase::Submitter => ChildEnv {
            clear: false,
            vars: deferred,
        },
        EnvBase::Empty => {
            let locators = locator_names();
            let kept = |name: &str| {
                name == RUN_ID_ENV
                    || locators.iter().any(|locator| locator == name)
                    || meta.env.literal_names.iter().any(|literal| literal == name)
            };
            let vars = wrapper_env
                .into_iter()
                .filter(|(name, _)| kept(name))
                .chain(deferred)
                .collect();
            ChildEnv { clear: true, vars }
        }
    }
}

fn spawn_child(id: RunId, meta: &RunMeta, env: ChildEnv, with_input: bool) -> Result<Child> {
    let mut command = Command::new(child_exe()?);
    if env.clear {
        command.env_clear();
    }
    command
        .arg("--headless")
        .arg(RUN_CHILD_FLAG)
        .arg(id.to_string())
        .args(&meta.argv)
        .current_dir(&meta.cwd)
        .envs(env.vars)
        .stdin(if with_input {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own keeps a signal to the wrapper's group from reaching
    // the child, so the wrapper decides how the child ends.
    #[cfg(unix)]
    command.process_group(0);
    command
        .spawn()
        .with_context(|| format!("Failed to start the child of run {id}"))
}

fn child_exe() -> Result<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(exe) = env::var_os(CHILD_EXE_ENV) {
        return Ok(PathBuf::from(exe));
    }
    env::current_exe().context("Failed to find the coyote executable")
}

/// Copies `source` to `sink` a line at a time, each line prefixed with the
/// local time; a last line without a line break gets one.
async fn timestamp_lines(
    source: impl AsyncRead + Unpin,
    mut sink: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let mut source = BufReader::new(source);
    let mut line = Vec::new();
    loop {
        line.clear();
        if source.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        let mut stamped = chrono::Local::now()
            .format("%H:%M:%S ")
            .to_string()
            .into_bytes();
        stamped.extend_from_slice(&line);
        sink.write_all(&stamped).await?;
        sink.flush().await?;
    }
}

/// A child ended by a signal reports the shell's `128 + signal`.
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

#[cfg(unix)]
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

/// SIGTERM to the child's group, then SIGKILL to it if the child outlives
/// the kill grace.
#[cfg(unix)]
async fn stop_child(child: &mut Child, pgid: u32) -> i32 {
    let group = pgid as libc::pid_t;
    // SAFETY: killpg only sends a signal; the group's leader is our child,
    // not yet reaped, so the id is still its group's.
    unsafe { libc::killpg(group, libc::SIGTERM) };
    let grace = crate::tui::job_kill_grace();
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        // SAFETY: as above; the timed-out wait left the child unreaped.
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = child.wait().await;
    }
    STOPPED_EXIT_CODE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::RunEnv;

    async fn stamped(input: &[u8]) -> String {
        let mut out = Vec::new();
        timestamp_lines(input, &mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    fn assert_stamped(line: &str, text: &str) {
        let (stamp, rest) = line.split_at(9);
        let digits: Vec<&str> = stamp.trim_end().split(':').collect();
        assert_eq!(digits.len(), 3, "{line}");
        assert!(
            digits
                .iter()
                .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit())),
            "{line}"
        );
        assert_eq!(rest, text, "{line}");
    }

    #[tokio::test]
    async fn every_line_of_one_write_is_stamped() {
        let out = stamped(b"first\nsecond\n").await;

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_stamped(lines[0], "first");
        assert_stamped(lines[1], "second");
    }

    #[tokio::test]
    async fn a_last_line_without_a_break_is_stamped_and_ended() {
        let out = stamped(b"partial").await;

        assert!(out.ends_with('\n'), "{out:?}");
        assert_stamped(out.trim_end(), "partial");
    }

    #[tokio::test]
    async fn a_cmd_spec_resolves_to_its_output_without_the_line_break() {
        let cwd = env::temp_dir();
        let specs = vec!["X=cmd:echo hi".to_string()];

        let resolved = resolve_deferred(&specs, &cwd).await.ok().unwrap();

        assert_eq!(resolved, vec![("X".to_string(), "hi".to_string())]);
    }

    #[tokio::test]
    async fn a_failing_cmd_spec_names_its_key() {
        let cwd = env::temp_dir();
        let specs = vec!["TOKEN=cmd:exit 3".to_string()];

        let Err(unresolved) = resolve_deferred(&specs, &cwd).await else {
            panic!("a failing command must not resolve");
        };

        assert_eq!(unresolved.name, "TOKEN");
        assert!(
            unresolved.reason.contains("exited with 3"),
            "{}",
            unresolved.reason
        );
    }

    #[tokio::test]
    async fn a_spec_of_another_kind_is_refused() {
        let specs = vec!["X=env:HOME".to_string()];

        let Err(unresolved) = resolve_deferred(&specs, &env::temp_dir()).await else {
            panic!("an unknown spec must not resolve");
        };

        assert_eq!(unresolved.name, "X");
        assert!(
            unresolved.reason.contains("neither"),
            "{}",
            unresolved.reason
        );
    }

    fn wrapper_env() -> Vec<(String, String)> {
        [
            ("MODE", "fast"),
            ("COYOTE_RUN_ID", "7"),
            ("COYOTE_CACHE_DIR", "/cache"),
            ("COYOTE_CONFIG_DIR", "/config"),
            ("PUEUE_GROUP", "default"),
            ("PUEUE_WORKER_ID", "0"),
            ("SENTINEL", "leaked"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }

    fn meta_with(env_base: EnvBase) -> RunMeta {
        RunMeta {
            env: RunEnv {
                deferred: vec!["TOKEN=cmd:echo hi".to_string()],
                literal_names: vec!["MODE".to_string()],
                ..RunEnv::default()
            },
            env_base,
            ..RunMeta::default()
        }
    }

    #[tokio::test]
    async fn an_empty_base_child_gets_only_its_literals_run_id_locators_and_deferred_entries() {
        let meta = meta_with(EnvBase::Empty);
        let deferred = resolve_deferred(&meta.env.deferred, &env::temp_dir())
            .await
            .ok()
            .unwrap();

        let child = child_env(&meta, wrapper_env(), deferred);

        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(
            child,
            ChildEnv {
                clear: true,
                vars: vec![
                    pair("MODE", "fast"),
                    pair("COYOTE_RUN_ID", "7"),
                    pair("COYOTE_CACHE_DIR", "/cache"),
                    pair("COYOTE_CONFIG_DIR", "/config"),
                    pair("TOKEN", "hi"),
                ],
            }
        );
    }

    #[test]
    fn a_submitter_base_child_inherits_the_wrapper_env_with_the_deferred_entries_over_it() {
        let deferred = vec![("TOKEN".to_string(), "hi".to_string())];

        let child = child_env(
            &meta_with(EnvBase::Submitter),
            wrapper_env(),
            deferred.clone(),
        );

        assert_eq!(
            child,
            ChildEnv {
                clear: false,
                vars: deferred,
            }
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    fn an_empty_base_child_does_not_get_the_wrappers_child_stand_in() {
        let mut wrapper = wrapper_env();
        wrapper.push((CHILD_EXE_ENV.to_string(), "/stand/in".to_string()));

        let child = child_env(&meta_with(EnvBase::Empty), wrapper, Vec::new());

        assert!(child.clear);
        assert!(
            !child.vars.iter().any(|(name, _)| name == CHILD_EXE_ENV),
            "{child:?}"
        );
    }
}
