//! The per-user login item that starts the runs daemon (`coyote
//! --runs-daemon`): a launchd agent on macOS, a systemd user unit on Linux
//! and a value under the Run key on Windows. The OS tools are reached only
//! through a `Runner`, so tests never touch the real service managers.

mod launchd;
mod systemd;
mod windows;

use super::engine::Engine;
use super::paths::RunsPaths;
use crate::utils::get_env_name;
use anyhow::{Context, Result, bail};
use std::env;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DAEMON_FLAG: &str = "--runs-daemon";
const MANUAL_START: &str = "Start 'coyote --runs-daemon' from your own startup mechanism instead.";
const SERVING_UNCHANGED: &str = "A runs daemon is already serving, so it keeps running \
     unchanged; the new login item applies the next time it starts";
/// Replaces the OS tools with a recorder in debug builds, so a test can
/// install without touching the real service managers.
#[cfg(debug_assertions)]
const TOOLS_DIR_ENV: &str = "COYOTE_RUNS_LOGIN_TOOLS_DIR";
/// Picks the backend in place of the host's OS in debug builds.
#[cfg(debug_assertions)]
const PLATFORM_ENV: &str = "COYOTE_RUNS_LOGIN_PLATFORM";

/// How an OS tool exited and what it printed.
pub(crate) struct ToolOutput {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl ToolOutput {
    pub(crate) fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Why the tool failed, in a few words.
    fn failure(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        match self.code {
            Some(code) => format!("exit code {code}"),
            None => "killed by a signal".to_string(),
        }
    }
}

/// Runs the OS tools a backend needs: launchctl, systemctl, reg and id.
pub(crate) trait Runner {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<ToolOutput>;
}

struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<ToolOutput> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        Ok(ToolOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Appends each call to `calls.log` in `dir`, one JSON array per line, and
/// answers it with the exit code in `<name>.exit` (0 when absent) and the
/// output in `<name>.out`. `<name>` is the program and its first argument
/// that is not an option, such as `launchctl-bootout`.
#[cfg(debug_assertions)]
struct RecordingRunner {
    dir: PathBuf,
}

#[cfg(debug_assertions)]
impl Runner for RecordingRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<ToolOutput> {
        use std::io::Write;

        let call: Vec<&str> = std::iter::once(program)
            .chain(args.iter().copied())
            .collect();
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("calls.log"))?;
        writeln!(log, "{}", serde_json::to_string(&call)?)?;
        let name = match args.iter().find(|arg| !arg.starts_with('-')) {
            Some(subcommand) => format!("{program}-{subcommand}"),
            None => program.to_string(),
        };
        let code = fs::read_to_string(self.dir.join(format!("{name}.exit")))
            .ok()
            .and_then(|code| code.trim().parse().ok())
            .unwrap_or(0);
        Ok(ToolOutput {
            code: Some(code),
            stdout: fs::read_to_string(self.dir.join(format!("{name}.out"))).unwrap_or_default(),
            stderr: String::new(),
        })
    }
}

