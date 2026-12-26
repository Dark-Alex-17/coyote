//! Installs the mesh service with the relay script bundled in this binary, then checks
//! that the service it set up runs and answers. Holds every line `.mesh setup` prints
//! about it, so the wording is tested without a terminal.

use crate::config::mesh_config::{DEFAULT_LOCAL_RNSD_INSTANCE, MeshRnsd};
use crate::mesh::RnsdLocator;
use crate::mesh::public_nodes::Platform;
use crate::mesh::service_restart::{
    Detection, InterfaceProbe, POLL_EVERY, POWERSHELL, Service, ServiceKind, ServiceTools,
    VERIFY_WAIT, detect,
};
use crate::mesh::setup::install_command;

use async_trait::async_trait;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::time::{Instant, sleep, timeout};

pub(crate) const RNS_SPEC: &str = "rns==1.6.2";

const RELAY_SH: &str = include_str!("../../scripts/mesh-relay.sh");
const RELAY_PS1: &str = include_str!("../../scripts/mesh-relay.ps1");

pub(crate) const SCRIPT_TIMEOUT: Duration = Duration::from_secs(600);

const SCRIPT_DIR_ATTEMPTS: u32 = 8;

pub(crate) const INSTALL_QUESTION: &str = "Install the mesh service now?";
pub(crate) const INSTALLING: &str = "Installing the mesh service. This can take a few minutes; the relay script's own lines follow.";
pub(crate) const CHECKING: &str = "Checking that the mesh service answers...";
pub(crate) const DECLINED: &str = "The mesh service was not installed. To install it later, run `.mesh setup` again or this one command:";
pub(crate) const JOIN_WITH_MESH_ON: &str = "Run `.mesh on` to join the mesh.";

const NOT_RUNNING: &str = "The mesh service (`rnsd`) is not running on this machine.";
const MANUAL_HEADER: &str = "To install the mesh service yourself:";
const UV_SCRIPT: &str = "curl -LsSf https://astral.sh/uv/install.sh | sh";
const NOHUP: &str = "nohup rnsd -s >/dev/null 2>&1 &";

/// The relay script for one platform, and the service it leaves running there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relay {
    Linux,
    MacOs,
    Windows,
}

impl Relay {
    pub(crate) fn for_platform(platform: Platform) -> Option<Self> {
        match platform {
            Platform::Linux => Some(Self::Linux),
            Platform::MacOs => Some(Self::MacOs),
            Platform::Windows => Some(Self::Windows),
            Platform::Other => None,
        }
    }

    pub(crate) fn platform(self) -> Platform {
        match self {
            Self::Linux => Platform::Linux,
            Self::MacOs => Platform::MacOs,
            Self::Windows => Platform::Windows,
        }
    }

    /// The label of the service the script registers, worded as `Service::label` words a
    /// detected one; the launchd domain is not part of the label.
    pub(crate) fn label(self) -> String {
        let kind = match self {
            Self::Linux => ServiceKind::SystemdUser,
            Self::MacOs => ServiceKind::LaunchdAgent {
                domain: String::new(),
            },
            Self::Windows => ServiceKind::ScheduledTask,
        };
        Service {
            kind,
            config_dir: PathBuf::new(),
        }
        .label()
    }

    /// powershell's `-File` runs only a file named `.ps1`.
    fn file_name(self) -> &'static str {
        match self {
            Self::Linux | Self::MacOs => "mesh-relay.sh",
            Self::Windows => "mesh-relay.ps1",
        }
    }

    fn body(self) -> &'static str {
        match self {
            Self::Linux | Self::MacOs => RELAY_SH,
            Self::Windows => RELAY_PS1,
        }
    }

    /// No `--version`, so the script installs its own default, which `tests/scripts_pins.rs`
    /// holds equal to `RNS_SPEC`; and no flag that lets it run as root.
    fn command(self, script: &Path) -> (&'static str, Vec<OsString>) {
        match self {
            Self::Linux | Self::MacOs => ("bash", vec![script.into()]),
            Self::Windows => (
                POWERSHELL,
                ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]
                    .into_iter()
                    .map(OsString::from)
                    .chain([script.into()])
                    .collect(),
            ),
        }
    }
}

