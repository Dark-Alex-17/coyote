//! The Windows item: a value under the per-user Run key, which needs no
//! elevation and shows in Task Manager's startup apps.

use super::{
    DAEMON_FLAG, DaemonState, Installed, LoginItem, Runner, SERVING_UNCHANGED, not_installed,
    run_checked,
};
use crate::utils::get_env_name;
use anyhow::{Context, Result};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Task Manager keeps the user's on/off choice for each Run value.
/// Only ever read, so a disabled item stays disabled.
const APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const VALUE: &str = "CoyoteRuns";
/// The binary is a console program, so Windows opens a console for it at
/// logon until the daemon detaches from it.
const CONSOLE_FLASH: &str =
    "A console window may flash briefly at logon; it closes once the daemon starts";

/// The Run value does not start anything until the next logon, so the
/// caller starts a daemon when none serves.
pub(super) fn install(
    runner: &mut dyn Runner,
    item: &LoginItem,
    state: DaemonState,
) -> Result<Installed> {
    let disabled = disabled_in_task_manager(runner)?;
    let data = run_value(&item.exe);
    run_checked(
        runner,
        "reg",
        &[
            "add", RUN_KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &data, "/f",
        ],
    )?;
    let mut lines = vec![
        format!(
            "Installed the login item {RUN_KEY}\\{VALUE}, which starts the runs daemon at login: {data}"
        ),
        CONSOLE_FLASH.to_string(),
    ];
    if disabled {
        lines.push(format!(
            "Task Manager has {VALUE} disabled; enable it under Startup apps for it to start at login"
        ));
    }
    if item.cache_dir.is_some() {
        let name = get_env_name("cache_dir");
        lines.push(format!(
            "A Run value cannot carry {name}, so the daemon started at login serves the default \
             queue; set {name} as a user environment variable to keep this one"
        ));
    }
    if state != DaemonState::Stopped {
        lines.push(SERVING_UNCHANGED.to_string());
    }
    Ok(Installed {
        lines,
        start_daemon: state == DaemonState::Stopped,
    })
}

pub(super) fn uninstall(runner: &mut dyn Runner) -> Result<Vec<String>> {
    let shown = format!("{RUN_KEY}\\{VALUE}");
    let query = runner
        .run("reg", &["query", RUN_KEY, "/v", VALUE])
        .context("Failed to run 'reg query'")?;
    if !query.success() {
        return Ok(vec![not_installed(&shown)]);
    }
    run_checked(runner, "reg", &["delete", RUN_KEY, "/v", VALUE, "/f"])?;
    Ok(vec![format!("Removed the login item {shown}")])
}

/// The exe is quoted, so a path with spaces is one program name.
fn run_value(exe: &str) -> String {
    format!("\"{exe}\" {DAEMON_FLAG}")
}

fn disabled_in_task_manager(runner: &mut dyn Runner) -> Result<bool> {
    let output = runner
        .run("reg", &["query", APPROVED_KEY, "/v", VALUE])
        .context("Failed to run 'reg query'")?;
    Ok(output.success() && approved_flag(&output.stdout).is_some_and(|flag| flag % 2 == 1))
}

