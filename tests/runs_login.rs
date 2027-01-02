//! `--install-daemon` and `--uninstall-daemon` through the built binary. The
//! OS tools are replaced by the debug build's recorder and the platform is
//! forced, so no test touches the real launchd, systemd or registry, and the
//! files land in the sandbox's home.
#![cfg(debug_assertions)] // the login seams exist only in debug builds

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

use common::runs::{
    AutostartSandbox, CLIENT_TIMEOUT, RunsSandbox, TestRunsDaemon, binary, daemon_info_pid,
    output_within, pid_alive,
};

const TOOLS_DIR_ENV: &str = "COYOTE_RUNS_LOGIN_TOOLS_DIR";
const PLATFORM_ENV: &str = "COYOTE_RUNS_LOGIN_PLATFORM";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const CONSOLE_FLASH: &str =
    "A console window may flash briefly at logon; it closes once the daemon starts";

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        text(&output.stdout),
        text(&output.stderr)
    )
}

/// The sandbox's home and a dir for the recorder's answers and log.
struct Login {
    home: PathBuf,
    tools: PathBuf,
}

impl Login {
    fn new(sandbox: &RunsSandbox) -> Self {
        let root = sandbox.config_dir().parent().unwrap().to_path_buf();
        let tools = root.join("tools");
        fs::create_dir_all(&tools).unwrap();
        Self {
            home: root.join("home"),
            tools,
        }
    }

    fn answer(&self, name: &str, code: i32, stdout: &str) {
        fs::write(self.tools.join(format!("{name}.exit")), code.to_string()).unwrap();
        fs::write(self.tools.join(format!("{name}.out")), stdout).unwrap();
    }

    fn command(&self, sandbox: &RunsSandbox, platform: &str) -> Command {
        self.with_seams(sandbox.command(), platform)
    }

    fn with_seams(&self, mut command: Command, platform: &str) -> Command {
        command
            .env(TOOLS_DIR_ENV, &self.tools)
            .env(PLATFORM_ENV, platform)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, sandbox: &RunsSandbox, platform: &str, args: &[&str]) -> Output {
        self.command(sandbox, platform).args(args).output().unwrap()
    }

    /// Each recorded call as its words joined by spaces, then forgotten.
    fn take_calls(&self) -> Vec<String> {
        let log = self.tools.join("calls.log");
        let calls = fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap().join(" "))
            .collect();
        let _ = fs::remove_file(&log);
        calls
    }

    fn home_entries(&self) -> usize {
        fs::read_dir(&self.home).unwrap().count()
    }
}

/// The exe the installed item runs, as the first output line names it.
fn exe_in(stdout: &str) -> String {
    let first = stdout.lines().next().unwrap_or_default();
    let (_, command) = first.rsplit_once(": ").unwrap();
    command
        .strip_suffix(" --runs-daemon")
        .unwrap()
        .trim_matches('"')
        .to_string()
}

fn plist_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join("com.coyote.runs.plist")
}

fn unit_path(home: &Path) -> PathBuf {
    home.join(".config/systemd/user/coyote-runs.service")
}

#[test]
fn the_help_lists_both_flags_under_runs_and_both_verbs_under_coyote_runs() {
    let sandbox = RunsSandbox::new("cache");

    let top = sandbox.command().arg("--help").output().unwrap();
    assert!(top.status.success(), "{}", describe(&top));
    let help = text(&top.stdout);
    let mut heading = "";
    for line in help.lines() {
        if !line.starts_with(' ') && line.ends_with(':') {
            heading = line;
        }
        let line = line.trim_start();
        if line.starts_with("--install-daemon") || line.starts_with("--uninstall-daemon") {
            assert_eq!(heading, "Runs:", "{help}");
            assert!(line.contains("runs daemon"), "{line}");
            assert!(line.contains("login"), "{line}");
        }
    }
    assert!(help.contains("--install-daemon"), "{help}");
    assert!(help.contains("--uninstall-daemon"), "{help}");

    let runs = sandbox.command().args(["runs", "--help"]).output().unwrap();
    assert!(runs.status.success(), "{}", describe(&runs));
    let runs_help = text(&runs.stdout);
    for verb in ["install-daemon", "uninstall-daemon"] {
        assert!(
            runs_help
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing from coyote runs --help:\n{runs_help}"
        );
    }
}

