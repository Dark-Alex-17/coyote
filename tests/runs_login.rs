//! `--install-daemon` and `--uninstall-daemon` through the built binary. The
//! OS tools are replaced by the debug build's recorder and the platform is
//! forced, so no test touches the real launchd, systemd or registry, and the
//! files land in the sandbox's home.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::runs::{RunsSandbox, TestRunsDaemon};

const TOOLS_DIR_ENV: &str = "COYOTE_RUNS_LOGIN_TOOLS_DIR";
const PLATFORM_ENV: &str = "COYOTE_RUNS_LOGIN_PLATFORM";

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
        let mut command = sandbox.command();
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
        let exe = exe_in(&text(&output.stdout));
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
