//! Restarts the mesh service the Coyote relay script set up, so a changed rnsd config is
//! loaded, and checks afterwards that rnsd's interface list shows the change. The service
//! manager is asked which `--config` dir the service starts rnsd with, and nothing is
//! restarted unless that is the dir of the config Coyote changed. The backend is chosen
//! from `Platform` at run time, so every one of them builds and is tested on every host.

pub(crate) use super::lan_count::InterfaceHosts;
use super::lan_count::RnsdLanReader;
use crate::config::mesh_config::MeshRnsd;
use crate::config::rns_block::{self, Change};
use crate::mesh::platform::Platform;
use crate::mesh::{RnsdLocator, canonicalize};

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

/// The service names the relay scripts register; the scripts' restart lines name them too.
pub(crate) const SYSTEMD_UNIT: &str = "coyote-rnsd";
pub(crate) const LAUNCHD_LABEL: &str = "com.coyote.rnsd";
pub(crate) const SCHEDULED_TASK: &str = "Coyote rnsd";

pub(crate) const VERIFY_WAIT: Duration = Duration::from_secs(30);
pub(crate) const POLL_EVERY: Duration = Duration::from_secs(1);
pub(crate) const TOOL_TIMEOUT: Duration = Duration::from_secs(45);

pub(crate) const POWERSHELL: &str = "powershell.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl ToolOutput {
    fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The first line the tool wrote to stderr, else how it exited.
    fn detail(&self) -> String {
        match (first_line(&self.stderr), self.code) {
            (Some(line), _) => line.to_string(),
            (None, Some(code)) => format!("exit code {code}"),
            (None, None) => "stopped by a signal".to_string(),
        }
    }
}

fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// The service-manager tools: systemctl, launchctl, id and powershell. Async so a restart
/// never blocks a runtime worker, and `&self` so a REPL future can hold it. `env` is set
/// on the child on top of the inherited environment.
#[async_trait]
pub(crate) trait ServiceTools: Send + Sync {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> io::Result<ToolOutput>;
}

/// Runs the tools on this host. The caller bounds each run with `TOOL_TIMEOUT`, and a run
/// dropped at that bound kills its child.
pub(crate) struct SystemTools;