/// The first byte of the value's data in `reg query` output; Task Manager
/// sets it odd when the user turns the item off.
fn approved_flag(stdout: &str) -> Option<u8> {
    let data = stdout.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != VALUE || words.next()? != "REG_BINARY" {
            return None;
        }
        words.next()
    })?;
    u8::from_str_radix(data.get(..2)?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::super::test_runner::FakeRunner;
    use super::*;
    use std::path::Path;

    const DISABLED: &str = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run\r\n    CoyoteRuns    REG_BINARY    030000005B1F0C3A2B7DDA01\r\n\r\n";
    const ENABLED: &str = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run\r\n    CoyoteRuns    REG_BINARY    020000000000000000000000\r\n\r\n";

    fn item() -> LoginItem {
        LoginItem {
            exe: r"C:\Program Files\Coyote\coyote.exe".to_string(),
            cache_dir: None,
            home: Path::new(r"C:\Users\ada").to_path_buf(),
        }
    }

    #[test]
    fn the_run_value_quotes_the_exe() {
        assert_eq!(
            run_value(r"C:\Program Files\Coyote\coyote.exe"),
            r#""C:\Program Files\Coyote\coyote.exe" --runs-daemon"#
        );
    }

    #[test]
    fn install_adds_the_run_value_and_asks_for_a_daemon_when_none_serves() {
        let mut runner = FakeRunner::new(|call| match call {
            call if call.starts_with("reg query") => (1, ""),
            _ => (0, ""),
        });

        let installed = install(&mut runner, &item(), DaemonState::Stopped).unwrap();

        assert_eq!(
            runner.calls,
            [
                format!("reg query {APPROVED_KEY} /v CoyoteRuns"),
                format!(
                    r#"reg add {RUN_KEY} /v CoyoteRuns /t REG_SZ /d "C:\Program Files\Coyote\coyote.exe" --runs-daemon /f"#
                ),
            ]
        );
        assert!(installed.start_daemon);
        assert_eq!(installed.lines.len(), 2, "{:?}", installed.lines);
        assert!(
            installed.lines[0].contains(r#""C:\Program Files\Coyote\coyote.exe" --runs-daemon"#),
            "{:?}",
            installed.lines
        );
        assert_eq!(installed.lines[1], CONSOLE_FLASH);
    }

    #[test]
    fn install_leaves_a_serving_daemon_alone() {
        for state in [DaemonState::Idle, DaemonState::Busy] {
            let mut runner = FakeRunner::succeeding();

            let installed = install(&mut runner, &item(), state).unwrap();

            assert!(!installed.start_daemon, "{state:?}");
            assert_eq!(
                installed.lines.last().unwrap(),
                SERVING_UNCHANGED,
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_cache_dir_set_at_install_time_is_reported_as_not_carried() {
        let mut runner = FakeRunner::new(|call| match call {
            call if call.starts_with("reg query") => (1, ""),
            _ => (0, ""),
        });
        let item = LoginItem {
            cache_dir: Some(r"D:\coyote\cache".to_string()),
            ..item()
        };

        let installed = install(&mut runner, &item, DaemonState::Stopped).unwrap();

        assert_eq!(installed.lines.len(), 3, "{:?}", installed.lines);
        assert!(
            installed.lines[2].contains("cannot carry COYOTE_CACHE_DIR"),
            "{:?}",
            installed.lines
        );
        assert!(
            runner.calls[1]
                .ends_with(r#"/d "C:\Program Files\Coyote\coyote.exe" --runs-daemon /f"#),
            "{:?}",
            runner.calls
        );
    }

    #[test]
    fn a_task_manager_disabled_item_is_reported_and_never_written() {
        let mut runner = FakeRunner::new(|call| match call {
            call if call.starts_with("reg query") => (0, DISABLED),
            _ => (0, ""),
        });

        let installed = install(&mut runner, &item(), DaemonState::Idle).unwrap();

        assert!(
            installed.lines[2].contains("Task Manager has CoyoteRuns disabled"),
            "{:?}",
            installed.lines
        );
        assert_eq!(runner.calls.len(), 2, "{:?}", runner.calls);
        assert!(runner.calls[0].starts_with("reg query"));
        assert!(runner.calls[1].starts_with(&format!("reg add {RUN_KEY} ")));
    }

    #[test]
    fn the_task_manager_flag_is_the_first_byte_of_the_value() {
        assert_eq!(approved_flag(DISABLED), Some(3));
        assert_eq!(approved_flag(ENABLED), Some(2));
        assert_eq!(approved_flag(""), None);
    }

    #[test]
    fn uninstall_deletes_the_run_value() {
        let mut runner = FakeRunner::succeeding();

        let lines = uninstall(&mut runner).unwrap();

        assert_eq!(
            runner.calls,
            [
                format!("reg query {RUN_KEY} /v CoyoteRuns"),
                format!("reg delete {RUN_KEY} /v CoyoteRuns /f"),
            ]
        );
        assert_eq!(
            lines,
            [format!("Removed the login item {RUN_KEY}\\CoyoteRuns")]
        );
    }

    #[test]
    fn uninstall_with_nothing_installed_is_a_one_line_note() {
        let mut runner = FakeRunner::new(|_| (1, ""));

        let lines = uninstall(&mut runner).unwrap();

        assert_eq!(runner.calls.len(), 1);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("No runs daemon login item"),
            "{lines:?}"
        );
    }
}