/// Runs a relay script with the terminal's stdout and stderr, so the user sees its lines
/// as they come. Separate from `ServiceTools`, which captures what a tool prints.
#[async_trait]
pub(crate) trait ScriptRunner: Send + Sync {
    /// The exit code; `None` when a signal stopped the script.
    async fn run(&self, relay: Relay) -> io::Result<Option<i32>>;
}

/// Writes the bundled script to a private temp dir and runs it there. The caller bounds
/// the run with `SCRIPT_TIMEOUT`, and a run dropped at that bound kills the script.
pub(crate) struct SystemRunner;

#[async_trait]
impl ScriptRunner for SystemRunner {
    async fn run(&self, relay: Relay) -> io::Result<Option<i32>> {
        // A test hands in a fake; this keeps one that forgets from installing a service on
        // the developer's machine.
        if cfg!(test) {
            return Err(io::Error::other("a test never runs the relay script"));
        }
        let dir = ScriptDir::create()?;
        let script = dir.write(relay)?;
        let (program, args) = relay.command(&script);
        let status = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .status()
            .await?;
        Ok(status.code())
    }
}

/// An owner-only temp dir holding one script, removed with everything in it on drop, so
/// the script goes even when the run is dropped at its time limit.
struct ScriptDir(PathBuf);

impl ScriptDir {
    fn create() -> io::Result<Self> {
        Self::create_in(&env::temp_dir(), || {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            format!(
                "coyote-mesh-relay-{}-{nanos}-{:08x}",
                std::process::id(),
                rand::random::<u32>()
            )
        })
    }

    /// The dir is created without `recursive`, so a planted or stale dir under the name is
    /// never reused; a collision retries with a fresh name, a bounded number of times.
    fn create_in(root: &Path, mut name: impl FnMut() -> String) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let mut attempts = 0;
        loop {
            let path = root.join(name());
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    attempts += 1;
                    if attempts == SCRIPT_DIR_ATTEMPTS {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn write(&self, relay: Relay) -> io::Result<PathBuf> {
        let path = self.0.join(relay.file_name());
        let mut open = fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o700);
        }
        let mut file = open.open(&path)?;
        file.write_all(relay.body().as_bytes())?;
        file.sync_all()?;
        Ok(path)
    }
}

impl Drop for ScriptDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallFailed {
    NotRun {
        detail: String,
    },
    /// `code` is `None` when a signal stopped the script.
    Exited {
        code: Option<i32>,
    },
    TimedOut,
    /// No running relay-script service uses the config dir the mesh service reads.
    NoService,
    /// The service runs, but its interface list never answered within `VERIFY_WAIT`.
    NoAnswer(Service),
}

pub(crate) async fn run_relay(
    runner: &dyn ScriptRunner,
    relay: Relay,
) -> Result<(), InstallFailed> {
    match timeout(SCRIPT_TIMEOUT, runner.run(relay)).await {
        Ok(Ok(Some(0))) => Ok(()),
        Ok(Ok(code)) => Err(InstallFailed::Exited { code }),
        Ok(Err(err)) => Err(InstallFailed::NotRun {
            detail: err.to_string(),
        }),
        Err(_) => Err(InstallFailed::TimedOut),
    }
}

/// After the script exits 0: the service it set up must run with the config dir the mesh
/// service reads, then answer within `VERIFY_WAIT`. The dir is read here, after the
/// script, because which dir rnsd reads depends on which configs exist.
pub(crate) async fn check_installed(
    tools: &dyn ServiceTools,
    probe: &dyn InterfaceProbe,
    relay: Relay,
    locator: &RnsdLocator,
) -> Result<Service, InstallFailed> {
    let Some(dir) = locator.config_dir() else {
        return Err(InstallFailed::NoService);
    };
    let service = match detect(tools, relay.platform(), &dir.join("config")).await {
        Detection::Found(service) => service,
        Detection::NotFound(_) => return Err(InstallFailed::NoService),
    };
    let deadline = Instant::now() + VERIFY_WAIT;
    loop {
        if probe.interface_states().await.is_some() {
            return Ok(service);
        }
        if Instant::now() >= deadline {
            return Err(InstallFailed::NoAnswer(service));
        }
        sleep(POLL_EVERY).await;
    }
}