pub(crate) fn runner() -> Box<dyn Runner> {
    #[cfg(debug_assertions)]
    if let Some(dir) = env::var_os(TOOLS_DIR_ENV) {
        return Box::new(RecordingRunner {
            dir: PathBuf::from(dir),
        });
    }
    Box::new(SystemRunner)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Platform {
    MacOs,
    Linux,
    Windows,
    Other(String),
}

impl Platform {
    pub(crate) fn current() -> Self {
        #[cfg(debug_assertions)]
        if let Some(os) = env::var_os(PLATFORM_ENV) {
            return Self::named(&os.to_string_lossy());
        }
        Self::named(env::consts::OS)
    }

    fn named(os: &str) -> Self {
        match os {
            "macos" => Self::MacOs,
            "linux" => Self::Linux,
            "windows" => Self::Windows,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonState {
    Stopped,
    Idle,
    /// Holding a run that stopping the daemon would drop: anything
    /// unfinished but a plain stash.
    Busy,
}

impl DaemonState {
    pub(crate) async fn of(paths: &RunsPaths) -> Self {
        let Ok(mut engine) = Engine::connect(paths).await else {
            return Self::Stopped;
        };
        match engine.has_active_runs().await {
            Ok(false) => Self::Idle,
            // A daemon that answers the connection but not the status
            // request may still have runs going.
            Ok(true) | Err(_) => Self::Busy,
        }
    }
}

/// What the login item runs, as absolute paths.
pub(crate) struct LoginItem {
    pub(crate) exe: String,
    /// `COYOTE_CACHE_DIR` when it was set at install time, so the daemon
    /// serves the same queue as the shell that installed it.
    pub(crate) cache_dir: Option<String>,
    pub(crate) home: PathBuf,
}

impl LoginItem {
    pub(crate) fn current() -> Result<Self> {
        let current = env::current_exe().context("Failed to find the coyote binary")?;
        let exe = stable_exe(&current, env::var_os("PATH").as_deref());
        let cache_dir = match env::var_os(get_env_name("cache_dir")) {
            Some(dir) => {
                let dir = std::path::absolute(PathBuf::from(dir))
                    .context("Failed to resolve the cache dir")?;
                Some(utf8(&dir)?.to_string())
            }
            None => None,
        };
        Ok(Self {
            exe: utf8(&exe)?.to_string(),
            cache_dir,
            home: home_dir()?,
        })
    }

    /// The command line the item runs, for the output.
    fn command(&self) -> String {
        format!("{} {DAEMON_FLAG}", self.exe)
    }

    /// Each item format is line-based, so a line break in a path would
    /// smuggle in another key, directive or command.
    fn check_single_line(&self) -> Result<()> {
        let paths = [
            ("binary path", Some(&self.exe)),
            ("cache dir", self.cache_dir.as_ref()),
        ];
        for (what, path) in paths {
            if let Some(path) = path
                && path.contains(['\n', '\r'])
            {
                bail!("The {what} {path:?} contains a line break, so it cannot go in a login item");
            }
        }
        Ok(())
    }
}

/// `HOME` comes first on every host, so a test's sandboxed home holds even
/// where the platform asks the OS for the profile dir instead.
pub(crate) fn home_dir() -> Result<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .context("Failed to find the home directory")
}

/// The first `coyote` on `path_var` that is `current` under another name,
/// such as Homebrew's `bin/coyote` link to the versioned Cellar binary, so
/// the item survives an upgrade; else `current`.
fn stable_exe(current: &Path, path_var: Option<&OsStr>) -> PathBuf {
    let Ok(canonical) = fs::canonicalize(current) else {
        return current.to_path_buf();
    };
    let name = format!("coyote{}", env::consts::EXE_SUFFIX);
    path_var
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|candidate| fs::canonicalize(candidate).is_ok_and(|found| found == canonical))
        .unwrap_or_else(|| current.to_path_buf())
}

#[derive(Debug)]
pub(crate) struct Installed {
    pub(crate) lines: Vec<String>,
    /// The item does not start a daemon now, so the caller starts one.
    pub(crate) start_daemon: bool,
}

pub(crate) fn install(
    runner: &mut dyn Runner,
    platform: &Platform,
    item: &LoginItem,
    state: DaemonState,
) -> Result<Installed> {
    item.check_single_line()?;
    match platform {
        Platform::MacOs => launchd::install(runner, item, state),
        Platform::Linux => systemd::install(runner, item, state),
        Platform::Windows => windows::install(runner, item, state),
        Platform::Other(os) => bail!(unsupported(os)),
    }
}

/// Removes the item. A daemon with active runs is never stopped.
pub(crate) fn uninstall(
    runner: &mut dyn Runner,
    platform: &Platform,
    home: &Path,
    state: DaemonState,
) -> Result<Vec<String>> {
    match platform {
        Platform::MacOs => launchd::uninstall(runner, home, state),
        Platform::Linux => systemd::uninstall(runner, home),
        Platform::Windows => windows::uninstall(runner),
        Platform::Other(os) => bail!(unsupported(os)),
    }
}

fn unsupported(os: &str) -> String {
    format!(
        "Coyote cannot start the runs daemon at login on {os}: it knows launchd on macOS, a \
         systemd user manager on Linux and the Run registry key on Windows. {MANUAL_START}"
    )
}

fn not_installed(location: impl Display) -> String {
    format!("No runs daemon login item is installed ({location} does not exist)")
}

/// Runs `program`, failing unless it exits 0.
fn run_checked(runner: &mut dyn Runner, program: &str, args: &[&str]) -> Result<ToolOutput> {
    let shown = format!("{program} {}", args.join(" "));
    let output = runner
        .run(program, args)
        .with_context(|| format!("Failed to run '{shown}'"))?;
    if !output.success() {
        bail!("'{shown}' failed: {}", output.failure());
    }
    Ok(output)
}

/// Service managers read these files as another user, so they are written
/// 0644 whatever the umask.
fn write_item_file(path: &Path, content: &str) -> Result<()> {
    crate::mesh::write_atomically(path, content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("Failed to set the mode of '{}'", path.display()))?;
    }
    Ok(())
}

fn remove_item_file(path: &Path) -> Result<()> {
    fs::remove_file(path).with_context(|| format!("Failed to remove '{}'", path.display()))
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("The path '{}' is not valid UTF-8", path.display()))
}

#[cfg(test)]
pub(super) mod test_runner {
    use super::{Runner, ToolOutput};
    use std::io;

    /// Records each call as one line and answers it from `answer`, which
    /// gets that line and returns the exit code and the output.
    pub(crate) struct FakeRunner {
        pub(crate) calls: Vec<String>,
        answer: fn(&str) -> (i32, &'static str),
    }