#[test]
fn an_unsupported_platform_is_refused_with_how_to_start_the_daemon_by_hand() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);

    for args in [
        &["--install-daemon"][..],
        &["--uninstall-daemon"],
        &["runs", "install-daemon"],
    ] {
        let output = login.run(&sandbox, "freebsd", args);

        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            describe(&output)
        );
        let stderr = text(&output.stderr);
        assert!(
            stderr.starts_with("error: Coyote cannot start the runs daemon at login on freebsd"),
            "{stderr}"
        );
        assert!(stderr.contains("'coyote --runs-daemon'"), "{stderr}");
        assert!(login.take_calls().is_empty());
        assert_eq!(login.home_entries(), 0);
    }
}

#[test]
fn linux_without_a_user_manager_is_refused_and_writes_nothing() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    login.answer("systemctl-show-environment", 1, "");

    let output = login.run(&sandbox, "linux", &["--install-daemon"]);

    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with("error: No systemd user manager answered"),
        "{stderr}"
    );
    assert!(stderr.contains("'coyote --runs-daemon'"), "{stderr}");
    assert_eq!(login.take_calls(), ["systemctl --user show-environment"]);
    assert_eq!(login.home_entries(), 0);
}

#[test]
fn a_macos_install_twice_rewrites_the_agent_and_uninstall_twice_notes_the_second() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    login.answer("id", 0, "501\n");
    login.answer("launchctl-print", 113, "");
    let plist = plist_path(&login.home);
    let expected_calls = [
        "id -u".to_string(),
        "launchctl bootout gui/501/com.coyote.runs".to_string(),
        "launchctl print gui/501/com.coyote.runs".to_string(),
        format!("launchctl bootstrap gui/501 {}", plist.display()),
    ];

    for args in [&["--install-daemon"][..], &["runs", "install-daemon"]] {
        let output = login.run(&sandbox, "macos", args);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            describe(&output)
        );
        let stdout = text(&output.stdout);
        let content = fs::read_to_string(&plist).unwrap();
        assert!(
            content.contains(&format!("<string>{}</string>", exe_in(&stdout))),
            "{stdout}\n{content}"
        );
        assert!(
            content.contains(&format!(
                "<key>COYOTE_CACHE_DIR</key>\n\t\t<string>{}</string>",
                sandbox.cache_dir().display()
            )),
            "{content}"
        );
        assert_eq!(login.take_calls(), expected_calls);
    }

    let removed = login.run(&sandbox, "macos", &["--uninstall-daemon"]);
    assert_eq!(removed.status.code(), Some(0), "{}", describe(&removed));
    assert!(!plist.exists());
    assert_eq!(login.take_calls(), &expected_calls[..3]);

    let again = login.run(&sandbox, "macos", &["runs", "uninstall-daemon"]);
    assert_eq!(again.status.code(), Some(0), "{}", describe(&again));
    assert_eq!(
        text(&again.stdout).lines().count(),
        1,
        "{}",
        describe(&again)
    );
    assert!(text(&again.stdout).starts_with("No runs daemon login item"));
    assert!(login.take_calls().is_empty());
}

#[test]
fn a_linux_install_twice_rewrites_the_unit_and_starts_it_while_no_daemon_serves() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    let unit = unit_path(&login.home);

    for _ in 0..2 {
        let output = login.run(&sandbox, "linux", &["--install-daemon"]);

        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        let stdout = text(&output.stdout);
        assert!(stdout.contains("loginctl enable-linger"), "{stdout}");
        let content = fs::read_to_string(&unit).unwrap();
        assert!(content.contains("Type=exec\n"), "{content}");
        assert!(!content.contains("Restart="), "{content}");
        assert_eq!(
            login.take_calls(),
            [
                "systemctl --user show-environment",
                "systemctl --user daemon-reload",
                "systemctl --user enable coyote-runs.service",
                "systemctl --user start coyote-runs.service",
            ]
        );
    }

    let removed = login.run(&sandbox, "linux", &["runs", "uninstall-daemon"]);
    assert_eq!(removed.status.code(), Some(0), "{}", describe(&removed));
    assert!(!unit.exists());
    assert_eq!(
        login.take_calls(),
        [
            "systemctl --user disable coyote-runs.service",
            "systemctl --user daemon-reload",
        ]
    );
}