/// Whether the relay script sets up the mesh service `rnsd` names: the default instance
/// at the default endpoint. The instance is checked on its own because off Linux the
/// endpoint does not depend on it.
pub(crate) fn served_by_relay(rnsd: &MeshRnsd) -> bool {
    rnsd.instance() == DEFAULT_LOCAL_RNSD_INSTANCE
        && rnsd.endpoint() == MeshRnsd::default().endpoint()
}

pub(crate) fn offer_text(relay: Relay) -> String {
    format!(
        "{NOT_RUNNING} Coyote can install it now with the relay script that ships with this version of Coyote. The script installs {RNS_SPEC} with uv, pipx or a Python venv, writes the mesh service config if there is none, and keeps the mesh service running through {}.",
        relay.label()
    )
}

pub(crate) fn installed_text(service: &Service) -> String {
    format!(
        "The mesh service is installed and running through {}.",
        service.label()
    )
}

/// What went wrong, then the steps to install the mesh service by hand.
pub(crate) fn failed_text(failed: &InstallFailed, relay: Relay) -> String {
    let stopped = |why: String| {
        format!(
            "The relay script stopped before the mesh service was installed ({why}); its lines above say why."
        )
    };
    let reason = match failed {
        InstallFailed::NotRun { detail } => {
            format!("Coyote could not run the relay script: {detail}.")
        }
        InstallFailed::Exited { code: Some(code) } => stopped(format!("exit code {code}")),
        InstallFailed::Exited { code: None } => stopped("stopped by a signal".to_string()),
        InstallFailed::TimedOut => format!(
            "The relay script was still running after {} minutes, so Coyote stopped waiting for it.",
            SCRIPT_TIMEOUT.as_secs() / 60
        ),
        InstallFailed::NoService => format!(
            "The relay script finished, but Coyote found no mesh service running through {}.",
            relay.label()
        ),
        InstallFailed::NoAnswer(service) => format!(
            "The relay script finished, but the mesh service did not answer within {} s. Check it with:\n  {}",
            VERIFY_WAIT.as_secs(),
            service.status_command()
        ),
    };
    format!("{reason}\n{}", manual_steps(relay.platform()))
}

/// Printed under `DECLINED`: the one-line install, then the steps by hand.
pub(crate) fn declined_steps(relay: Relay) -> String {
    format!(
        "  {}\n{}",
        install_command(relay == Relay::Windows),
        manual_steps(relay.platform())
    )
}

pub(crate) fn other_platform_text() -> String {
    format!(
        "{NOT_RUNNING} Coyote cannot install it here.\n{}",
        manual_steps(Platform::Other)
    )
}

/// `service` is the configured mesh service as the wizard names it.
pub(crate) fn other_service_text(service: &str, platform: Platform) -> String {
    format!(
        "The mesh service Coyote is set to use ({service}) is not running. Coyote installs only the default mesh service, so start yours the way you set it up, or install one yourself:\n{}",
        steps(platform)
    )
}

pub(crate) fn manual_steps(platform: Platform) -> String {
    format!("{MANUAL_HEADER}\n{}", steps(platform))
}

/// The numbered steps for `platform`; a platform the relay script does not support gets
/// the Linux ones.
fn steps(platform: Platform) -> String {
    let (uv, pipx, background) = match platform {
        Platform::MacOs => (
            UV_SCRIPT,
            "or `brew install uv`, or pipx with `brew install pipx`.",
            NOHUP,
        ),
        Platform::Windows => (
            "winget install astral-sh.uv",
            "or pipx, with `py -m pip install --user pipx`.",
            "Start-Process rnsd -ArgumentList '-s' -WindowStyle Hidden",
        ),
        Platform::Linux | Platform::Other => (
            UV_SCRIPT,
            "or pipx, from your package manager (for example `sudo apt install pipx`).",
            NOHUP,
        ),
    };
    [
        "  1. Install uv:".to_string(),
        format!("       {uv}"),
        format!("     {pipx}"),
        "  2. Install the mesh service with it:".to_string(),
        format!("       uv tool install {RNS_SPEC}"),
        format!("     or: pipx install {RNS_SPEC}"),
        "     If `rnsd` is then not found, run `uv tool update-shell` (or `pipx ensurepath`) and open a new terminal.".to_string(),
        "  3. Start it:".to_string(),
        "       rnsd".to_string(),
        "     That runs until you close the terminal. To keep it running in the background until you log out:".to_string(),
        format!("       {background}"),
        "  4. If a step fails, follow the Reticulum install guide:".to_string(),
        "       https://reticulum.network/manual/gettingstartedfast.html".to_string(),
    ]
    .join("\n")
}