#[async_trait]
impl ServiceTools for SystemTools {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> io::Result<ToolOutput> {
        // A test hands in a scripted fake; this keeps one that forgets from restarting the
        // developer's own service.
        if cfg!(test) {
            return Err(io::Error::other("a test never runs the service manager"));
        }
        let output = tokio::process::Command::new(program)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        Ok(ToolOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// What reads the running mesh service's interface list.
#[async_trait]
pub(crate) trait InterfaceProbe: Send + Sync {
    async fn interface_states(&self) -> Option<Vec<InterfaceHosts>>;
}

/// Reads the interface list through a new `RnsdLanReader` on every call: a reader keeps a
/// refused key or a missing identity for the rest of the run, and either can happen while
/// rnsd restarts.
pub(crate) struct ConfigProbe {
    locator: RnsdLocator,
    instance: String,
}

impl ConfigProbe {
    pub(crate) fn new(locator: RnsdLocator, rnsd: &MeshRnsd) -> Self {
        Self {
            locator,
            instance: rnsd.instance().to_string(),
        }
    }
}

#[async_trait]
impl InterfaceProbe for ConfigProbe {
    async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
        RnsdLanReader::new(self.locator.clone(), &self.instance)
            .interface_states()
            .await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServiceKind {
    SystemdUser,
    /// `domain` is the user's launchd domain, `gui/<uid>`.
    LaunchdAgent {
        domain: String,
    },
    ScheduledTask,
}

/// A relay-script service and the dir it starts rnsd with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Service {
    pub kind: ServiceKind,
    pub config_dir: PathBuf,
}

impl Service {
    pub(crate) fn label(&self) -> String {
        match &self.kind {
            ServiceKind::SystemdUser => format!("the `{SYSTEMD_UNIT}` systemd user service"),
            ServiceKind::LaunchdAgent { .. } => format!("the `{LAUNCHD_LABEL}` launchd agent"),
            ServiceKind::ScheduledTask => format!("the `{SCHEDULED_TASK}` scheduled task"),
        }
    }

    /// The line a user pastes to restart the service, the same one the relay script
    /// prints. On Windows, stopping the task ends only its cmd.exe, so the line also ends
    /// every process started with this `--config` dir, sparing the shell running it.
    pub(crate) fn restart_command(&self) -> String {
        match &self.kind {
            ServiceKind::SystemdUser => format!("systemctl --user restart {SYSTEMD_UNIT}"),
            ServiceKind::LaunchdAgent { domain } => {
                format!("launchctl kickstart -k {domain}/{LAUNCHD_LABEL}")
            }
            ServiceKind::ScheduledTask => {
                let dir = self.config_dir.display().to_string().replace('\'', "''");
                format!(
                    "Stop-ScheduledTask -TaskName '{SCHEDULED_TASK}'; Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -and $_.CommandLine.Contains('--config \"{dir}\"') -and $_.ProcessId -ne $PID }} | ForEach-Object {{ taskkill.exe /PID $_.ProcessId /T /F }}; Start-ScheduledTask -TaskName '{SCHEDULED_TASK}'"
                )
            }
        }
    }

    pub(crate) fn status_command(&self) -> String {
        match &self.kind {
            ServiceKind::SystemdUser => format!("systemctl --user status {SYSTEMD_UNIT}"),
            ServiceKind::LaunchdAgent { domain } => {
                format!("launchctl print {domain}/{LAUNCHD_LABEL}")
            }
            ServiceKind::ScheduledTask => {
                format!("Get-ScheduledTask -TaskName '{SCHEDULED_TASK}'")
            }
        }
    }

    fn restart_call(&self) -> RestartCall {
        match &self.kind {
            ServiceKind::SystemdUser => RestartCall {
                program: "systemctl",
                args: ["--user", "restart", SYSTEMD_UNIT]
                    .map(String::from)
                    .to_vec(),
                env: Vec::new(),
            },
            ServiceKind::LaunchdAgent { domain } => RestartCall {
                program: "launchctl",
                args: vec![
                    "kickstart".to_string(),
                    "-k".to_string(),
                    format!("{domain}/{LAUNCHD_LABEL}"),
                ],
                env: Vec::new(),
            },
            // Unlike the printed line, the run script takes the dir from the environment:
            // powershell treats the curly single quotes as quotes too, so a dir spliced
            // into a literal could end it. Windows paths ignore case, and so does the match.
            ServiceKind::ScheduledTask => RestartCall {
                program: POWERSHELL,
                args: powershell_args(&format!(
                    "$ErrorActionPreference = 'Stop'; $needle = '--config \"' + $env:{RESTART_DIR_VAR} + '\"'; Stop-ScheduledTask -TaskName '{SCHEDULED_TASK}'; Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -and $_.CommandLine.IndexOf($needle, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.ProcessId -ne $PID }} | ForEach-Object {{ taskkill.exe /PID $_.ProcessId /T /F }}; Start-ScheduledTask -TaskName '{SCHEDULED_TASK}'"
                )),
                env: vec![(RESTART_DIR_VAR, self.config_dir.display().to_string())],
            },
        }
    }
}

const RESTART_DIR_VAR: &str = "COYOTE_RNSD_DIR";

struct RestartCall {
    program: &'static str,
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Detection {
    Found(Service),
    NotFound(Unidentified),
}

/// Why no service can be restarted for the config Coyote changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unidentified {
    /// Nothing the relay script sets up.
    NoService,
    /// Set up for this config, but not running.
    NotRunning(Service),
    /// Running, or set up, with another config dir: the service's.
    OtherConfig(Service),
    ManagerUnavailable {
        manager: &'static str,
        detail: String,
        /// The service the manager would have run, when its restart line is known anyway.
        service: Option<Service>,
    },
    UnsupportedPlatform,
}

/// Which relay-script service runs rnsd with the dir of `config_path`, asking the service
/// manager of `platform` through `tools`.
pub(crate) async fn detect(
    tools: &dyn ServiceTools,
    platform: Platform,
    config_path: &Path,
) -> Detection {
    let config_dir = config_path.parent().unwrap_or(Path::new(""));
    match platform {
        Platform::Linux => detect_systemd(tools, config_dir).await,
        Platform::MacOs => detect_launchd(tools, config_dir).await,
        Platform::Windows => detect_scheduled_task(tools, config_dir).await,
        Platform::Other => Detection::NotFound(Unidentified::UnsupportedPlatform),
    }
}

async fn detect_systemd(tools: &dyn ServiceTools, config_dir: &Path) -> Detection {
    let unavailable = |detail| {
        let service = Service {
            kind: ServiceKind::SystemdUser,
            config_dir: config_dir.to_path_buf(),
        };
        manager_unavailable("systemd", detail, Some(service))
    };
    let args = [
        "--user",
        "show",
        SYSTEMD_UNIT,
        "--property=ActiveState,FragmentPath",
    ];
    let shown = match run_bounded(tools, "systemctl", &args, &[]).await {
        Ok(output) if output.success() => output.stdout,
        Ok(output) => return unavailable(output.detail()),
        Err(failed) => return unavailable(failed.detail()),
    };
    let properties: HashMap<&str, &str> = shown
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .collect();
    // systemctl answers an unknown unit with an empty FragmentPath and exit code 0.
    let fragment = properties.get("FragmentPath").copied().unwrap_or_default();
    if fragment.is_empty() {
        return Detection::NotFound(Unidentified::NoService);
    }
    let Some(service_dir) = tokio::fs::read_to_string(fragment)
        .await
        .ok()
        .and_then(|unit| unit_config_dir(&unit))
    else {
        return Detection::NotFound(Unidentified::NoService);
    };
    let running = properties.get("ActiveState") == Some(&"active");
    classify(
        Service {
            kind: ServiceKind::SystemdUser,
            config_dir: service_dir,
        },
        running,
        config_dir,
        Platform::Linux,
    )
}

async fn detect_launchd(tools: &dyn ServiceTools, config_dir: &Path) -> Detection {
    let uid = match run_bounded(tools, "id", &["-u"], &[]).await {
        Ok(output) if output.success() => match output.stdout.trim().parse::<u32>() {
            Ok(uid) => uid,
            Err(_) => {
                let detail = format!("`id -u` printed '{}'", output.stdout.trim());
                return manager_unavailable("launchd", detail, None);
            }
        },
        Ok(output) => return manager_unavailable("launchd", output.detail(), None),
        Err(failed) => return manager_unavailable("launchd", failed.detail(), None),
    };
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{LAUNCHD_LABEL}");
    let kind = ServiceKind::LaunchdAgent { domain };
    let printed = match run_bounded(tools, "launchctl", &["print", &target], &[]).await {
        Ok(output) if output.success() => output.stdout,
        // launchctl print exits non-zero, 113 in practice, for a job that is not loaded.
        Ok(_) => return Detection::NotFound(Unidentified::NoService),
        Err(failed) => {
            let service = Service {
                kind,
                config_dir: config_dir.to_path_buf(),
            };
            return manager_unavailable("launchd", failed.detail(), Some(service));
        }
    };
    let Some(service_dir) = launchd_config_dir(&printed) else {
        return Detection::NotFound(Unidentified::NoService);
    };
    let running = printed.lines().any(|line| line.trim() == "state = running");
    classify(
        Service {
            kind,
            config_dir: service_dir,
        },
        running,
        config_dir,
        Platform::MacOs,
    )
}

async fn detect_scheduled_task(tools: &dyn ServiceTools, config_dir: &Path) -> Detection {
    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{SCHEDULED_TASK}' -ErrorAction SilentlyContinue; if ($t) {{ \"$($t.State)\"; $t.Actions | ForEach-Object {{ $_.Arguments }} }}"
    );
    let args = powershell_args(&script);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let printed = match run_bounded(tools, POWERSHELL, &args, &[]).await {
        Ok(output) if output.success() => output.stdout,
        Ok(output) => return manager_unavailable("Task Scheduler", output.detail(), None),
        Err(failed) => return manager_unavailable("Task Scheduler", failed.detail(), None),
    };
    let mut lines = printed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(state) = lines.next() else {
        return Detection::NotFound(Unidentified::NoService);
    };
    let Some(service_dir) = lines.find_map(config_arg) else {
        return Detection::NotFound(Unidentified::NoService);
    };
    classify(
        Service {
            kind: ServiceKind::ScheduledTask,
            config_dir: service_dir,
        },
        state == "Running",
        config_dir,
        Platform::Windows,
    )
}

fn manager_unavailable(
    manager: &'static str,
    detail: String,
    service: Option<Service>,
) -> Detection {
    Detection::NotFound(Unidentified::ManagerUnavailable {
        manager,
        detail,
        service,
    })
}

fn classify(service: Service, running: bool, config_dir: &Path, platform: Platform) -> Detection {
    if !same_dir(platform, &service.config_dir, config_dir) {
        Detection::NotFound(Unidentified::OtherConfig(service))
    } else if !running {
        Detection::NotFound(Unidentified::NotRunning(service))
    } else {
        Detection::Found(service)
    }
}

/// Whether two spellings name one dir: equal without trailing separators (on Windows also
/// ignoring case and slash direction), or resolving to the same dir, as a macOS home under
/// `/var` and `/private/var` do.
fn same_dir(platform: Platform, a: &Path, b: &Path) -> bool {
    let spelled = |path: &Path| {
        let text = path.to_string_lossy();
        if platform == Platform::Windows {
            text.replace('/', "\\")
                .to_lowercase()
                .trim_end_matches('\\')
                .to_string()
        } else {
            text.trim_end_matches('/').to_string()
        }
    };
    if spelled(a) == spelled(b) {
        return true;
    }
    matches!((canonicalize(a), canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// The dir after `--config` in a command line, quoted as the relay scripts write it or a
/// bare word.
fn config_arg(line: &str) -> Option<PathBuf> {
    let (_, rest) = line.split_once("--config ")?;
    let rest = rest.trim_start();
    let dir = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?.0,
        None => rest.split_whitespace().next()?,
    };
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// The `--config` dir of a systemd unit's `ExecStart=` line.
fn unit_config_dir(unit: &str) -> Option<PathBuf> {
    unit.lines()
        .find_map(|line| line.trim().strip_prefix("ExecStart="))
        .and_then(config_arg)
}

/// The argument after `--config` in the `arguments = {` block of `launchctl print`, which
/// lists one argument per line, unquoted.
fn launchd_config_dir(printed: &str) -> Option<PathBuf> {
    let mut arguments = printed
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "arguments = {")
        .skip(1)
        .take_while(|line| *line != "}");
    arguments.find(|argument| *argument == "--config")?;
    arguments
        .next()
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// powershell's arguments for `script`, passed as `-EncodedCommand` so no argv quoting
/// rule touches its quotes, and so powershell's own command line never carries the
/// `--config` text the Windows restart line searches for.
fn powershell_args(script: &str) -> Vec<String> {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-EncodedCommand".to_string(),
        STANDARD.encode(utf16),
    ]
}

enum RunFailure {
    NotRun(io::Error),
    TimedOut,
}

impl RunFailure {
    fn detail(&self) -> String {
        match self {
            Self::NotRun(err) => err.to_string(),
            Self::TimedOut => format!("no answer within {} s", TOOL_TIMEOUT.as_secs()),
        }
    }
}

async fn run_bounded(
    tools: &dyn ServiceTools,
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<ToolOutput, RunFailure> {
    match timeout(TOOL_TIMEOUT, tools.run(program, args, env)).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(RunFailure::NotRun(err)),
        Err(_) => Err(RunFailure::TimedOut),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestartFailed {
    Exited { detail: String },
    TimedOut,
    NotRun { detail: String },
}

pub(crate) async fn restart(
    tools: &dyn ServiceTools,
    service: &Service,
) -> Result<(), RestartFailed> {
    let call = service.restart_call();
    let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
    let env: Vec<(&str, &str)> = call
        .env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    match run_bounded(tools, call.program, &args, &env).await {
        Ok(output) if output.success() => Ok(()),
        Ok(output) => Err(RestartFailed::Exited {
            detail: output.detail(),
        }),
        Err(RunFailure::TimedOut) => Err(RestartFailed::TimedOut),
        Err(failed @ RunFailure::NotRun(_)) => Err(RestartFailed::NotRun {
            detail: failed.detail(),
        }),
    }
}

/// One interface a change names: as the user wrote it, and as rnsd reports it in
/// `short_name`, its block's name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    shown: String,
    block: String,
}

impl Named {
    fn new(name: &str) -> Result<Self> {
        Ok(Self {
            shown: name.trim().to_string(),
            block: rns_block::block_name(name)?,
        })
    }

    fn in_list<'a>(&self, states: &'a [InterfaceHosts]) -> Vec<&'a InterfaceHosts> {
        states
            .iter()
            .filter(|state| state.short_name == self.block)
            .collect()
    }
}

/// What the restarted service must show: every added interface listed, every removed one
/// gone. A `Set` change cannot be seen in the interface list, so it adds nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Expectation {
    listed: Vec<Named>,
    gone: Vec<Named>,
}

impl Expectation {
    pub(crate) fn from_changes(changes: &[Change]) -> Result<Self> {
        let mut expect = Self::default();
        for change in changes {
            match change {
                Change::Add { name, .. } => expect.listed.push(Named::new(name)?),
                Change::Remove { name } => expect.gone.push(Named::new(name)?),
                Change::Set(_) | Change::Unset(_) => {}
            }
        }
        Ok(expect)
    }