    impl FakeRunner {
        pub(crate) fn new(answer: fn(&str) -> (i32, &'static str)) -> Self {
            Self {
                calls: Vec::new(),
                answer,
            }
        }

        pub(crate) fn succeeding() -> Self {
            Self::new(|_| (0, ""))
        }
    }

    impl Runner for FakeRunner {
        fn run(&mut self, program: &str, args: &[&str]) -> io::Result<ToolOutput> {
            let call = std::iter::once(program)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            let (code, stdout) = (self.answer)(&call);
            self.calls.push(call);
            Ok(ToolOutput {
                code: Some(code),
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_runner::FakeRunner;
    use super::*;
    use crate::mesh::test_support::TempDir;

    fn item(home: &Path) -> LoginItem {
        LoginItem {
            exe: "/opt/coyote/bin/coyote".to_string(),
            cache_dir: None,
            home: home.to_path_buf(),
        }
    }

    #[test]
    fn a_path_entry_reaching_the_running_binary_is_preferred_to_its_own_path() {
        let dir = TempDir::new("login-stable-exe");
        let name = format!("coyote{}", env::consts::EXE_SUFFIX);
        let real = dir.path.join("real");
        let other = dir.path.join("other");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&other).unwrap();
        let current = real.join(&name);
        fs::write(&current, "binary").unwrap();
        fs::write(other.join(&name), "another binary").unwrap();
        let through = other.join("..").join("real");
        let path_var =
            env::join_paths([other.clone(), PathBuf::from("real"), through.clone()]).unwrap();

        assert_eq!(stable_exe(&current, Some(&path_var)), through.join(&name));
    }

    #[test]
    fn without_a_path_entry_reaching_it_the_running_binary_is_used() {
        let dir = TempDir::new("login-current-exe");
        let current = dir.path.join(format!("coyote{}", env::consts::EXE_SUFFIX));
        fs::write(&current, "binary").unwrap();
        let elsewhere = TempDir::new("login-elsewhere");
        fs::write(
            elsewhere
                .path
                .join(format!("coyote{}", env::consts::EXE_SUFFIX)),
            "another binary",
        )
        .unwrap();
        let path_var = env::join_paths([elsewhere.path.clone()]).unwrap();

        assert_eq!(stable_exe(&current, Some(&path_var)), current);
        assert_eq!(stable_exe(&current, None), current);
    }

    #[test]
    fn an_unsupported_platform_is_refused_and_nothing_runs_or_is_written() {
        let home = TempDir::new("login-unsupported");
        let mut runner = FakeRunner::succeeding();
        let platform = Platform::Other("freebsd".to_string());

        let installed = install(
            &mut runner,
            &platform,
            &item(&home.path),
            DaemonState::Stopped,
        );
        let removed = uninstall(&mut runner, &platform, &home.path, DaemonState::Stopped);

        for error in [installed.err().unwrap(), removed.err().unwrap()] {
            let message = error.to_string();
            assert!(message.contains("on freebsd"), "{message}");
            assert!(message.contains("launchd"), "{message}");
            assert!(message.contains("systemd user manager"), "{message}");
            assert!(message.contains("'coyote --runs-daemon'"), "{message}");
        }
        assert!(runner.calls.is_empty());
        assert_eq!(fs::read_dir(&home.path).unwrap().count(), 0);
    }

    #[test]
    fn platforms_are_named_as_rust_names_the_os() {
        assert_eq!(Platform::named("macos"), Platform::MacOs);
        assert_eq!(Platform::named("linux"), Platform::Linux);
        assert_eq!(Platform::named("windows"), Platform::Windows);
        assert_eq!(
            Platform::named("netbsd"),
            Platform::Other("netbsd".to_string())
        );
    }

    #[test]
    fn a_line_break_in_the_binary_path_or_cache_dir_is_refused_before_anything_runs() {
        let platforms = [Platform::MacOs, Platform::Linux, Platform::Windows];
        for (exe, cache_dir) in [
            ("/opt/coyote/bin/coyote\nExecStartPre=/bin/sh", None),
            (
                "/opt/coyote/bin/coyote",
                Some("/tmp/cache\r\nRestart=always"),
            ),
        ] {
            for platform in &platforms {
                let home = TempDir::new("login-line-break");
                let mut runner = FakeRunner::succeeding();
                let item = LoginItem {
                    exe: exe.to_string(),
                    cache_dir: cache_dir.map(str::to_string),
                    home: home.path.clone(),
                };

                let error = install(&mut runner, platform, &item, DaemonState::Stopped)
                    .unwrap_err()
                    .to_string();

                assert!(error.contains("line break"), "{platform:?}: {error}");
                assert!(runner.calls.is_empty(), "{platform:?}: {:?}", runner.calls);
                assert_eq!(fs::read_dir(&home.path).unwrap().count(), 0);
            }
        }
    }
}