#[cfg(test)]
pub(crate) mod fakes {
    //! A relay script run as the tests script it; nothing is written or started.

    use super::{Relay, ScriptRunner};
    use async_trait::async_trait;
    use std::io;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy)]
    pub enum Outcome {
        Exits(Option<i32>),
        CannotStart,
        Hangs,
    }

    pub struct Runner {
        outcome: Outcome,
        runs: Mutex<Vec<Relay>>,
    }

    impl Runner {
        pub fn new(outcome: Outcome) -> Self {
            Self {
                outcome,
                runs: Mutex::new(Vec::new()),
            }
        }

        pub fn runs(&self) -> Vec<Relay> {
            self.runs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ScriptRunner for Runner {
        async fn run(&self, relay: Relay) -> io::Result<Option<i32>> {
            self.runs.lock().unwrap().push(relay);
            match self.outcome {
                Outcome::Exits(code) => Ok(code),
                Outcome::CannotStart => Err(io::Error::from(io::ErrorKind::NotFound)),
                Outcome::Hangs => std::future::pending().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{Outcome, Runner};
    use super::*;
    use crate::mesh::service_restart::{InterfaceHosts, SCHEDULED_TASK, ToolOutput};
    use crate::mesh::test_support::TempDir;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DIR: &str = "/Users/ada/.reticulum";
    const PRINT: &str = "launchctl print gui/501/com.coyote.rnsd";

    /// launchd as `id -u` and `launchctl print` answer it; `agent` is what print shows,
    /// `None` for an agent that is not loaded.
    struct Launchd {
        agent: Option<String>,
        calls: Mutex<Vec<String>>,
    }

    impl Launchd {
        fn new(agent: Option<String>) -> Self {
            Self {
                agent,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ServiceTools for Launchd {
        async fn run(
            &self,
            program: &str,
            args: &[&str],
            _env: &[(&str, &str)],
        ) -> io::Result<ToolOutput> {
            let call = std::iter::once(program)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            let (code, stdout) = match (call.as_str(), &self.agent) {
                ("id -u", _) => (0, "501\n".to_string()),
                (PRINT, Some(agent)) => (0, agent.clone()),
                _ => (113, String::new()),
            };
            self.calls.lock().unwrap().push(call);
            Ok(ToolOutput {
                code: Some(code),
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn running_agent(dir: &str) -> String {
        format!(
            "gui/501/com.coyote.rnsd = {{\n\tstate = running\n\targuments = {{\n\t\t/Users/ada/.local/bin/rnsd\n\t\t--config\n\t\t{dir}\n\t}}\n}}\n"
        )
    }

    struct Probe {
        answer: Option<Vec<InterfaceHosts>>,
        polls: AtomicUsize,
    }

    impl Probe {
        fn new(answer: Option<Vec<InterfaceHosts>>) -> Self {
            Self {
                answer,
                polls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl InterfaceProbe for Probe {
        async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }

    fn locator(dir: Option<&str>) -> RnsdLocator {
        RnsdLocator {
            dir_override: dir.map(PathBuf::from),
        }
    }

    fn agent() -> Service {
        Service {
            kind: ServiceKind::LaunchdAgent {
                domain: "gui/501".to_string(),
            },
            config_dir: PathBuf::from(DIR),
        }
    }

    #[tokio::test]
    async fn the_system_runner_refuses_under_test() {
        let err = SystemRunner.run(Relay::Linux).await.unwrap_err();
        assert_eq!(err.to_string(), "a test never runs the relay script");
    }

    #[tokio::test]
    async fn a_run_is_read_by_how_the_script_exited() {
        for (outcome, want) in [
            (Outcome::Exits(Some(0)), Ok(())),
            (
                Outcome::Exits(Some(2)),
                Err(InstallFailed::Exited { code: Some(2) }),
            ),
            (
                Outcome::Exits(None),
                Err(InstallFailed::Exited { code: None }),
            ),
            (
                Outcome::CannotStart,
                Err(InstallFailed::NotRun {
                    detail: io::Error::from(io::ErrorKind::NotFound).to_string(),
                }),
            ),
        ] {
            let runner = Runner::new(outcome);
            assert_eq!(run_relay(&runner, Relay::MacOs).await, want, "{outcome:?}");
            assert_eq!(runner.runs(), [Relay::MacOs]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_script_still_running_at_the_limit_is_given_up_on() {
        let runner = Runner::new(Outcome::Hangs);
        let started = Instant::now();
        assert_eq!(
            run_relay(&runner, Relay::Linux).await,
            Err(InstallFailed::TimedOut)
        );
        assert_eq!(started.elapsed(), SCRIPT_TIMEOUT);
    }

    #[tokio::test]
    async fn a_running_service_that_answers_is_installed() {
        let tools = Launchd::new(Some(running_agent(DIR)));
        let probe = Probe::new(Some(Vec::new()));
        let installed = check_installed(&tools, &probe, Relay::MacOs, &locator(Some(DIR))).await;
        assert_eq!(installed, Ok(agent()));
        assert_eq!(tools.calls(), ["id -u", PRINT]);
        assert_eq!(probe.polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_service_that_never_answers_is_reported_with_it() {
        let tools = Launchd::new(Some(running_agent(DIR)));
        let probe = Probe::new(None);
        let started = Instant::now();
        let installed = check_installed(&tools, &probe, Relay::MacOs, &locator(Some(DIR))).await;
        assert_eq!(installed, Err(InstallFailed::NoAnswer(agent())));
        assert!(started.elapsed() >= VERIFY_WAIT);
        assert!(probe.polls.load(Ordering::SeqCst) > 1);
    }

    #[tokio::test]
    async fn no_service_for_the_config_dir_is_no_service() {
        for agent in [None, Some(running_agent("/Users/ada/elsewhere"))] {
            let tools = Launchd::new(agent);
            let probe = Probe::new(Some(Vec::new()));
            let installed =
                check_installed(&tools, &probe, Relay::MacOs, &locator(Some(DIR))).await;
            assert_eq!(installed, Err(InstallFailed::NoService));
            assert_eq!(probe.polls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn no_config_dir_is_no_service_without_asking_the_service_manager() {
        let tools = Launchd::new(Some(running_agent(DIR)));
        let probe = Probe::new(Some(Vec::new()));
        let installed = check_installed(&tools, &probe, Relay::MacOs, &locator(None)).await;
        assert_eq!(installed, Err(InstallFailed::NoService));
        assert!(tools.calls().is_empty());
    }

    #[test]
    fn each_script_runs_by_file_without_a_version_or_root_flag() {
        let script = Path::new("/tmp/x/mesh-relay.sh");
        assert_eq!(
            Relay::Linux.command(script),
            ("bash", vec![OsString::from(script)])
        );
        assert_eq!(Relay::MacOs.command(script).0, "bash");
        let ps1 = Path::new("C:\\Temp\\x\\mesh-relay.ps1");
        assert_eq!(
            Relay::Windows.command(ps1),
            (
                POWERSHELL,
                ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]
                    .into_iter()
                    .map(OsString::from)
                    .chain([OsString::from(ps1)])
                    .collect()
            )
        );
        for relay in [Relay::Linux, Relay::MacOs, Relay::Windows] {
            let (_, args) = relay.command(script);
            for arg in args {
                let arg = arg.to_string_lossy().to_lowercase();
                assert!(!arg.contains("root") && !arg.contains("version"), "{arg}");
            }
        }
        assert_eq!(Relay::Windows.body(), RELAY_PS1);
        assert_eq!(Relay::Linux.body(), RELAY_SH);
        assert!(Relay::Windows.file_name().ends_with(".ps1"));
    }

    #[test]
    fn only_the_three_supported_platforms_have_a_relay() {
        for relay in [Relay::Linux, Relay::MacOs, Relay::Windows] {
            assert_eq!(Relay::for_platform(relay.platform()), Some(relay));
        }
        assert_eq!(Relay::for_platform(Platform::Other), None);
    }

    #[test]
    fn the_relay_label_is_the_detected_service_label() {
        for (relay, kind) in [
            (Relay::Linux, ServiceKind::SystemdUser),
            (
                Relay::MacOs,
                ServiceKind::LaunchdAgent {
                    domain: "gui/501".to_string(),
                },
            ),
            (Relay::Windows, ServiceKind::ScheduledTask),
        ] {
            let service = Service {
                kind,
                config_dir: PathBuf::from(DIR),
            };
            assert_eq!(relay.label(), service.label());
        }
        assert_eq!(Relay::MacOs.label(), "the `com.coyote.rnsd` launchd agent");
    }

    #[test]
    fn only_the_default_instance_at_the_default_endpoint_is_served_by_the_relay() {
        let rnsd = |instance: Option<&str>, port: Option<u16>| MeshRnsd {
            instance: instance.map(str::to_string),
            port,
        };
        assert!(served_by_relay(&rnsd(None, None)));
        assert!(served_by_relay(&rnsd(Some("default"), None)));
        assert!(!served_by_relay(&rnsd(Some("work"), None)));
        assert!(!served_by_relay(&rnsd(None, Some(4242))));
        assert!(!served_by_relay(&rnsd(Some("work"), Some(4242))));
    }

    #[cfg(unix)]
    #[test]
    fn the_script_is_written_owner_only_and_removed_with_its_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = ScriptDir::create().unwrap();
        let root = dir.0.clone();
        let script = dir.write(Relay::Linux).unwrap();
        assert_eq!(script, root.join("mesh-relay.sh"));
        assert_eq!(fs::read_to_string(&script).unwrap(), RELAY_SH);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&script), 0o700);
        assert!(dir.write(Relay::Linux).is_err(), "create_new");
        drop(dir);
        assert!(!root.exists());
    }

    #[test]
    fn the_offer_and_the_failures_read_as_worded() {
        assert_eq!(
            offer_text(Relay::Linux),
            "The mesh service (`rnsd`) is not running on this machine. Coyote can install it now with the relay script that ships with this version of Coyote. The script installs rns==1.6.2 with uv, pipx or a Python venv, writes the mesh service config if there is none, and keeps the mesh service running through the `coyote-rnsd` systemd user service."
        );
        let manual = manual_steps(Platform::MacOs);
        for (failed, first) in [
            (
                InstallFailed::NotRun {
                    detail: "bash: not found".to_string(),
                },
                "Coyote could not run the relay script: bash: not found.".to_string(),
            ),
            (
                InstallFailed::Exited { code: Some(1) },
                "The relay script stopped before the mesh service was installed (exit code 1); its lines above say why.".to_string(),
            ),
            (
                InstallFailed::Exited { code: None },
                "The relay script stopped before the mesh service was installed (stopped by a signal); its lines above say why.".to_string(),
            ),
            (
                InstallFailed::TimedOut,
                "The relay script was still running after 10 minutes, so Coyote stopped waiting for it.".to_string(),
            ),
            (
                InstallFailed::NoService,
                "The relay script finished, but Coyote found no mesh service running through the `com.coyote.rnsd` launchd agent.".to_string(),
            ),
            (
                InstallFailed::NoAnswer(agent()),
                "The relay script finished, but the mesh service did not answer within 30 s. Check it with:\n  launchctl print gui/501/com.coyote.rnsd".to_string(),
            ),
        ] {
            assert_eq!(
                failed_text(&failed, Relay::MacOs),
                format!("{first}\n{manual}")
            );
        }
        assert_eq!(
            installed_text(&agent()),
            "The mesh service is installed and running through the `com.coyote.rnsd` launchd agent."
        );
    }

    #[test]
    fn the_manual_steps_name_the_pin_and_the_platform_tools() {
        assert_eq!(
            manual_steps(Platform::Linux),
            "To install the mesh service yourself:\n  \
               1. Install uv:\n       \
                    curl -LsSf https://astral.sh/uv/install.sh | sh\n     \
                  or pipx, from your package manager (for example `sudo apt install pipx`).\n  \
               2. Install the mesh service with it:\n       \
                    uv tool install rns==1.6.2\n     \
                  or: pipx install rns==1.6.2\n     \
                  If `rnsd` is then not found, run `uv tool update-shell` (or `pipx ensurepath`) and open a new terminal.\n  \
               3. Start it:\n       \
                    rnsd\n     \
                  That runs until you close the terminal. To keep it running in the background until you log out:\n       \
                    nohup rnsd -s >/dev/null 2>&1 &\n  \
               4. If a step fails, follow the Reticulum install guide:\n       \
                    https://reticulum.network/manual/gettingstartedfast.html"
        );
        assert_eq!(steps(Platform::Other), steps(Platform::Linux));
        let mac = steps(Platform::MacOs);
        assert!(mac.contains("`brew install uv`") && mac.contains("`brew install pipx`"));
        let windows = steps(Platform::Windows);
        for want in [
            "winget install astral-sh.uv",
            "`py -m pip install --user pipx`",
            "Start-Process rnsd -ArgumentList '-s' -WindowStyle Hidden",
        ] {
            assert!(windows.contains(want), "{want}\n{windows}");
        }
        assert!(!windows.contains("nohup"));
    }

    #[test]
    fn the_texts_without_an_offer_lead_into_the_steps() {
        assert_eq!(
            other_platform_text(),
            format!(
                "The mesh service (`rnsd`) is not running on this machine. Coyote cannot install it here.\n{}",
                manual_steps(Platform::Linux)
            )
        );
        assert_eq!(
            other_service_text("work", Platform::Other),
            format!(
                "The mesh service Coyote is set to use (work) is not running. Coyote installs only the default mesh service, so start yours the way you set it up, or install one yourself:\n{}",
                steps(Platform::Linux)
            )
        );
        assert_eq!(
            declined_steps(Relay::Windows),
            format!(
                "  {}\n{}",
                crate::mesh::setup::INSTALL_COMMAND_WINDOWS,
                manual_steps(Platform::Windows)
            )
        );
    }

    #[test]
    fn every_install_text_uses_the_glossary() {
        let mut texts = vec![
            INSTALL_QUESTION.to_string(),
            INSTALLING.to_string(),
            CHECKING.to_string(),
            DECLINED.to_string(),
            JOIN_WITH_MESH_ON.to_string(),
            other_platform_text(),
            installed_text(&agent()),
        ];
        for relay in [Relay::Linux, Relay::MacOs, Relay::Windows] {
            texts.extend([
                offer_text(relay),
                declined_steps(relay),
                other_service_text("work", relay.platform()),
                failed_text(&InstallFailed::NoService, relay),
                failed_text(&InstallFailed::TimedOut, relay),
            ]);
        }
        for text in texts {
            // The steps by hand name the program to start and the upstream guide, both of
            // which the user types or opens as written.
            let prose = [
                "\n       rnsd\n",
                NOHUP,
                "Start-Process rnsd",
                "Reticulum install guide",
                "https://reticulum.network/",
                SCHEDULED_TASK,
            ]
            .iter()
            .fold(text.clone(), |prose, name| prose.replace(name, "\n"));
            assert_eq!(
                crate::mesh::vocabulary::retired_terms(&prose),
                Vec::<&str>::new(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_script_dir_name_taken_already_is_retried_with_the_next_name() {
        let root = TempDir::new("script-dir-retry");
        let planted = root.path.join("taken");
        fs::create_dir(&planted).unwrap();
        fs::write(planted.join("relay"), "planted").unwrap();
        let mut names = ["taken", "fresh"].into_iter();

        let dir = ScriptDir::create_in(&root.path, || names.next().unwrap().to_string()).unwrap();

        assert_eq!(dir.0, root.path.join("fresh"));
        assert!(dir.0.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dir.0).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        assert_eq!(
            fs::read_to_string(planted.join("relay")).unwrap(),
            "planted"
        );
    }

    #[test]
    fn a_script_dir_gives_up_when_every_name_is_taken() {
        let root = TempDir::new("script-dir-taken");
        fs::create_dir(root.path.join("taken")).unwrap();
        let mut tries = 0;

        let err = ScriptDir::create_in(&root.path, || {
            tries += 1;
            "taken".to_string()
        })
        .err()
        .expect("every name collided, yet a dir was created");

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tries, SCRIPT_DIR_ATTEMPTS);
        assert!(root.path.join("taken").is_dir());
    }
}