    pub(crate) fn listed(&self) -> Vec<String> {
        shown(&self.listed)
    }

    pub(crate) fn gone(&self) -> Vec<String> {
        shown(&self.gone)
    }

    /// Whether `states` already shows every change, each added interface online. An empty
    /// expectation (only `Set` changes) is never met: the list cannot show a setting.
    pub(crate) fn met_by(&self, states: &[InterfaceHosts]) -> bool {
        matches!(self.judge(states), Verified::Loaded { connecting, .. } if connecting.is_empty())
    }

    fn judge(&self, states: &[InterfaceHosts]) -> Verified {
        if self.listed.is_empty() && self.gone.is_empty() {
            return Verified::NotCheckable;
        }
        let missing: Vec<&Named> = self
            .listed
            .iter()
            .filter(|named| named.in_list(states).is_empty())
            .collect();
        let still_there: Vec<&Named> = self
            .gone
            .iter()
            .filter(|named| !named.in_list(states).is_empty())
            .collect();
        if !missing.is_empty() || !still_there.is_empty() {
            return Verified::NotLoaded {
                missing: missing.iter().map(|named| named.shown.clone()).collect(),
                still_there: still_there
                    .iter()
                    .map(|named| named.shown.clone())
                    .collect(),
            };
        }
        let (online, connecting): (Vec<&Named>, Vec<&Named>) = self
            .listed
            .iter()
            .partition(|named| named.in_list(states).iter().any(|state| state.online));
        Verified::Loaded {
            online: online.iter().map(|named| named.shown.clone()).collect(),
            connecting: connecting.iter().map(|named| named.shown.clone()).collect(),
            gone: shown(&self.gone),
        }
    }
}

fn shown(names: &[Named]) -> Vec<String> {
    names.iter().map(|named| named.shown.clone()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verified {
    /// Every change shows; `connecting` are listed but not online yet.
    Loaded {
        online: Vec<String>,
        connecting: Vec<String>,
        gone: Vec<String>,
    },
    /// The service answered without the change, as another copy started with another
    /// config would.
    NotLoaded {
        missing: Vec<String>,
        still_there: Vec<String>,
    },
    /// The service answered, but the change was only settings, which its interface list
    /// cannot show.
    NotCheckable,
    NoAnswer,
}

/// Polls `probe` every `POLL_EVERY` until an answer shows every change online, or any
/// answer comes for a change the list cannot show, or `VERIFY_WAIT` has passed; then the
/// last answer decides. An answer without the change is polled past, since interfaces come
/// up after the service starts answering.
pub(crate) async fn verify(probe: &dyn InterfaceProbe, expect: &Expectation) -> Verified {
    let deadline = Instant::now() + VERIFY_WAIT;
    let mut last = Verified::NoAnswer;
    loop {
        if let Some(states) = probe.interface_states().await {
            last = expect.judge(&states);
            if matches!(&last, Verified::Loaded { connecting, .. } if connecting.is_empty())
                || last == Verified::NotCheckable
            {
                return last;
            }
        }
        if Instant::now() >= deadline {
            return last;
        }
        sleep(POLL_EVERY).await;
    }
}

#[cfg(test)]
mod tests;
