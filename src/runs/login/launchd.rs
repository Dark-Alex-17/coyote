//! The macOS item: a launchd agent in `~/Library/LaunchAgents`.

use super::{
    DAEMON_FLAG, DaemonState, Installed, LoginItem, Runner, not_installed, remove_item_file,
    run_checked, utf8, write_item_file,
};
use crate::utils::get_env_name;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const LABEL: &str = "com.coyote.runs";
/// A booted-out agent can take a moment to unload, and bootstrapping while
/// it is still loaded fails.
const UNLOAD_POLLS: usize = 50;
const UNLOAD_POLL: Duration = Duration::from_millis(100);

fn plist_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// Writes the agent and loads it, which starts the daemon. An agent already
/// loaded is reloaded unless the daemon has active runs: booting it out
/// would stop a daemon it started.
pub(super) fn install(
    runner: &mut dyn Runner,
    item: &LoginItem,
    state: DaemonState,
) -> Result<Installed> {
    let domain = gui_domain(runner)?;
    let service = format!("{domain}/{LABEL}");
    let path = plist_path(&item.home);
    write_item_file(&path, &plist(item))?;
    let mut lines = vec![format!(
        "Installed the launchd agent '{}', which starts the runs daemon at login: {}",
        path.display(),
        item.command()
    )];
    if state == DaemonState::Busy && loaded(runner, &service)? {
        lines.push(
            "The runs daemon has active runs, so the loaded agent is left as it is; launchd \
             reads the new file at the next login"
                .to_string(),
        );
    } else {
        boot_out(runner, &service)?;
        run_checked(runner, "launchctl", &["bootstrap", &domain, utf8(&path)?])?;
    }
    Ok(Installed {
        lines,
        start_daemon: false,
    })
}

pub(super) fn uninstall(
    runner: &mut dyn Runner,
    home: &Path,
    state: DaemonState,
) -> Result<Vec<String>> {
    let path = plist_path(home);
    if !path.exists() {
        return Ok(vec![not_installed(format!("'{}'", path.display()))]);
    }
    let mut lines = vec![format!("Removed the launchd agent '{}'", path.display())];
    if state == DaemonState::Busy {
        lines.push(
            "The runs daemon has active runs, so it keeps serving; launchd unloads the agent \
             at logout"
                .to_string(),
        );
    } else {
        let service = format!("{}/{LABEL}", gui_domain(runner)?);
        boot_out(runner, &service)?;
    }
    remove_item_file(&path)?;
    Ok(lines)
}

fn gui_domain(runner: &mut dyn Runner) -> Result<String> {
    let output = run_checked(runner, "id", &["-u"])?;
    let uid: u32 =
        output.stdout.trim().parse().with_context(|| {
            format!("'id -u' printed '{}', not a user id", output.stdout.trim())
        })?;
    Ok(format!("gui/{uid}"))
}

fn loaded(runner: &mut dyn Runner, service: &str) -> Result<bool> {
    let output = runner
        .run("launchctl", &["print", service])
        .context("Failed to run 'launchctl print'")?;
    Ok(output.success())
}

/// Unloads the agent and waits until launchd lets it go. bootout fails when
/// the agent is not loaded, or answers before it has exited, so the wait is
/// the real check.
fn boot_out(runner: &mut dyn Runner, service: &str) -> Result<()> {
    let _ = runner.run("launchctl", &["bootout", service]);
    for _ in 0..UNLOAD_POLLS {
        if !loaded(runner, service)? {
            return Ok(());
        }
        thread::sleep(UNLOAD_POLL);
    }
    bail!("launchd still has '{service}' loaded after 'launchctl bootout'")
}

/// `KeepAlive` is off: a second daemon exits non-zero while one serves, so
/// launchd would restart it in a loop.
fn plist(item: &LoginItem) -> String {
    let environment = match &item.cache_dir {
        Some(dir) => format!(
            "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>{}</key>\n\t\t<string>{}</string>\n\t</dict>\n",
            get_env_name("cache_dir"),
            xml_escaped(dir)
        ),
        None => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>{DAEMON_FLAG}</string>
	</array>
{environment}	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<false/>
	<key>ProcessType</key>
	<string>Background</string>
</dict>
</plist>
"#,
        exe = xml_escaped(&item.exe)
    )
}