#[test]
fn a_windows_install_twice_keeps_the_serving_daemon_and_writes_the_run_value() {
    let mut daemon = TestRunsDaemon::start();
    let sandbox = daemon.shared_sandbox();
    let login = Login::new(&sandbox);
    let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    for _ in 0..2 {
        let output = login.run(&sandbox, "windows", &["--install-daemon"]);

        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
        let stdout = text(&output.stdout);
        let exe = exe_in(&stdout);
        assert!(
            stdout.lines().any(|line| line.ends_with(CONSOLE_FLASH)),
            "{stdout}"
        );
        assert_eq!(
            login.take_calls(),
            [
                r"reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run /v CoyoteRuns".to_string(),
                format!("reg add {run_key} /v CoyoteRuns /t REG_SZ /d \"{exe}\" --runs-daemon /f"),
            ]
        );
        assert!(!text(&output.stderr).contains("Started the runs daemon"));
    }
    assert!(daemon.is_running());

    let removed = login.run(&sandbox, "windows", &["--uninstall-daemon"]);
    assert_eq!(removed.status.code(), Some(0), "{}", describe(&removed));
    assert_eq!(
        login.take_calls(),
        [
            format!("reg query {run_key} /v CoyoteRuns"),
            format!("reg delete {run_key} /v CoyoteRuns /f"),
        ]
    );
    assert!(daemon.is_running());
}

#[test]
fn a_windows_install_with_no_daemon_serving_starts_one() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    let login = Login::new(sandbox);
    login.answer("reg-query", 1, "");
    assert_eq!(daemon_info_pid(&sandbox.runs_dir()), None);

    let mut child = login
        .command(sandbox, "windows")
        .arg("--install-daemon")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = output_within(&mut child, CLIENT_TIMEOUT);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("Started the runs daemon"),
        "{}",
        describe(&output)
    );
    let pid = daemon_info_pid(&sandbox.runs_dir()).expect("the install started a daemon");
    assert!(pid_alive(pid), "{}", describe(&output));
    assert!(
        login
            .take_calls()
            .iter()
            .any(|call| call.starts_with(&format!("reg add {RUN_KEY} /v CoyoteRuns "))),
    );
}

/// `command` without `COYOTE_CACHE_DIR`, so the cache falls back to the
/// sandbox's home.
fn without_cache_dir(mut command: Command) -> Command {
    command
        .env_remove("COYOTE_CACHE_DIR")
        .env_remove("XDG_CACHE_HOME");
    command
}

#[test]
fn the_macos_agent_has_the_spec_keys_absolute_paths_and_mode_0644_and_no_env_without_a_cache_dir() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    login.answer("id", 0, "501\n");
    login.answer("launchctl-print", 113, "");

    let output = without_cache_dir(login.command(&sandbox, "macos"))
        .arg("--install-daemon")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let exe = exe_in(&text(&output.stdout));
    assert!(Path::new(&exe).is_absolute(), "{exe}");
    let plist = plist_path(&login.home);
    let content = fs::read_to_string(&plist).unwrap();
    for expected in [
        "<key>Label</key>\n\t<string>com.coyote.runs</string>".to_string(),
        format!(
            "<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{exe}</string>\n\t\t<string>--runs-daemon</string>\n\t</array>"
        ),
        "<key>RunAtLoad</key>\n\t<true/>".to_string(),
        "<key>KeepAlive</key>\n\t<false/>".to_string(),
        "<key>ProcessType</key>\n\t<string>Background</string>".to_string(),
    ] {
        assert!(content.contains(&expected), "{expected}\n---\n{content}");
    }
    assert!(!content.contains("EnvironmentVariables"), "{content}");
    assert!(
        !content.contains('~') && !content.contains("$HOME"),
        "{content}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&plist).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "{mode:o}");
    }
}

