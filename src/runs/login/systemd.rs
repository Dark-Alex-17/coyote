//! The Linux item: a systemd user unit.

use super::{
    DAEMON_FLAG, DaemonState, Installed, LoginItem, MANUAL_START, Runner, SERVING_UNCHANGED,
    not_installed, remove_item_file, run_checked, write_item_file,
};
use crate::utils::get_env_name;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

const UNIT: &str = "coyote-runs.service";

fn unit_path(home: &Path) -> PathBuf {
    home.join(".config").join("systemd").join("user").join(UNIT)
}

/// Writes and enables the unit, starting it when no daemon serves. Nothing
/// is written unless a user manager answers.
pub(super) fn install(
    runner: &mut dyn Runner,
    item: &LoginItem,
    state: DaemonState,
) -> Result<Installed> {
    require_user_manager(runner)?;
    let path = unit_path(&item.home);
    write_item_file(&path, &unit(item))?;
    run_checked(runner, "systemctl", &["--user", "daemon-reload"])?;
    run_checked(runner, "systemctl", &["--user", "enable", UNIT])?;
    let mut lines = vec![
        format!(
            "Installed the systemd user unit '{}', which starts the runs daemon at login: {}",
            path.display(),
            item.command()
        ),
        "'loginctl enable-linger' makes it start at boot, before you log in".to_string(),
    ];
    if state == DaemonState::Stopped {
        run_checked(runner, "systemctl", &["--user", "start", UNIT])?;
    } else {
        lines.push(SERVING_UNCHANGED.to_string());
    }
    Ok(Installed {
        lines,
        start_daemon: false,
    })
}

/// Disables the unit without `--now`, so a daemon it started keeps its
/// runs going.
pub(super) fn uninstall(runner: &mut dyn Runner, home: &Path) -> Result<Vec<String>> {
    let path = unit_path(home);
    if !path.exists() {
        return Ok(vec![not_installed(format!("'{}'", path.display()))]);
    }
    run_checked(runner, "systemctl", &["--user", "disable", UNIT])?;
    remove_item_file(&path)?;
    run_checked(runner, "systemctl", &["--user", "daemon-reload"])?;
    Ok(vec![format!(
        "Removed the systemd user unit '{}'",
        path.display()
    )])
}

fn require_user_manager(runner: &mut dyn Runner) -> Result<()> {
    let reason = match runner.run("systemctl", &["--user", "show-environment"]) {
        Ok(output) if output.success() => return Ok(()),
        Ok(output) => output.failure(),
        Err(err) => err.to_string(),
    };
    bail!(
        "No systemd user manager answered 'systemctl --user show-environment' ({reason}), so \
         the runs daemon cannot start at login here. {MANUAL_START}"
    )
}

/// No `Restart=`: a second daemon exits non-zero while one serves, so a
/// restart policy would loop.
fn unit(item: &LoginItem) -> String {
    let environment = match &item.cache_dir {
        Some(dir) => format!(
            "Environment={}\n",
            quoted(&format!("{}={dir}", get_env_name("cache_dir")), false)
        ),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
         Description=Coyote runs daemon\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart={} {DAEMON_FLAG}\n\
         {environment}\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        quoted(&item.exe, true)
    )
}