fn xml_escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::super::test_runner::FakeRunner;
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::fs;

    fn item(home: &Path, cache_dir: Option<&str>) -> LoginItem {
        LoginItem {
            exe: "/opt/homebrew/bin/coyote".to_string(),
            cache_dir: cache_dir.map(str::to_string),
            home: home.to_path_buf(),
        }
    }

    /// `id -u` prints 501 and the agent is not loaded.
    fn not_loaded(call: &str) -> (i32, &'static str) {
        match call {
            "id -u" => (0, "501\n"),
            "launchctl bootout gui/501/com.coyote.runs" => (113, ""),
            "launchctl print gui/501/com.coyote.runs" => (113, ""),
            _ => (0, ""),
        }
    }

    /// `id -u` prints 501 and the agent is loaded.
    fn loaded_agent(call: &str) -> (i32, &'static str) {
        match call {
            "id -u" => (0, "501\n"),
            _ => (0, ""),
        }
    }

    #[test]
    fn the_plist_runs_the_daemon_by_absolute_path_once_at_load() {
        let home = Path::new("/Users/ada");

        let plist = plist(&item(home, None));

        assert!(plist.contains(
            "\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/opt/homebrew/bin/coyote</string>\n\t\t<string>--runs-daemon</string>\n\t</array>\n"
        ), "{plist}");
        assert!(plist.contains("<key>Label</key>\n\t<string>com.coyote.runs</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(plist.contains("<key>ProcessType</key>\n\t<string>Background</string>"));
        assert!(!plist.contains("EnvironmentVariables"), "{plist}");
        assert!(!plist.contains('~'), "{plist}");
        assert!(!plist.contains("$HOME"), "{plist}");
    }

    #[test]
    fn the_plist_carries_the_cache_dir_set_at_install_time() {
        let plist = plist(&item(
            Path::new("/Users/ada"),
            Some("/Users/ada/q&a <cache>"),
        ));

        assert!(
            plist.contains(
                "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>COYOTE_CACHE_DIR</key>\n\t\t<string>/Users/ada/q&amp;a &lt;cache&gt;</string>\n\t</dict>\n\t<key>RunAtLoad</key>"
            ),
            "{plist}"
        );
    }

    #[test]
    fn install_writes_the_agent_world_readable_and_boots_it_out_before_bootstrapping() {
        let home = TempDir::new("launchd-install");
        let mut runner = FakeRunner::new(not_loaded);

        let installed =
            install(&mut runner, &item(&home.path, None), DaemonState::Stopped).unwrap();

        let path = home
            .path
            .join("Library")
            .join("LaunchAgents")
            .join("com.coyote.runs.plist");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            plist(&item(&home.path, None))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
        }
        assert_eq!(
            runner.calls,
            [
                "id -u".to_string(),
                "launchctl bootout gui/501/com.coyote.runs".to_string(),
                "launchctl print gui/501/com.coyote.runs".to_string(),
                format!("launchctl bootstrap gui/501 {}", path.display()),
            ]
        );
        assert!(!installed.start_daemon);
        assert!(
            installed.lines[0].contains("/opt/homebrew/bin/coyote --runs-daemon"),
            "{:?}",
            installed.lines
        );
    }

    #[test]
    fn a_second_install_rewrites_the_agent_and_reloads_it() {
        let home = TempDir::new("launchd-reinstall");
        let mut runner = FakeRunner::new(not_loaded);
        install(&mut runner, &item(&home.path, None), DaemonState::Stopped).unwrap();
        runner.calls.clear();

        install(
            &mut runner,
            &item(&home.path, Some("/tmp/cache")),
            DaemonState::Idle,
        )
        .unwrap();

        let path = plist_path(&home.path);
        assert!(fs::read_to_string(&path).unwrap().contains("/tmp/cache"));
        assert_eq!(runner.calls.len(), 4, "{:?}", runner.calls);
        assert_eq!(
            runner.calls[3],
            format!("launchctl bootstrap gui/501 {}", path.display())
        );
    }

    #[test]
    fn a_failed_bootstrap_fails_the_install() {
        let home = TempDir::new("launchd-bootstrap-fails");
        let mut runner = FakeRunner::new(|call| match call {
            "id -u" => (0, "501"),
            call if call.starts_with("launchctl bootstrap") => (5, ""),
            call if call.starts_with("launchctl print") => (113, ""),
            _ => (0, ""),
        });

        let error = install(&mut runner, &item(&home.path, None), DaemonState::Stopped)
            .unwrap_err()
            .to_string();

        assert!(error.contains("launchctl bootstrap gui/501"), "{error}");
        assert!(error.contains("exit code 5"), "{error}");
    }

    #[test]
    fn install_leaves_a_loaded_agent_alone_while_runs_are_active() {
        let home = TempDir::new("launchd-install-busy");
        let mut runner = FakeRunner::new(loaded_agent);

        let installed = install(&mut runner, &item(&home.path, None), DaemonState::Busy).unwrap();

        assert_eq!(
            runner.calls,
            ["id -u", "launchctl print gui/501/com.coyote.runs"]
        );
        assert!(
            installed.lines[1].contains("next login"),
            "{:?}",
            installed.lines
        );
        assert!(plist_path(&home.path).exists());
    }

    #[test]
    fn uninstall_skips_bootout_while_runs_are_active() {
        let home = TempDir::new("launchd-uninstall-busy");
        let mut runner = FakeRunner::new(loaded_agent);
        install(&mut runner, &item(&home.path, None), DaemonState::Busy).unwrap();
        runner.calls.clear();

        let lines = uninstall(&mut runner, &home.path, DaemonState::Busy).unwrap();

        assert!(runner.calls.is_empty(), "{:?}", runner.calls);
        assert!(
            lines[1].contains("unloads the agent at logout"),
            "{lines:?}"
        );
        assert!(!plist_path(&home.path).exists());
    }

    #[test]
    fn uninstall_boots_out_an_idle_agent_and_removes_it() {
        let home = TempDir::new("launchd-uninstall");
        let mut runner = FakeRunner::new(not_loaded);
        install(&mut runner, &item(&home.path, None), DaemonState::Stopped).unwrap();
        runner.calls.clear();

        let lines = uninstall(&mut runner, &home.path, DaemonState::Idle).unwrap();

        assert_eq!(
            runner.calls,
            [
                "id -u",
                "launchctl bootout gui/501/com.coyote.runs",
                "launchctl print gui/501/com.coyote.runs",
            ]
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!plist_path(&home.path).exists());
    }

    #[test]
    fn uninstall_with_nothing_installed_is_a_one_line_note() {
        let home = TempDir::new("launchd-uninstall-none");
        let mut runner = FakeRunner::succeeding();

        let lines = uninstall(&mut runner, &home.path, DaemonState::Stopped).unwrap();

        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("No runs daemon login item"),
            "{lines:?}"
        );
        assert!(runner.calls.is_empty());
    }
}