#[test]
fn the_linux_unit_quotes_and_escapes_the_exe_and_omits_the_env_without_a_cache_dir() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    let odd = login.home.parent().unwrap().join("we%ird$dir sp");
    fs::create_dir_all(&odd).unwrap();
    let exe = odd.join(if cfg!(windows) {
        "coyote.exe"
    } else {
        "coyote"
    });
    fs::copy(binary(), &exe).unwrap();

    let output = without_cache_dir(login.with_seams(sandbox.command_running(&exe), "linux"))
        .env("PATH", "")
        .arg("--install-daemon")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = text(&output.stdout);
    assert!(stdout.contains(&exe.display().to_string()), "{stdout}");
    let content = fs::read_to_string(unit_path(&login.home)).unwrap();
    let exec = systemd_quoted(&exe.display().to_string(), true);
    assert!(
        content.contains(&format!("ExecStart={exec} --runs-daemon\n")),
        "{content}"
    );
    assert!(content.contains("WantedBy=default.target"), "{content}");
    assert!(!content.contains("Environment="), "{content}");
}

#[test]
fn the_linux_unit_carries_the_cache_dir_set_at_install() {
    let sandbox = RunsSandbox::new("ca%che");
    let login = Login::new(&sandbox);

    let output = login.run(&sandbox, "linux", &["runs", "install-daemon"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let content = fs::read_to_string(unit_path(&login.home)).unwrap();
    let environment = systemd_quoted(
        &format!("COYOTE_CACHE_DIR={}", sandbox.cache_dir().display()),
        false,
    );
    assert!(
        content.contains(&format!("Environment={environment}\n")),
        "{content}"
    );
}

/// `value` quoted as a unit file quotes it: `\` and `"` escaped, `%`
/// doubled, and `$` doubled where the key expands variables (ExecStart).
fn systemd_quoted(value: &str, dollar: bool) -> String {
    let mut escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    if dollar {
        escaped = escaped.replace('$', "$$");
    }
    format!("\"{escaped}\"")
}

#[cfg(unix)]
#[test]
fn the_item_runs_the_first_coyote_on_path_that_is_this_binary() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);
    let root = login.home.parent().unwrap().to_path_buf();
    let (other, linked) = (root.join("bin-other"), root.join("bin-linked"));
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&linked).unwrap();
    fs::write(other.join("coyote"), "#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(other.join("coyote"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::os::unix::fs::symlink(binary(), linked.join("coyote")).unwrap();
    login.answer("id", 0, "501\n");
    login.answer("launchctl-print", 113, "");

    let output = login
        .command(&sandbox, "macos")
        .env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", other.display(), linked.display()),
        )
        .arg("--install-daemon")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let used = linked.join("coyote").display().to_string();
    assert_eq!(exe_in(&text(&output.stdout)), used, "{}", describe(&output));
    let content = fs::read_to_string(plist_path(&login.home)).unwrap();
    assert!(
        content.contains(&format!("<string>{used}</string>")),
        "{content}"
    );
}

#[test]
fn a_windows_install_keeps_a_task_manager_disabled_item_off_and_says_so() {
    let mut daemon = TestRunsDaemon::start();
    let sandbox = daemon.shared_sandbox();
    let login = Login::new(&sandbox);
    login.answer(
        "reg-query",
        0,
        "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run\r\n    CoyoteRuns    REG_BINARY    030000000000000000000000\r\n\r\n",
    );

    let output = login.run(&sandbox, "windows", &["runs", "install-daemon"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        text(&output.stdout).contains("disabled"),
        "{}",
        describe(&output)
    );
    let calls = login.take_calls();
    assert!(
        calls
            .iter()
            .all(|call| !call.contains("StartupApproved") || call.starts_with("reg query ")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with(&format!("reg add {RUN_KEY} /v CoyoteRuns "))),
        "{calls:?}"
    );
    assert!(daemon.is_running());
}

#[test]
fn uninstall_with_nothing_installed_notes_it_in_one_line_on_linux_and_windows() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);

    let linux = login.run(&sandbox, "linux", &["--uninstall-daemon"]);
    assert_eq!(linux.status.code(), Some(0), "{}", describe(&linux));
    assert_eq!(
        text(&linux.stdout).lines().count(),
        1,
        "{}",
        describe(&linux)
    );
    assert!(text(&linux.stdout).starts_with("No runs daemon login item"));
    assert!(login.take_calls().is_empty());

    login.answer("reg-query", 1, "");
    let windows = login.run(&sandbox, "windows", &["runs", "uninstall-daemon"]);
    assert_eq!(windows.status.code(), Some(0), "{}", describe(&windows));
    assert_eq!(
        text(&windows.stdout).lines().count(),
        1,
        "{}",
        describe(&windows)
    );
    assert!(text(&windows.stdout).starts_with("No runs daemon login item"));
    assert!(
        login
            .take_calls()
            .iter()
            .all(|call| !call.starts_with("reg delete")),
    );
    assert_eq!(login.home_entries(), 0);
}