/// `value` in double quotes for a unit file: `\` and `"` escaped and `%`
/// doubled so it is not read as a specifier. ExecStart also expands `$`, so
/// with `dollar` that is doubled too.
fn quoted(value: &str, dollar: bool) -> String {
    let mut quoted = String::from('"');
    for c in value.chars() {
        match c {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            '$' if dollar => quoted.push_str("$$"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::super::test_runner::FakeRunner;
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::fs;

    fn item(home: &Path, exe: &str, cache_dir: Option<&str>) -> LoginItem {
        LoginItem {
            exe: exe.to_string(),
            cache_dir: cache_dir.map(str::to_string),
            home: home.to_path_buf(),
        }
    }

    #[test]
    fn the_unit_quotes_the_path_and_escapes_specifiers_and_variables() {
        let unit = unit(&item(
            Path::new("/home/ada"),
            "/home/ada/My Apps/100%/$bin/co\"yote",
            None,
        ));

        assert_eq!(
            unit,
            "[Unit]\n\
             Description=Coyote runs daemon\n\
             \n\
             [Service]\n\
             Type=exec\n\
             ExecStart=\"/home/ada/My Apps/100%%/$$bin/co\\\"yote\" --runs-daemon\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        );
        assert!(!unit.contains("Restart="));
    }

    #[test]
    fn the_unit_carries_the_cache_dir_set_at_install_time() {
        let unit = unit(&item(
            Path::new("/home/ada"),
            "/usr/bin/coyote",
            Some("/home/ada/50%/$cache"),
        ));

        assert!(
            unit.contains(
                "ExecStart=\"/usr/bin/coyote\" --runs-daemon\nEnvironment=\"COYOTE_CACHE_DIR=/home/ada/50%%/$cache\"\n\n[Install]"
            ),
            "{unit}"
        );
    }

    #[test]
    fn install_writes_reloads_enables_and_starts_when_no_daemon_serves() {
        let home = TempDir::new("systemd-install");
        let mut runner = FakeRunner::succeeding();
        let item = item(&home.path, "/usr/bin/coyote", None);

        let installed = install(&mut runner, &item, DaemonState::Stopped).unwrap();

        let path = home.path.join(".config/systemd/user/coyote-runs.service");
        assert_eq!(fs::read_to_string(&path).unwrap(), unit(&item));
        assert_eq!(
            runner.calls,
            [
                "systemctl --user show-environment",
                "systemctl --user daemon-reload",
                "systemctl --user enable coyote-runs.service",
                "systemctl --user start coyote-runs.service",
            ]
        );
        assert!(!installed.start_daemon);
        assert!(
            installed.lines[0].contains("at login"),
            "{:?}",
            installed.lines
        );
        assert!(
            installed.lines[1].contains("loginctl enable-linger"),
            "{:?}",
            installed.lines
        );
    }

    #[test]
    fn install_does_not_start_a_second_daemon() {
        for state in [DaemonState::Idle, DaemonState::Busy] {
            let home = TempDir::new("systemd-install-serving");
            let mut runner = FakeRunner::succeeding();

            let installed = install(
                &mut runner,
                &item(&home.path, "/usr/bin/coyote", None),
                state,
            )
            .unwrap();

            assert_eq!(
                runner.calls,
                [
                    "systemctl --user show-environment",
                    "systemctl --user daemon-reload",
                    "systemctl --user enable coyote-runs.service",
                ],
                "{state:?}"
            );
            assert_eq!(installed.lines[2], SERVING_UNCHANGED, "{state:?}");
        }
    }

    #[test]
    fn install_is_refused_and_writes_nothing_when_no_user_manager_answers() {
        let home = TempDir::new("systemd-no-manager");
        let mut runner = FakeRunner::new(|_| (1, ""));

        let error = install(
            &mut runner,
            &item(&home.path, "/usr/bin/coyote", None),
            DaemonState::Stopped,
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("systemctl --user show-environment"),
            "{error}"
        );
        assert!(error.contains("'coyote --runs-daemon'"), "{error}");
        assert_eq!(runner.calls, ["systemctl --user show-environment"]);
        assert_eq!(fs::read_dir(&home.path).unwrap().count(), 0);
    }

    #[test]
    fn uninstall_disables_without_stopping_and_removes_the_unit() {
        let home = TempDir::new("systemd-uninstall");
        let mut runner = FakeRunner::succeeding();
        install(
            &mut runner,
            &item(&home.path, "/usr/bin/coyote", None),
            DaemonState::Busy,
        )
        .unwrap();
        runner.calls.clear();

        let lines = uninstall(&mut runner, &home.path).unwrap();

        assert_eq!(
            runner.calls,
            [
                "systemctl --user disable coyote-runs.service",
                "systemctl --user daemon-reload",
            ]
        );
        assert!(!unit_path(&home.path).exists());
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    fn uninstall_with_nothing_installed_is_a_one_line_note() {
        let home = TempDir::new("systemd-uninstall-none");
        let mut runner = FakeRunner::succeeding();

        let lines = uninstall(&mut runner, &home.path).unwrap();

        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("No runs daemon login item"),
            "{lines:?}"
        );
        assert!(runner.calls.is_empty());
    }
}