#[test]
fn install_and_uninstall_conflict_with_each_other_and_with_memory_migrate() {
    let sandbox = RunsSandbox::new("cache");
    let login = Login::new(&sandbox);

    for args in [
        &["--install-daemon", "--uninstall-daemon"][..],
        &["--memory-migrate", "workspace", "--install-daemon"],
        &["--memory-migrate", "workspace", "--uninstall-daemon"],
        &["--install-daemon", "--run-clean"],
        &["runs", "install-daemon", "extra"],
    ] {
        let output = login.run(&sandbox, "linux", args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            describe(&output)
        );
        assert!(login.take_calls().is_empty(), "{args:?}");
        assert_eq!(login.home_entries(), 0, "{args:?}");
    }
}

/// A sandbox whose daemon is running one run that waits for a gate file.
#[cfg(unix)]
fn with_an_active_run() -> (AutostartSandbox, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    let gate = sandbox.config_dir().join("gate");
    let child = sandbox.config_dir().join("held.sh");
    fs::write(
        &child,
        format!(
            "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
            gate.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
    let submitted = sandbox
        .command()
        .env("COYOTE_RUNS_CHILD_EXE", &child)
        .args(["--run", "hold"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(submitted.status.success(), "{}", describe(&submitted));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let groups = sandbox
            .command()
            .args(["--list-run-groups", "--json"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&groups.stdout).unwrap();
        if report["groups"][0]["running"] == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "the run never started: {report}");
        std::thread::sleep(Duration::from_millis(50));
    }
    (autostart, gate)
}

#[cfg(unix)]
#[test]
fn uninstall_never_stops_a_daemon_with_active_runs() {
    let (autostart, gate) = with_an_active_run();
    let sandbox = autostart.sandbox();
    let login = Login::new(sandbox);
    login.answer("id", 0, "501\n");
    login.answer("launchctl-print", 0, "state = running\n");

    let installed = login.run(sandbox, "macos", &["--install-daemon"]);
    assert_eq!(installed.status.code(), Some(0), "{}", describe(&installed));
    assert!(
        login
            .take_calls()
            .iter()
            .all(|call| !call.contains("bootout")),
        "install with active runs must not boot the daemon out"
    );

    let removed = login.run(sandbox, "macos", &["runs", "uninstall-daemon"]);
    assert_eq!(removed.status.code(), Some(0), "{}", describe(&removed));
    assert!(!plist_path(&login.home).exists());
    assert!(
        text(&removed.stdout).contains("logout"),
        "{}",
        describe(&removed)
    );
    assert!(
        login
            .take_calls()
            .iter()
            .all(|call| !call.contains("bootout"))
    );

    let linux = login.run(sandbox, "linux", &["--install-daemon"]);
    assert_eq!(linux.status.code(), Some(0), "{}", describe(&linux));
    assert!(
        login
            .take_calls()
            .iter()
            .all(|call| !call.contains(" start ")),
        "a serving daemon needs no start"
    );
    let linux = login.run(sandbox, "linux", &["--uninstall-daemon"]);
    assert_eq!(linux.status.code(), Some(0), "{}", describe(&linux));
    let calls = login.take_calls();
    assert!(
        calls
            .iter()
            .all(|call| !call.contains("--now") && !call.contains(" stop ")),
        "{calls:?}"
    );

    let listed = sandbox
        .command()
        .args(["--list-run-groups", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(report["groups"][0]["running"], 1, "{report}");
    fs::write(gate, "").unwrap();
}
