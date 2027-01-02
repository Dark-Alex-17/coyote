//! Static checks for the mesh relay setup scripts (`scripts/mesh-relay.sh`,
//! `scripts/mesh-relay.ps1`), the installer hooks that hand off to them, and the
//! Docker image's rnsd bundle (`Dockerfile`, `scripts/docker-entrypoint.sh`,
//! `scripts/reticulum.config.tmpl`, `scripts/image-smoke.sh`), plus the third-party
//! license texts NOTICE points at and the documents that name the mesh transport
//! dependency, which must agree with `Cargo.toml`.
//!
//! The scripts write a Reticulum config once and never overwrite it, so a wrong
//! first write is permanent for that host; these tests hold the tokens that make
//! the written config and the service environment work: the rns version the
//! interop harness is verified against (read from the root Dockerfile rather
//! than duplicated here), the `[logging]` section without
//! which `rnsd -v` is ignored, the unbuffered-stdout environment every service
//! log sink needs, and the shell/PowerShell strict-mode scaffolding.
//!
//! The docs-media recorder's mesh mode and its peer driver run for real, with
//! stub tools on PATH in place of vhs and rnsd and a fake REPL in place of
//! Coyote.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fancy_regex::Regex;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn scripts_dir() -> PathBuf {
    repo_root().join("scripts")
}

fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

const RELAY_SCRIPTS: [&str; 2] = ["mesh-relay.sh", "mesh-relay.ps1"];
const INSTALLERS: [&str; 2] = ["install_coyote.sh", "install_coyote.ps1"];
const IMAGE_SCRIPTS: [&str; 3] = [
    "docker-entrypoint.sh",
    "image-smoke.sh",
    "reticulum.config.tmpl",
];
const RECORD_DEMO_SCRIPTS: [&str; 6] = [
    "record.sh",
    "leak_scan.sh",
    "mesh_peer.py",
    "mock_llm.py",
    "alt_keys.py",
    "notes_mcp.py",
];

/// The value of `ARG RNS_VERSION=` in the root Dockerfile, the single place the
/// interop-verified rns version is declared.
fn dockerfile_rns_version() -> String {
    let path = repo_root().join("Dockerfile");
    let dockerfile = read(&path);
    dockerfile
        .lines()
        .find_map(|line| line.strip_prefix("ARG RNS_VERSION="))
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|| panic!("{} has no `ARG RNS_VERSION=` line", path.display()))
}

#[test]
fn relay_scripts_default_to_the_dockerfile_rns_version() {
    let version = dockerfile_rns_version();
    let spec = format!("rns=={version}");
    let version_literal = Regex::new(r"\d+\.\d+\.\d+").unwrap();
    let assignments = [
        ("mesh-relay.sh", format!("DEFAULT_RNS_SPEC=\"{spec}\"")),
        ("mesh-relay.ps1", format!("$DefaultRnsSpec = '{spec}'")),
    ];
    assert_eq!(assignments.each_ref().map(|(name, _)| *name), RELAY_SCRIPTS);
    for (name, assignment) in assignments {
        let script = read(scripts_dir().join(name));
        assert!(
            script.contains(&spec),
            "{name} must install `{spec}`: the root Dockerfile says `ARG RNS_VERSION={version}` and that is the version the interop harness verified; bump both together"
        );
        let assigned = script.lines().filter(|line| *line == assignment).count();
        assert_eq!(
            assigned, 1,
            "{name} must assign its default rns version once, on the line `{assignment}`"
        );
        for (line_no, line) in script.lines().enumerate() {
            for found in version_literal.find_iter(line) {
                let found = found.unwrap().as_str();
                let is_the_spec = line == assignment && found == version;
                let is_loopback = found == "127.0.0" && line.contains("127.0.0.1");
                let is_any_address = found == "0.0.0" && line.contains("0.0.0.0");
                assert!(
                    is_the_spec || is_loopback || is_any_address,
                    "{name}:{} carries the version literal {found:?} outside the `{spec}` constant; a bump would leave it stale: {line}",
                    line_no + 1
                );
            }
        }
    }
}

/// `.mesh setup` names the rns version the bundled relay script installs, and the README's
/// steps by hand install it too: both must be the Dockerfile's version.
#[test]
fn the_setup_pin_and_the_readme_steps_install_the_dockerfile_rns_version() {
    let spec = format!("rns=={}", dockerfile_rns_version());
    let constant = format!("pub(crate) const RNS_SPEC: &str = \"{spec}\";");
    let source = read(
        repo_root()
            .join("src")
            .join("mesh")
            .join("service_install.rs"),
    );
    assert_eq!(
        source.lines().filter(|line| *line == constant).count(),
        1,
        "src/mesh/service_install.rs must declare `{constant}` once; bump it with the root Dockerfile"
    );
    let readme = read(repo_root().join("README.md"));
    assert!(
        readme.contains(&spec),
        "README.md must name `{spec}` in its steps by hand"
    );
    let pinned = Regex::new(r"rns==[0-9][0-9A-Za-z.]*").unwrap();
    for found in pinned.find_iter(&readme) {
        let found = found.unwrap().as_str().trim_end_matches('.');
        assert_eq!(
            found, spec,
            "README.md names `{found}`, but the root Dockerfile installs `{spec}`"
        );
    }
}

/// The Scheduled Task half of the Windows script: a logon-triggered, interactive,
/// hidden, never-time-limited task that runs the `rnsd.cmd` shim, looked up before it
/// is registered and started only when it is not already running. No CI runner has
/// an interactive logon, so these tokens are the only check that runs against the real cmdlets.
#[test]
fn the_windows_script_carries_the_scheduled_task_and_readiness_contract() {
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    for (token, why) in [
        (
            "New-ScheduledTaskTrigger -AtLogOn",
            "the task must start at logon",
        ),
        (
            "-LogonType Interactive",
            "an interactive logon type keeps the task in the user's session",
        ),
        ("-Hidden", "the task window must stay hidden"),
        (
            "ExecutionTimeLimit",
            "a daemon must never be killed by the default 72 h time limit",
        ),
        (
            "Get-ScheduledTask",
            "the task must be looked up before it is registered",
        ),
        ("Register-ScheduledTask", "the task must be registered"),
        (
            "Start-ScheduledTask",
            "the task must be started when it is not running",
        ),
        ("'Running'", "an already running task must not be restarted"),
        (
            "$existing.Actions",
            "a registered task's definition is compared with the one this run would write",
        ),
        (
            "    Set-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Principal $principal -Settings $settings | Out-Null",
            "a changed definition is stored in full with an executed Set-ScheduledTask, not only described",
        ),
        (
            "function Get-CurrentUserName",
            "the WindowsIdentity lookup sits behind a function so the task harness can stand in for it off-Windows",
        ),
        (
            "rnsd.cmd",
            "the shim is a .cmd because symlinks need developer mode",
        ),
        (
            "System.Net.Sockets.TcpClient",
            "the readiness probe must be the TcpClient, not Test-NetConnection",
        ),
        (
            "$env:LOCALAPPDATA",
            "the task log must live under %LOCALAPPDATA%",
        ),
        (
            "$ErrorActionPreference = 'Stop'",
            "every native failure must stop the script",
        ),
        ("Set-StrictMode -Version Latest", "strict mode"),
        (
            "set `\"PYTHONPATH=$script:GuardDir`\" && ",
            "the task's cmd.exe line must put the guard dir on PYTHONPATH before it runs rnsd",
        ),
        (
            "[IO.File]::ReadAllText($script:GuardFile) -ceq $guard",
            "the guard file is compared with the text this run would write",
        ),
        (
            "Write-TextFile -Path $script:GuardFile -Text $guard",
            "a guard that differs is written atomically",
        ),
        (
            "if ($script:GuardDir -match '[;\"%&]') {",
            "a guard dir that PYTHONPATH or the cmd.exe line cannot carry is refused",
        ),
    ] {
        assert!(ps1.contains(token), "mesh-relay.ps1 lacks {token:?}: {why}");
    }
    assert!(
        ps1.matches("Note: the service definition changed; apply it with:")
            .count()
            == 2,
        "mesh-relay.ps1 must print the changed-definition Note on both the dry run and the real run"
    );
    let shape = ps1
        .split("function Get-TaskShape")
        .nth(1)
        .and_then(|rest| rest.split("\nfunction ").next())
        .expect("mesh-relay.ps1 defines Get-TaskShape");
    for token in ["CimClassName", "LogonType", "Hidden", "ExecutionTimeLimit"] {
        assert!(
            shape.contains(token),
            "Get-TaskShape must compare {token}: a registered task is matched on its whole shape, not only the action arguments"
        );
    }
    let relay_branch = ps1
        .split("    if ($script:RelayAdded) {")
        .nth(1)
        .and_then(|rest| rest.split("} elseif ($changed) {").next())
        .expect("mesh-relay.ps1 restarts a running task after adding the [[Team Relay]] stanza");
    assert!(
        relay_branch.contains("Stop-ScheduledTask -TaskName $TaskName"),
        "the [[Team Relay]] restart branch was not found: {relay_branch}"
    );
    // Stopping the task ends only its cmd.exe: the rnsd and python it started keep the
    // old config, so the restart ends their whole tree before starting the task again.
    let stop = relay_branch
        .find("Stop-ScheduledTask -TaskName $TaskName")
        .unwrap();
    let tree = relay_branch.find("Invoke-RnsdTreeKill").unwrap_or_else(|| {
        panic!("the [[Team Relay]] restart never ends rnsd's process tree: {relay_branch}")
    });
    let start = relay_branch
        .find("Start-ScheduledTask -TaskName $TaskName")
        .expect("the restart starts the task again");
    assert!(
        stop < tree && tree < start,
        "the process tree is ended between the stop and the start: {relay_branch}"
    );
    // Every Start-ScheduledTask the script runs itself comes after the tree kill: a task
    // that is not running may still have left its rnsd running with the old config.
    let service = ps1
        .split("function Install-Service {")
        .nth(1)
        .and_then(|rest| rest.split("\nfunction ").next())
        .expect("mesh-relay.ps1 defines Install-Service");
    let starts: Vec<usize> = service
        .match_indices("    Start-ScheduledTask -TaskName $TaskName")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(
        starts.len(),
        2,
        "Install-Service starts the task in two places: {service}"
    );
    let mut from = 0;
    for start in starts {
        assert!(
            service[from..start].contains("Invoke-RnsdTreeKill"),
            "a Start-ScheduledTask in Install-Service is not preceded by the tree kill: {service}"
        );
        from = start + 1;
    }
    assert!(
        ps1.contains("$dir = $script:RnsDir.Replace(\"'\", \"''\")"),
        "the printed restart doubles a ' in the config dir for its single-quoted literal"
    );
    let restart = ps1
        .split("function Get-RestartCommand {")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("mesh-relay.ps1 defines Get-RestartCommand");
    for needle in [
        "Stop-ScheduledTask -TaskName '$TaskName'",
        "taskkill.exe /PID `$_.ProcessId /T /F",
        "-and `$_.ProcessId -ne `$PID",
        "Start-ScheduledTask -TaskName '$TaskName'",
    ] {
        assert!(
            restart.contains(needle),
            "the printed restart must end rnsd's process tree, not only stop the task: lacks {needle:?}"
        );
    }
    assert!(
        !ps1.contains("apply it with: Stop-ScheduledTask"),
        "the changed-definition note prints Get-RestartCommand, which ends the process tree"
    );
    let outside_relay_branch = ps1.replacen(relay_branch, "", 1);
    let stop_lines: Vec<&str> = outside_relay_branch
        .lines()
        .filter(|line| line.contains("Stop-ScheduledTask"))
        .collect();
    assert!(
        !stop_lines.is_empty()
            && stop_lines.iter().all(|line| {
                line.contains("Note:")
                    || line.contains("Would run:")
                    || line.trim_start().starts_with("return \"Stop-ScheduledTask")
            }),
        "Stop-ScheduledTask is advice only outside the [[Team Relay]] restart; a running task is otherwise never restarted by the script: {stop_lines:?}"
    );
    assert!(
        !ps1.contains("Test-NetConnection"),
        "Test-NetConnection takes seconds per probe and is absent from pwsh on other OSes"
    );
    for pattern in [" ?? ", "??="] {
        assert!(
            !ps1.contains(pattern),
            "mesh-relay.ps1 uses {pattern:?}, which Windows PowerShell 5.1 cannot parse"
        );
    }
    let installer = read(scripts_dir().join("install_coyote.ps1"));
    for (token, why) in [
        (
            "[Environment]::UserInteractive",
            "the prompt needs an interactive session",
        ),
        (
            "-not [Console]::IsInputRedirected -and -not [Console]::IsOutputRedirected",
            "a piped installer must never read a script line as its answer (the bash twin tests -t 0 and -t 1)",
        ),
        ("-not $env:CI", "CI runners are never prompted"),
    ] {
        assert!(
            installer.contains(token),
            "install_coyote.ps1 mesh prompt gate lacks {token:?}: {why}"
        );
    }
    assert!(
        installer.contains("https://raw.githubusercontent.com/$Repo/refs/heads/main/scripts"),
        "a piped installer must fetch the relay script from the README's ref"
    );
    // Only an explicit -WithMesh failure is exit 3; the prompt path records its failure
    // in $script:MeshRc too, so the exit must key on a value set in the -WithMesh branch alone.
    assert_eq!(
        installer.matches("exit 3").count(),
        1,
        "install_coyote.ps1 has one exit 3"
    );
    assert!(
        installer.contains("if ($script:MeshExplicitRc -ne 0) { exit 3 }"),
        "exit 3 must key on the explicit-flag result, not the shared $script:MeshRc"
    );
    assert_eq!(
        installer
            .matches("$script:MeshExplicitRc = $script:MeshRc")
            .count(),
        1,
        "the explicit-flag result is captured once, inside the -WithMesh branch"
    );
}

/// The install ladder of the Windows script: present, then uv, then pipx, then `py -3`,
/// then `python`, each python probed against the 3.9 floor, exit 2 when every rung is
/// missing; and the venv lands under COYOTE_CONFIG_DIR, else XDG_CONFIG_HOME, else
/// %APPDATA%\coyote. CI strips uv and pipx to reach `py -3`; the `python` rung and the
/// exit 2 behind it are held here by position.
#[test]
fn the_windows_script_tries_py_3_before_python_enforces_the_3_9_floor_and_falls_back_to_appdata() {
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    let index_of = |token: &str, why: &str| {
        ps1.find(token)
            .unwrap_or_else(|| panic!("mesh-relay.ps1 lacks {token:?}: {why}"))
    };

    let uv = index_of(
        "Get-Command uv -CommandType Application",
        "uv is the first install rung after an existing rnsd",
    );
    let pipx = index_of(
        "Get-Command pipx -CommandType Application",
        "pipx is the rung after uv",
    );
    let py = index_of(
        "Test-PythonOk -File 'py' -Prefix @('-3')",
        "the py launcher is asked for a Python 3 explicitly",
    );
    let python = index_of(
        "Test-PythonOk -File 'python' -Prefix @()",
        "a bare python on PATH is the last rung",
    );
    assert!(
        uv < pipx,
        "uv must be probed before pipx: the ladder is uv -> pipx -> py -3 -> python"
    );
    assert!(
        pipx < py,
        "pipx must be probed before `py -3`: a venv is the rung of last resort"
    );
    assert!(
        py < python,
        "`py -3` must be tried before `python`: on Windows `python` may be the Store alias or a Python 2"
    );

    assert!(
        ps1.contains("sys.exit(0 if sys.version_info >= (3, 9) else 1)"),
        "mesh-relay.ps1 must probe each python against the 3.9 floor before building the venv"
    );
    let failure = index_of(
        "no way to install the mesh service",
        "every missing rung must be reported as one failure",
    );
    let next_exit = ps1[failure..]
        .lines()
        .map(str::trim_start)
        .find(|line| line.starts_with("exit "))
        .expect("mesh-relay.ps1 exits after the `no way to install rnsd` failure");
    assert_eq!(
        next_exit, "exit 2",
        "the `no way to install rnsd` failure must be exit 2, the documented missing-prerequisite code"
    );

    let coyote_config_dir = index_of(
        "$env:COYOTE_CONFIG_DIR",
        "an explicit COYOTE_CONFIG_DIR must win",
    );
    let xdg = index_of(
        "Join-Path $env:XDG_CONFIG_HOME 'coyote'",
        "XDG_CONFIG_HOME is honoured when set, as the bash twin does",
    );
    let appdata = index_of(
        "Join-Path $env:APPDATA 'coyote'",
        "with neither variable the config dir is %APPDATA%\\coyote",
    );
    let venv = index_of(
        "Join-Path $coyoteConfig 'mesh\\rns-venv'",
        "the venv lives under the resolved config dir",
    );
    assert!(
        coyote_config_dir < xdg && xdg < appdata,
        "the config dir precedence must be COYOTE_CONFIG_DIR -> XDG_CONFIG_HOME -> APPDATA"
    );
    assert!(
        appdata < venv,
        "the venv path must be derived from the config dir after it is resolved"
    );
}

/// launchd has no `daemon-reload`: a loaded agent only picks up a rewritten plist after
/// `bootout` + `bootstrap`, and a `bootstrap` issued before launchd has finished unloading
/// the old agent fails with an I/O error. The script runs that sequence itself with a
/// bounded `launchctl print` poll in between, the systemd twin restarts the unit after its
/// `daemon-reload`, and the dry run announces each step; neither prints the pair as advice.
#[test]
fn the_bash_script_restarts_a_changed_service_itself() {
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    let body = |name: &str| -> &str {
        let start = sh
            .find(&format!("{name}() {{"))
            .unwrap_or_else(|| panic!("mesh-relay.sh defines {name}()"));
        let end = start + sh[start..].find("\n}\n").expect("function body ends");
        &sh[start..end]
    };
    assert!(
        !sh.contains("apply it with:"),
        "mesh-relay.sh must restart a changed service itself instead of printing the command as advice"
    );

    let darwin = body("service_darwin");
    let commands: Vec<&str> = darwin
        .lines()
        .map(str::trim_start)
        .filter(|line| {
            line.starts_with("launchctl bootout ")
                || line.starts_with("wait_launchd_unloaded")
                || line.starts_with("launchctl bootstrap ")
                || line.starts_with("if ! launchctl bootstrap ")
        })
        .collect();
    assert_eq!(
        commands,
        [
            "launchctl bootout \"gui/$(id -u)/$LAUNCHD_LABEL\" || true",
            "wait_launchd_unloaded",
            "if ! launchctl bootstrap \"gui/$(id -u)\" \"$LAUNCHD_PLIST\"; then",
            "launchctl bootstrap \"gui/$(id -u)\" \"$LAUNCHD_PLIST\"",
        ],
        "service_darwin's real run must boot the old agent out, wait for launchd to unload it, then bootstrap the new plist under a guard that exits 3 with the manual remedy; the bare bootstrap is the first install"
    );
    assert!(
        commands[0].ends_with(" || true"),
        "bootout runs under set -e and reports a slow unload as a non-zero status (36: Operation now in progress); it must not abort the script before wait_launchd_unloaded decides"
    );
    let guarded_bootstrap = darwin
        .find("if ! launchctl bootstrap ")
        .expect("service_darwin guards the post-unload bootstrap");
    for needle in [
        "err \"launchctl bootstrap failed and the mesh service agent is not loaded; run: launchctl bootstrap gui/$(id -u) \\\"$LAUNCHD_PLIST\\\"\"",
        "exit 3",
    ] {
        assert!(
            darwin[guarded_bootstrap..].contains(needle),
            "a bootstrap that fails after the unload must leave the operator a remedy and exit 3: missing {needle:?}"
        );
    }
    for needle in [
        "log \"Would run: launchctl bootout gui/$(id -u)/$LAUNCHD_LABEL\"",
        "log \"Would wait for launchd to unload $LAUNCHD_LABEL (up to $LAUNCHD_UNLOAD_SECS s)\"",
        "log \"Would run: launchctl bootstrap gui/$(id -u) \\\"$LAUNCHD_PLIST\\\"\"",
    ] {
        assert!(
            darwin.contains(needle),
            "service_darwin's dry run must announce {needle:?}"
        );
    }

    let poll = body("wait_launchd_unloaded");
    for needle in [
        "while launchd_loaded; do",
        "-ge \"$LAUNCHD_UNLOAD_STEPS\"",
        "sleep 0.25",
        "exit 3",
        "err \"launchd did not unload $LAUNCHD_LABEL within $LAUNCHD_UNLOAD_SECS s; run: launchctl bootout gui/$(id -u)/$LAUNCHD_LABEL, wait a moment, then launchctl bootstrap gui/$(id -u) \\\"$LAUNCHD_PLIST\\\"\"",
    ] {
        assert!(
            poll.contains(needle),
            "wait_launchd_unloaded must poll launchd_loaded with a bound and fail with exit 3: missing {needle:?}"
        );
    }
    assert!(
        body("launchd_loaded").contains("launchctl print \"gui/$(id -u)/$LAUNCHD_LABEL\""),
        "launchd_loaded is the `launchctl print` probe the poll relies on"
    );
    assert!(
        sh.contains("LAUNCHD_UNLOAD_SECS=5\n")
            && sh.contains("LAUNCHD_UNLOAD_STEPS=$((LAUNCHD_UNLOAD_SECS * 4))"),
        "the unload poll is derived from LAUNCHD_UNLOAD_SECS in 0.25 s steps, so the messages and the bound share one number"
    );
    let exit_codes: String = sh
        .lines()
        .skip_while(|line| !line.starts_with("# Exit codes:"))
        .map_while(|line| line.strip_prefix("# "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        exit_codes.contains("loaded for 5 s")
            && exit_codes
                .contains("or the new service failed to start after the old one was stopped"),
        "the documented exit-3 clause must still promise the 5 s LAUNCHD_UNLOAD_SECS encodes and cover a failed start after the stop: {exit_codes:?}"
    );

    let linux = body("service_linux");
    for (name, service, definition) in [
        (
            "service_linux",
            linux,
            "write_if_changed \"$SYSTEMD_UNIT\" \"$unit\"",
        ),
        (
            "service_darwin",
            darwin,
            "write_if_changed \"$LAUNCHD_PLIST\" \"$plist\"",
        ),
    ] {
        let guard = service
            .find("if write_if_changed \"$GUARD_FILE\" \"$guard\"; then\n    changed=1\n")
            .unwrap_or_else(|| panic!("{name} writes the guard and counts it as a change"));
        assert!(
            service.find(definition).is_some_and(|at| guard < at),
            "{name} must write the guard before the service definition, so the restart that follows loads it"
        );
    }
    let bare_restart = "systemctl --user restart \"$SERVICE_NAME\"";
    let restart = linux
        .find(bare_restart)
        .expect("service_linux restarts an active service whose unit changed");
    let reload = linux
        .find("\n  systemctl --user daemon-reload\n")
        .expect("service_linux reloads the daemon before looking at the service");
    assert!(
        reload < restart,
        "service_linux must daemon-reload before it restarts the service"
    );
    let guarded_restart = linux
        .find("if ! systemctl --user restart \"$SERVICE_NAME\"; then")
        .expect("service_linux guards the post-reload restart");
    for needle in [
        "err \"systemctl --user restart $SERVICE_NAME failed and the service may be stopped; check: systemctl --user status $SERVICE_NAME, then run: systemctl --user restart $SERVICE_NAME\"",
        "exit 3",
    ] {
        assert!(
            linux[guarded_restart..].contains(needle),
            "a restart that fails after the daemon-reload must leave the operator a remedy and exit 3: missing {needle:?}"
        );
    }
    assert!(
        !linux.lines().any(|line| line.trim() == bare_restart),
        "service_linux must not run the restart bare: under set -e a failure would exit with systemctl's status and no remedy"
    );
    assert!(
        linux.contains("log \"Restarting $SERVICE_NAME so $reason...\"")
            && linux.contains("reason=\"the new unit takes effect\"")
            && linux.contains("reason=\"the new $GUARD_FILE takes effect\"")
            && linux.contains(
                "log \"Would run: systemctl --user daemon-reload && systemctl --user restart $SERVICE_NAME\""
            ),
        "service_linux must announce the restart on the real run and the dry run"
    );
}

/// Both scripts write the config where rnsd itself looks, in Reticulum's order, pass
/// that directory to the daemon with `--config` in every service definition, and
/// upgrade an older rnsd through its installer unless told to keep it.
#[test]
fn relay_scripts_target_the_config_dir_rnsd_reads_and_compare_the_version() {
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));

    let unit = sh
        .split("systemd_unit_text() {")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("mesh-relay.sh defines systemd_unit_text");
    assert!(
        unit.contains("ExecStart=\"$RNSD\" --config \"$RNS_DIR\""),
        "the systemd unit must pass the chosen config dir, or the daemon may read another file than the script printed"
    );
    let plist = sh
        .split("launchd_plist_text() {")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("mesh-relay.sh defines launchd_plist_text");
    assert!(
        plist.contains("<string>--config</string>"),
        "the launchd ProgramArguments must pass --config"
    );
    assert!(
        unit.contains("Environment=PYTHONUNBUFFERED=1\nEnvironment=\"PYTHONPATH=$GUARD_DIR\"\n"),
        "the systemd unit must put the guard dir on rnsd's PYTHONPATH, or rnsd runs without the socket guard"
    );
    assert!(
        plist.contains("guard=\"$(xml_escape \"$GUARD_DIR\")\"")
            && plist.contains(
                "<string>1</string>\n    <key>PYTHONPATH</key>\n    <string>$guard</string>\n  </dict>"
            ),
        "the launchd EnvironmentVariables must put the XML-escaped guard dir on rnsd's PYTHONPATH"
    );
    let action = ps1
        .split("function Get-TaskActionArgument {")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("mesh-relay.ps1 defines Get-TaskActionArgument");
    assert!(
        action.contains("--config `\"$script:RnsDir`\""),
        "the Scheduled Task action must pass the chosen config dir"
    );

    for (name, script, keep, xdg) in [
        (
            "mesh-relay.sh",
            &sh,
            "--keep-rnsd",
            "$HOME/.config/reticulum",
        ),
        ("mesh-relay.ps1", &ps1, "-KeepRnsd", "'.config\\reticulum'"),
    ] {
        assert!(
            script.contains(keep),
            "{name} lacks the {keep} flag that keeps an older rnsd"
        );
        assert!(
            script.contains("--force"),
            "{name} must upgrade an older rnsd with the installer's --force"
        );
        assert!(
            script.contains(xdg),
            "{name} must consider {xdg}, which rnsd reads before ~/.reticulum when it holds a config"
        );
    }
    assert!(
        sh.lines().any(|line| {
            line.trim_start().starts_with('#') && line.contains("COYOTE_MESH_ETC_RETICULUM")
        }),
        "mesh-relay.sh must document the COYOTE_MESH_ETC_RETICULUM override in a comment"
    );
    assert!(
        sh.contains("/etc/reticulum"),
        "mesh-relay.sh must check /etc/reticulum first, as Reticulum does"
    );
}

/// macOS ships bash 3.2 and the README one-liners land there; the two bash scripts
/// must avoid every construct bash 4 added, and the `$(cat <<EOF ...)` shape whose
/// heredoc bash 3.2 mis-scans when the prose holds an apostrophe.
#[test]
fn the_bash_scripts_stay_within_bash_3_2() {
    let quoted_replacement = Regex::new(r#"\$\{[^}]*//[^}]*/""#).unwrap();
    for name in ["mesh-relay.sh", "install_coyote.sh"] {
        let script = read(scripts_dir().join(name));
        for (line_no, line) in script.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for (needle, construct, haystack) in [
                ("mapfile", "mapfile (bash 4.0)"),
                ("readarray", "readarray (bash 4.0)"),
                ("declare -A", "associative arrays (bash 4.0)"),
                ("|&", "|& pipe (bash 4.0)"),
                (";;&", ";;& case fall-through (bash 4.0)"),
                ("[[ -v", "[[ -v (bash 4.2)"),
                ("&>>", "&>> redirection (bash 4.0)"),
                ("local -n", "local -n namerefs (bash 4.3)"),
                ("declare -n", "declare -n namerefs (bash 4.3)"),
                ("coproc", "coproc (bash 4.0)"),
                ("EPOCHSECONDS", "EPOCHSECONDS (bash 5.0)"),
                ("EPOCHREALTIME", "EPOCHREALTIME (bash 5.0)"),
                ("@Q}", "${var@Q} parameter transformation (bash 4.4)"),
                (";&", ";& case fall-through (bash 4.0)"),
                (
                    "$(cat <<",
                    "$(cat <<EOF ...) with a heredoc (bash 3.2 mis-scans apostrophes inside it)",
                ),
            ]
            .map(|(needle, construct)| {
                // `;;&` is reported on its own; the `;&` needle must not fire on it too.
                let haystack = if needle == ";&" {
                    line.replace(";;&", "")
                } else {
                    line.to_string()
                };
                (needle, construct, haystack)
            }) {
                assert!(
                    !haystack.contains(needle),
                    "{name}:{} uses {construct}: {line}",
                    line_no + 1
                );
            }
            for case_mod in [",,}", "^^}", ",}", "^}"] {
                let uses_case_mod = line.match_indices("${").any(|(start, _)| {
                    line[start..].contains(case_mod)
                        && !line[start..line[start..].find(case_mod).unwrap() + start].contains('}')
                });
                assert!(
                    !uses_case_mod,
                    "{name}:{} uses ${{var{case_mod} case modification (bash 4.0): {line}",
                    line_no + 1
                );
            }
            assert!(
                !quoted_replacement.is_match(line).unwrap(),
                "{name}:{} quotes the replacement of a pattern substitution; bash 3.2 keeps those quotes literally in the result: {line}",
                line_no + 1
            );
        }
        assert!(
            script.contains("set -euo pipefail"),
            "{name} must fail fast under set -euo pipefail"
        );
        assert!(
            !script.contains("sudo "),
            "{name} must never escalate: everything it writes belongs to the user"
        );
    }
}

/// The two relay scripts write the same config body and print the same firewall
/// sentence, so a Linux and a Windows host end up with daemons that behave alike.
#[test]
fn relay_scripts_are_config_twins() {
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    for (name, script) in [("mesh-relay.sh", &sh), ("mesh-relay.ps1", &ps1)] {
        // Both scripts emit the same stanzas and settings.
        for needle in [
            "enable_transport = True",
            "forwards traffic for any other Reticulum peer it hears on its interfaces",
            "[[Coyote Local]]",
            "type = AutoInterface",
            "[[Coyote Sessions]]",
            "type = TCPServerInterface",
            "listen_ip = 127.0.0.1",
            "listen_port = 4242",
            "[[Team Relay]]",
            "type = TCPClientInterface",
        ] {
            assert!(
                script.contains(needle),
                "{name} config text lacks {needle:?}"
            );
        }
        let shared_instance = "Coyote attaches to this shared instance by default";
        for (needle, why) in [
            ("[logging]", "rnsd applies -v flags only when it exists"),
            (
                "loglevel = 4",
                "LOG_INFO, so TCP interface lines are visible with -vv",
            ),
            (
                "ingress_control = No",
                "the default holds a brand-new identity's first announce",
            ),
            ("share_instance = Yes", shared_instance),
            ("shared_instance_port = 37428", shared_instance),
            ("instance_name = default", shared_instance),
        ] {
            assert!(
                script.contains(needle),
                "{name} must write `{needle}`: {why}"
            );
        }
        assert!(
            !script.contains("share_instance = No"),
            "{name} must not write `share_instance = No`: rnstatus, rnpath, Sideband and NomadNet on the host attach to the shared instance"
        );
    }

    // One firewall sentence, up to the per-OS tail.
    let firewall = "Firewall: the mesh service listens for sessions on the local network and forwards traffic for other sessions there (and on to the team relay when one is set).";
    for (name, script) in [("mesh-relay.sh", &sh), ("mesh-relay.ps1", &ps1)] {
        assert!(
            script.contains(firewall),
            "{name} must print the shared firewall warning (a transport node forwards for the LAN and on to the relay): {firewall}"
        );
    }

    // The scripts the Windows runner checks out must stay LF, and so must the workflow.
    let attributes = read(repo_root().join(".gitattributes"));
    for pattern in [
        "scripts/*.sh",
        "scripts/**/*.ps1",
        "tests/**/*.ps1",
        ".github/workflows/*.yaml",
    ] {
        assert!(
            attributes
                .lines()
                .any(|line| line.trim() == format!("{pattern} text eol=lf")),
            ".gitattributes must pin `{pattern} text eol=lf`: a CRLF checkout breaks bash and the LF pins above"
        );
    }
}

/// The relay scripts and the image template explain the shared-instance keys in a comment
/// (`instance_name` is what Linux dials, the port is inert unless the type is tcp) and never
/// set `shared_instance_type`, which would move Linux off the abstract socket. Comment runs
/// are folded, so a sentence wrapped across lines is read whole.
#[test]
fn relay_configs_explain_the_shared_instance_keys_and_leave_the_type_unset() {
    for (name, path) in [
        ("mesh-relay.sh", scripts_dir().join("mesh-relay.sh")),
        ("mesh-relay.ps1", scripts_dir().join("mesh-relay.ps1")),
        (
            "reticulum.config.tmpl",
            scripts_dir().join("reticulum.config.tmpl"),
        ),
    ] {
        let text = read(path);
        let mut runs: Vec<String> = Vec::new();
        let mut in_comment = false;
        for line in text.lines() {
            match line.trim_start().strip_prefix('#') {
                Some(body) if in_comment => {
                    let run = runs.last_mut().expect("a comment run is open");
                    run.push(' ');
                    run.push_str(body.trim());
                }
                Some(body) => {
                    runs.push(body.trim().to_string());
                    in_comment = true;
                }
                None => in_comment = false,
            }
        }
        let explained = runs.iter().find(|run| {
            run.contains("instance_name is the key that matters")
                && run.contains("shared_instance_port is inert unless shared_instance_type = tcp")
        });
        assert!(
            explained.is_some(),
            "{name} must explain in one comment that instance_name is the key that matters on Linux and that shared_instance_port is inert unless shared_instance_type = tcp"
        );
        for line in text.lines().map(str::trim) {
            assert!(
                line.starts_with('#') || !line.starts_with("shared_instance_type"),
                "{name} sets shared_instance_type, which moves Linux off the abstract socket: {line}"
            );
        }
    }
}

/// Both relay scripts say after the diagnostics line that there is no coyote config to
/// add, and print no yaml snippet. After it, a `--relay` run ends with one line pointing
/// at `mesh.propagation_nodes`, printed only when a relay was given.
#[test]
fn relay_scripts_say_there_is_no_matching_config_to_add() {
    let body = |name: &str, open: &str| -> String {
        let text = read(scripts_dir().join(name));
        let at = text
            .find(open)
            .unwrap_or_else(|| panic!("{name} has no `{open}`"));
        let rest = &text[at..];
        let end = rest
            .find("\n}\n")
            .unwrap_or_else(|| panic!("{name}'s `{open}` does not close"));
        rest[..end].to_string()
    };
    for (name, snippet) in [
        (
            "mesh-relay.sh",
            body("mesh-relay.sh", "print_next_steps() {"),
        ),
        (
            "mesh-relay.ps1",
            body("mesh-relay.ps1", "function Write-NextStep {"),
        ),
    ] {
        let matching = "Matching coyote config: nothing to add; Coyote uses this mesh service by default (set mesh.rnsd only for a non-default mesh service or port).";
        assert!(
            snippet.matches(matching).count() == 1,
            "{name}'s next steps do not say once that there is no coyote config to add:\n{snippet}"
        );
        assert!(
            !snippet.contains("\nmesh:\n") && !snippet.contains("interfaces:"),
            "{name}'s next steps still print a coyote config snippet:\n{snippet}"
        );
        let pointer = "A mailbox server is optional. If your team uses one, add its session address (not the relay host:port) to mesh.propagation_nodes in config.yaml; .mesh config show lists the mailbox servers seen, with their addresses.";
        let next = snippet
            .rfind("Next: start coyote")
            .unwrap_or_else(|| panic!("{name}'s next steps lack the Next line:\n{snippet}"));
        assert!(
            snippet.find(matching).is_some_and(|at| at < next),
            "{name}'s nothing-to-add line does not come before the Next line:\n{snippet}"
        );
        assert!(
            snippet.matches(pointer).count() == 1
                && snippet.find(pointer).is_some_and(|at| at > next),
            "{name}'s next steps do not end with the propagation-node pointer once:\n{snippet}"
        );
    }
}

/// Both relay scripts stop with exit 2 on an existing config that cannot serve Coyote,
/// explain it in the same words, count the public nodes such a config dials, edit only a
/// config whose first line is their own header when `--relay` is given, and close with
/// where to paste the stanza otherwise. Neither prints the loglevel line, which named a
/// detail of rnsd's log rather than the problem.
#[test]
fn relay_scripts_stop_on_a_config_that_cannot_serve_coyote_and_edit_only_their_own() {
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    for (name, script) in [("mesh-relay.sh", &sh), ("mesh-relay.ps1", &ps1)] {
        for needle in [
            "Your mesh service config at ",
            "has no [[Coyote Sessions]] stanza on 127.0.0.1:",
            " and enable_transport is off",
            "has enable_transport off",
            ", so this rnsd would not serve Coyote. Add the settings above (or move the file aside and run this script again), then run it again.",
            "Note: this config also connects to ",
            " public $nodes; they see your sessions online, with mesh.display_name when it is set.",
            "Added [[Team Relay]] -> ",
            "Next: add the [[Team Relay]] stanza above to ",
        ] {
            assert!(script.contains(needle), "{name} lacks {needle:?}");
        }
        assert!(
            !script.contains("The log does not name the config file at loglevel 4"),
            "{name} still prints the loglevel line before exit 3"
        );
        assert!(
            !script.contains("does not set enable_transport = True; without it"),
            "{name} still only warns about enable_transport instead of stopping"
        );
    }
    for needle in [
        "launchctl kickstart -k \"gui/$(id -u)/$LAUNCHD_LABEL\"",
        "Would add [[Team Relay]] -> ",
        "is the one this script wrote (already there); not touched",
    ] {
        assert!(sh.contains(needle), "mesh-relay.sh lacks {needle:?}");
    }
    for needle in [
        "Stop-ScheduledTask -TaskName $TaskName",
        "The mesh service is still running from before",
        // pip's progress on stderr surfaced as a NativeCommandError line under remoting.
        "'--progress-bar', 'off'",
        "& $File @Arguments 2>&1 | ForEach-Object { \"$_\" } | Out-Host",
        // rnstatus crashes on its traffic arrow under the cp1252 console.
        "@set `\"PYTHONUTF8=1`\"",
        "$script:RnstatusCmd = Join-Path $script:BinDirResolved 'rnstatus.cmd'",
        "is the one this script wrote (already there); not touched",
        "Would add [[Team Relay]] -> ",
    ] {
        assert!(ps1.contains(needle), "mesh-relay.ps1 lacks {needle:?}");
    }

    let exit_codes: String = sh
        .lines()
        .skip_while(|line| !line.starts_with("# Exit codes:"))
        .map_while(|line| line.strip_prefix("# "))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        exit_codes.contains("enable_transport"),
        "mesh-relay.sh's exit-2 clause must cover the config that cannot serve Coyote: {exit_codes:?}"
    );
    let ps1_exit_codes = ps1
        .lines()
        .skip_while(|line| !line.starts_with("Exit codes:"))
        .take_while(|line| !line.starts_with("#>"))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        ps1_exit_codes.contains("enable_transport"),
        "mesh-relay.ps1's exit-2 clause must cover the config that cannot serve Coyote: {ps1_exit_codes:?}"
    );
}

/// The comment under `enable_transport = True` says why Coyote's heartbeat is hourly in
/// the same words in both relay scripts and the image template: it names the Reticulum
/// announce-rate defaults and their source, and tells the operator not to lower
/// `announce_rate_target` on an interface nor `default_ar_target` in the `[reticulum]`
/// section. The period it quotes is `HEARTBEAT_SECS`, and the slack it quotes as `a
/// minute` is `HEARTBEAT_SLACK_SECS`.
#[test]
fn relay_configs_explain_the_hourly_heartbeat_in_the_same_words() {
    let announce = read(repo_root().join("src").join("mesh").join("announce.rs"));
    let const_u64 = |name: &str| -> u64 {
        announce
            .lines()
            .find_map(|line| line.strip_prefix(&format!("pub(crate) const {name}: u64 = ")))
            .unwrap_or_else(|| panic!("src/mesh/announce.rs defines {name}"))
            .trim_end_matches(';')
            .parse()
            .unwrap_or_else(|_| panic!("{name} is a literal"))
    };
    let heartbeat_secs = const_u64("HEARTBEAT_SECS");
    let slack_secs = const_u64("HEARTBEAT_SLACK_SECS");

    let blocks: Vec<(&str, Vec<String>)> =
        ["mesh-relay.sh", "mesh-relay.ps1", "reticulum.config.tmpl"]
            .into_iter()
            .map(|name| {
                let text = read(scripts_dir().join(name));
                let lines: Vec<&str> = text.lines().map(str::trim).collect();
                let at = lines
                    .iter()
                    .position(|line| *line == "enable_transport = True")
                    .unwrap_or_else(|| panic!("{name} does not write enable_transport = True"));
                let block: Vec<String> = lines[at + 1..]
                    .iter()
                    .skip_while(|line| line.is_empty())
                    .take_while(|line| line.starts_with('#'))
                    .map(|line| line.to_string())
                    .collect();
                (name, block)
            })
            .collect();

    let (first, reference) = &blocks[0];
    for (name, block) in &blocks[1..] {
        assert_eq!(
            block, reference,
            "{name}'s heartbeat comment differs from {first}'s"
        );
    }

    let prose = reference.join(" ");
    for needle in [
        "announce_rate_target",
        "announce_rate_grace",
        "default_ar_target",
        "DEFAULT_AR_TARGET",
        "DEFAULT_AR_GRACE",
        "Interface.py",
        "hourly",
        &format!("{heartbeat_secs} s"),
        "a minute of slack",
    ] {
        assert!(
            prose.contains(needle),
            "the heartbeat comment does not say {needle:?}: {prose}"
        );
    }
    assert_eq!(heartbeat_secs, 3600, "the comment says `hourly`");
    assert_eq!(slack_secs, 60, "the comment says `a minute of slack`");
}

/// The relay scripts and the image template describe Reticulum's announce-rate defaults;
/// none of them sets one, neither the per-interface `announce_rate_*` keys nor the
/// `[reticulum]`-section `default_ar_*` keys that set the defaults those fall back to. A
/// relay that lowered `announce_rate_target` would take a faster heartbeat the community
/// relays do not, and one that raised it would drop the hourly heartbeat the comment above
/// it promises works.
#[test]
fn relay_configs_leave_the_announce_rate_settings_at_the_reticulum_default() {
    for name in ["mesh-relay.sh", "mesh-relay.ps1", "reticulum.config.tmpl"] {
        let text = read(scripts_dir().join(name));
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            for setting in [
                "announce_rate_target",
                "announce_rate_grace",
                "announce_rate_penalty",
                "default_ar_target",
                "default_ar_grace",
                "default_ar_penalty",
            ] {
                assert!(
                    !line.starts_with(setting),
                    "{name}:{} sets {setting}; the Reticulum default is the pinned value: {line}",
                    index + 1
                );
            }
        }
    }
}

/// Every download the installers make is HTTPS over TLS 1.2 or newer and stays HTTPS
/// across redirects (curl refuses an https-to-http hop, the PowerShell installer refuses a
/// non-https asset URL, wget gets whichever TLS flags it understands), and the relay
/// script they fall back to is fetched from the repository over HTTPS. The bash prompt
/// gate reads both a TTY stdin and stdout so `curl | bash` never blocks.
#[test]
fn installers_pin_https_tls12_and_gate_the_prompt_on_a_tty() {
    let sh = read(scripts_dir().join("install_coyote.sh"));
    for (line_no, line) in sh.lines().enumerate() {
        // An invocation, not the one-liner quoted in comments and advice lines.
        let invocation = line
            .trim_start()
            .trim_start_matches("if ")
            .trim_start_matches("! ");
        if invocation.starts_with("curl ") {
            assert!(
                invocation.contains("--proto '=https'")
                    && invocation.contains("--proto-redir '=https'")
                    && invocation.contains("--tlsv1.2"),
                "install_coyote.sh:{} downloads with curl but not pinned to HTTPS (also across redirects) + TLS 1.2: {line}",
                line_no + 1
            );
        }
        if invocation.starts_with("wget ") {
            assert!(
                invocation.contains("${WGET_TLS[@]+\"${WGET_TLS[@]}\"}"),
                "install_coyote.sh:{} downloads with wget without the feature-detected TLS flags: {line}",
                line_no + 1
            );
        }
    }
    let detect = sh
        .find("detect_wget_tls()")
        .map(|at| &sh[at..])
        .expect("install_coyote.sh feature-detects wget's TLS flags");
    let detect = &detect[..detect.find("\n}\n").unwrap()];
    for flag in ["--https-only", "--secure-protocol=TLSv1_2"] {
        assert!(
            detect.contains(flag),
            "detect_wget_tls must offer {flag} when wget advertises it:\n{detect}"
        );
    }
    assert!(
        sh.contains(
            "https://raw.githubusercontent.com/${REPO}/refs/heads/main/scripts/mesh-relay.sh"
        ),
        "the fallback relay script is fetched from the repository over HTTPS"
    );
    assert!(
        sh.contains("-t 0 && -t 1") || sh.contains("[ -t 0 ] && [ -t 1 ]"),
        "the bash prompt gate must require a TTY on both stdin and stdout so a piped install never waits on a question"
    );

    let ps1 = read(scripts_dir().join("install_coyote.ps1"));
    let tls_at = ps1
        .find("[Net.SecurityProtocolType]::Tls12")
        .expect("install_coyote.ps1 enables TLS 1.2");
    for call in ["Invoke-WebRequest", "Invoke-RestMethod"] {
        for (at, _) in ps1.match_indices(call) {
            assert!(
                at > tls_at,
                "install_coyote.ps1 calls {call} before TLS 1.2 is enabled"
            );
            let line_end = ps1[at..].find('\n').map(|n| at + n).unwrap_or(ps1.len());
            let line = &ps1[at..line_end];
            assert!(
                line.contains("-UseBasicParsing"),
                "install_coyote.ps1: {call} must pass -UseBasicParsing for Windows PowerShell 5.1 without IE: {line}"
            );
        }
    }
    let guard = ps1
        .find(".StartsWith('https://')")
        .expect("install_coyote.ps1 refuses a browser_download_url that is not https");
    let download = ps1
        .find("-Uri $asset.browser_download_url")
        .expect("install_coyote.ps1 downloads the asset by its browser_download_url");
    assert!(
        guard < download,
        "the https guard must run before the asset is downloaded"
    );
    assert!(
        ps1.contains("https://raw.githubusercontent.com/$Repo/refs/heads/main/scripts")
            && ps1.contains("mesh-relay.ps1"),
        "the fallback relay script is fetched from the repository's scripts/ over HTTPS"
    );
}

/// Both relay scripts run rnsd with `PYTHONUNBUFFERED=1` in its service environment
/// (the launchd plist too), wait 30 s for the listener unless the test harness sets
/// `COYOTE_MESH_READY_TIMEOUT`, and exit 3 when no listener comes up.
///
/// The relay config needles live elsewhere: the script sources in
/// `relay_scripts_are_config_twins`, including the
/// `share_instance = No` negative; the template in
/// `the_image_template_and_entrypoint_carry_the_rnsd_logging_contract`; and the written
/// configs in `assert_matches_the_template`, called from each executor's
/// `a_present_rnsd_is_reused_and_the_config_is_written_once_owner_only` and
/// `a_relay_lands_in_a_fresh_config_and_an_existing_config_is_only_printed_around`.
#[test]
fn relay_scripts_set_unbuffered_service_environment_and_ready_timeout() {
    for name in RELAY_SCRIPTS {
        let script = read(scripts_dir().join(name));
        assert!(
            script.contains("PYTHONUNBUFFERED=1"),
            "{name} must set PYTHONUNBUFFERED=1 in the service environment: rnsd print()s to a non-TTY sink and the lines sit in the block buffer otherwise"
        );
        assert!(
            script.contains("exit 3"),
            "{name} must exit 3 when the listener does not come up: the README documents that code"
        );
    }
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    assert!(
        sh.contains("<key>PYTHONUNBUFFERED</key>"),
        "mesh-relay.sh must set PYTHONUNBUFFERED in the launchd plist's EnvironmentVariables, not only the systemd unit"
    );
    assert!(
        sh.contains("READY_TIMEOUT=\"${COYOTE_MESH_READY_TIMEOUT:-30}\""),
        "mesh-relay.sh must wait 30 s for the listener (the documented exit 3 contract), with the override reserved for the test harness"
    );
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    assert!(
        ps1.contains("$ReadyTimeoutSeconds = if ($env:COYOTE_MESH_READY_TIMEOUT) { [int]$env:COYOTE_MESH_READY_TIMEOUT } else { 30 }"),
        "mesh-relay.ps1 must wait 30 s for the listener (the documented exit 3 contract), with the override reserved for the test harness"
    );
}

const RNSD_GUARD_HEADER: &str = "# generated from scripts/rnsd-guard/sitecustomize.py; edit that file, then UPDATE_GOLDENS=1 cargo test --test scripts_pins";

/// Holds the block between the line holding `open_marker` and the next line equal to
/// `close_line` in `script` to `header`, a newline, then `canonical`. With
/// `UPDATE_GOLDENS` set it rewrites the block in place instead.
fn sync_embedded_block(
    script: &Path,
    open_marker: &str,
    close_line: &str,
    header: &str,
    canonical: &str,
) {
    let name = script.file_name().unwrap().to_string_lossy();
    let text = read(script);
    let opener = text
        .find(open_marker)
        .unwrap_or_else(|| panic!("{name} has no {open_marker:?}"));
    let body_start = opener
        + text[opener..]
            .find('\n')
            .unwrap_or_else(|| panic!("{name} ends on the {open_marker:?} line"))
        + 1;
    let close = format!("\n{close_line}\n");
    let body_end = body_start
        + text[body_start - 1..]
            .find(&close)
            .unwrap_or_else(|| panic!("{name} never closes {open_marker:?} with {close_line:?}"));
    let expected = format!("{header}\n{canonical}");
    if env::var_os("UPDATE_GOLDENS").is_none() {
        assert_eq!(
            &text[body_start..body_end],
            expected,
            "{name}'s embedded block differs from the canonical file; run UPDATE_GOLDENS=1 cargo test --test scripts_pins"
        );
        return;
    }
    let updated = format!("{}{expected}{}", &text[..body_start], &text[body_end..]);
    fs::write(script, updated).unwrap_or_else(|e| panic!("write {}: {e}", script.display()));
}

/// mesh-relay.sh and mesh-relay.ps1 carry the rnsd guard themselves, since each runs
/// piped from curl or iwr without the rest of the tree; both copies are generated from
/// the one canonical file.
#[test]
fn the_embedded_rnsd_guard_is_the_canonical_file() {
    let canonical = read(scripts_dir().join("rnsd-guard").join("sitecustomize.py"));
    assert!(
        canonical.ends_with('\n') && !canonical.ends_with("\n\n"),
        "the guard must end in exactly one newline: $(rnsd_guard_text) strips trailing newlines and write_if_changed adds one back"
    );
    for line in canonical.lines() {
        assert!(
            line != "COYOTE_RNSD_GUARD" && !line.starts_with("'@") && line != "}",
            "the guard line {line:?} would end the embedded block early, or the function bodies the pins slice on a `}}` line"
        );
    }
    sync_embedded_block(
        &scripts_dir().join("mesh-relay.sh"),
        "cat <<'COYOTE_RNSD_GUARD'",
        "COYOTE_RNSD_GUARD",
        RNSD_GUARD_HEADER,
        &canonical,
    );
    sync_embedded_block(
        &scripts_dir().join("mesh-relay.ps1"),
        "$script:RnsdGuardText = @'",
        "'@",
        RNSD_GUARD_HEADER,
        &canonical,
    );
}

#[test]
fn installers_offer_the_mesh_relay_hand_off() {
    let sh = read(scripts_dir().join("install_coyote.sh"));
    assert!(
        sh.contains("--with-mesh"),
        "install_coyote.sh must accept `--with-mesh` so the docs can cite it as the one-command mesh setup"
    );
    let ps1 = read(scripts_dir().join("install_coyote.ps1"));
    assert!(
        ps1.contains("-WithMesh"),
        "install_coyote.ps1 must accept `-WithMesh` so the docs can cite it as the one-command mesh setup"
    );
    for (name, text) in [("install_coyote.sh", &sh), ("install_coyote.ps1", &ps1)] {
        assert!(
            text.contains("run it as your normal user"),
            "{name} must tell root/Administrator to run the relay unelevated instead of prompting"
        );
    }
    let root_check = sh
        .find("if [[ \"$(id -u)\" -eq 0 ]]; then\n      mesh_pointer")
        .expect("install_coyote.sh points root at the relay without a prompt");
    let tty_check = sh
        .find("elif [[ -t 0 && -t 1 ]]; then")
        .expect("install_coyote.sh gates the prompt on a TTY");
    assert!(
        root_check < tty_check,
        "root must be checked before the TTY, so root at a terminal is never prompted"
    );
}

#[test]
fn relay_scripts_carry_the_strict_mode_scaffolding() {
    let sh = read(scripts_dir().join("mesh-relay.sh"));
    assert_eq!(
        sh.lines().next(),
        Some("#!/usr/bin/env bash"),
        "mesh-relay.sh must start with the env shebang: macOS /bin/bash is 3.2 and users may have a newer bash first on PATH"
    );
    assert!(
        sh.contains("set -euo pipefail"),
        "mesh-relay.sh must fail fast: a half-run install must not continue into the config write"
    );
    assert_eq!(
        sh.lines().rev().find(|line| !line.trim().is_empty()),
        Some("main \"$@\""),
        "mesh-relay.sh must end with `main \"$@\"` so a truncated download executes nothing"
    );
    let xml_escape = sh
        .split("xml_escape() {")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("mesh-relay.sh defines xml_escape");
    assert!(
        xml_escape.contains("| sed "),
        "xml_escape must escape through sed: bash 3.2 keeps quotes inside a ${{text//x/y}} replacement literally and bash 5.2 reads an unquoted `&` there as the matched text:\n{xml_escape}"
    );
    assert!(
        !sh.contains("# shellcheck"),
        "mesh-relay.sh must lint clean without shellcheck directives; fix the finding instead of disabling it"
    );
    assert!(
        sh.contains("config_text > \"$TMP_FILE\""),
        "mesh-relay.sh's write_config must write config_text verbatim: the_ps1_writes_the_config_the_sh_writes_but_for_the_first_line compares the ps1-written config with config_text's output"
    );
    let ps1 = read(scripts_dir().join("mesh-relay.ps1"));
    assert!(
        ps1.contains("Set-StrictMode -Version Latest"),
        "mesh-relay.ps1 must enable strict mode so an unset variable fails instead of writing an empty path"
    );
}

#[test]
fn scripts_are_ascii_lf_and_free_of_plan_labels() {
    let tracking_id = Regex::new(r"(?i)\b(task|plan|scope)-[0-9A-Z]").unwrap();
    let attributes = read(repo_root().join(".gitattributes"));
    for pattern in [
        "Dockerfile",
        "scripts/*.sh",
        "scripts/*.tmpl",
        "scripts/record-demos/**",
    ] {
        assert!(
            attributes
                .lines()
                .any(|line| line.trim() == format!("{pattern} text eol=lf")),
            ".gitattributes must pin `{pattern} text eol=lf`: the LF sweep below, the two image scripts' shebang lines and the entrypoint's `#@if` markers all need an LF checkout on the Windows runners"
        );
    }
    let paths: Vec<PathBuf> = RELAY_SCRIPTS
        .iter()
        .chain(INSTALLERS.iter())
        .chain(IMAGE_SCRIPTS.iter())
        .map(|name| scripts_dir().join(name))
        .chain(
            RECORD_DEMO_SCRIPTS
                .iter()
                .map(|name| scripts_dir().join("record-demos").join(name)),
        )
        .chain([repo_root().join("Dockerfile")])
        .collect();
    for path in &paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert!(
            bytes.is_ascii(),
            "{name} must be plain ASCII so PowerShell 5.1 reads it without a BOM and curl | bash never meets an encoding surprise"
        );
        assert!(
            !bytes.contains(&b'\r'),
            "{name} must use LF line endings: bash rejects CRLF scripts with `\\r: command not found`"
        );
        let text = String::from_utf8(bytes).unwrap();
        for (line_no, line) in text.lines().enumerate() {
            assert!(
                !tracking_id.is_match(line).unwrap(),
                "{name}:{} references plan/task tracking; that belongs in commit messages: {line}",
                line_no + 1
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["mesh-relay.sh", "docker-entrypoint.sh", "image-smoke.sh"] {
            let metadata = fs::metadata(scripts_dir().join(name)).unwrap();
            assert!(
                metadata.permissions().mode() & 0o111 != 0,
                "{name} should be executable in the tree so `./scripts/{name}` works from a checkout"
            );
        }
    }
}

#[test]
fn the_image_dockerfile_installs_the_pinned_rns_under_tini() {
    let dockerfile = read(repo_root().join("Dockerfile"));
    let mut lines = dockerfile.lines();
    assert_eq!(
        lines.next(),
        Some("# syntax=docker/dockerfile:1"),
        "Dockerfile must start with the syntax directive; the check directive below is ignored without it"
    );
    assert_eq!(
        lines.next(),
        Some("# check=error=true"),
        "Dockerfile must fail the build on BuildKit check warnings instead of printing them"
    );
    assert!(
        dockerfile.contains("\"rns==${RNS_VERSION}\""),
        "Dockerfile must install rns pinned to RNS_VERSION rather than the latest release"
    );
    assert!(
        dockerfile.contains("uv tool install"),
        "Dockerfile must install rns as a uv tool so rnsd lands in /home/agent/.local/bin, already on PATH"
    );
    assert!(
        dockerfile.contains("--no-build"),
        "Dockerfile must pass --no-build so a missing wheel fails the build instead of compiling under QEMU on arm64"
    );
    assert!(
        dockerfile.contains("--python 3.12"),
        "Dockerfile must install rns under a uv-managed CPython 3.12, the interpreter the interop harness verified rns on"
    );
    assert!(
        dockerfile.contains("UV_NO_CACHE=1"),
        "Dockerfile must disable the uv cache for the rns install so no cache directory rides into the flattened image"
    );
    assert!(
        dockerfile.contains(
            "ENTRYPOINT [\"/usr/bin/tini\", \"-s\", \"-g\", \"--\", \"/usr/local/bin/coyote-entrypoint\"]"
        ),
        "Dockerfile must run tini with -s and -g: -s keeps tini reaping (and quiet) when it is not PID 1, e.g. under `docker run --init` (PID 1 reaps orphans regardless); -g delivers TERM/INT to the process group, which is how the foreground main command receives them"
    );
    assert!(
        dockerfile.contains("scripts/reticulum.config.tmpl /opt/coyote/reticulum.config.tmpl"),
        "Dockerfile must bake the Reticulum template at /opt/coyote/reticulum.config.tmpl, the path the entrypoint renders from"
    );
    assert!(
        dockerfile.contains("install -d -m 0755 /opt/coyote"),
        "Dockerfile must create /opt/coyote with install -d: left to COPY it takes the file mode and uid 1000 cannot traverse it"
    );
    assert!(
        dockerfile.contains("RUN install -d -m 0755 /opt/coyote/rnsd-guard\n"),
        "Dockerfile must create /opt/coyote/rnsd-guard with install -d: left to COPY it takes the file mode and uid 1000 cannot traverse it"
    );
    assert!(
        dockerfile.contains(
            "COPY --chmod=0644 scripts/rnsd-guard/sitecustomize.py /opt/coyote/rnsd-guard/sitecustomize.py\n"
        ),
        "Dockerfile must bake the rnsd guard at /opt/coyote/rnsd-guard/sitecustomize.py, the directory the entrypoint puts on rnsd's PYTHONPATH"
    );
    assert!(
        !dockerfile.contains("PYTHONUNBUFFERED"),
        "PYTHONUNBUFFERED stays scoped to the rnsd child in the entrypoint, never an image-wide ENV"
    );
    assert!(
        !dockerfile.contains("HEALTHCHECK"),
        "Dockerfile must declare no HEALTHCHECK: the image runs as a sandbox and a CLI, not a service"
    );
}

/// The entrypoint's first write of `~/.reticulum/config` is permanent for that
/// container's volume, so the template must carry the `[logging]` section without
/// which `rnsd -v` is ignored, and the entrypoint must start rnsd unbuffered
/// (`RNS.log` is a bare `print()`) under `env -i` in its own session (neither a TTY
/// SIGINT nor tini's group signal may reach it: rnsd exits on SIGINT,
/// `Reticulum.py:418`), run the main command in its foreground (a dash `&` child
/// inherits SIGINT ignored and `/dev/null` on fd 0) without ever `exec`ing it, and
/// trap every signal tini -g forwards with a command rather than `''` (an ignored
/// signal would be inherited by the main command).
#[test]
fn the_image_template_and_entrypoint_carry_the_rnsd_logging_contract() {
    let template = read(scripts_dir().join("reticulum.config.tmpl"));
    for needle in [
        "[logging]",
        "loglevel = 4",
        "ingress_control = No",
        "listen_ip = 127.0.0.1",
        "enable_transport = True",
        "#@if lan",
        "#@if relay",
    ] {
        assert!(
            template.contains(needle),
            "reticulum.config.tmpl must contain `{needle}`: the rendered config is written once and never overwritten"
        );
    }
    assert!(
        !template.contains("share_instance = No"),
        "reticulum.config.tmpl must not write `share_instance = No`: rnstatus and rnpath inside the container attach to the shared instance"
    );
    for needle in [
        "share_instance = Yes",
        "shared_instance_port = 37428",
        "instance_name = default",
    ] {
        assert!(
            template.contains(needle),
            "reticulum.config.tmpl must write `{needle}`: Coyote attaches to this shared instance by default"
        );
    }

    let entrypoint = read(scripts_dir().join("docker-entrypoint.sh"));
    assert_eq!(
        entrypoint.lines().next(),
        Some("#!/bin/sh"),
        "docker-entrypoint.sh must be POSIX sh: the image's /bin/sh is dash and shellcheck infers the dialect from the shebang"
    );
    for needle in [
        "PYTHONUNBUFFERED=1 setsid rnsd -vv",
        // The stop phase times its 5 s off the clock and falls back to counting polls
        // where `date` prints nothing.
        "started=$(date +%s 2>/dev/null) || started=",
        "now=$(date +%s 2>/dev/null) || now=",
        "env -i HOME=",
        "COYOTE_MESH_RNSD",
        "COYOTE_MESH_RELAY",
        "COYOTE_MESH_LAN",
        "trap ':' HUP INT QUIT TERM USR1 USR2",
        "[ ! -e \"$config_dir/config\" ]",
        "Reticulum.py:502-510",
        "RNS/__init__.py:130-135",
        "Reticulum.py:418",
    ] {
        assert!(
            entrypoint.contains(needle),
            "docker-entrypoint.sh must contain `{needle}`: the smoke's log assertions, the env contract (PYTHONUNBUFFERED scoped to the rnsd child under env -i), the never-overwrite guard and the signal model depend on it"
        );
    }
    assert!(
        entrypoint.contains(r#"{ sub(/\r$/, "") }"#),
        "docker-entrypoint.sh's awk program must strip a trailing CR from every line before the `#@if` markers are matched: a CRLF template would otherwise render every optional stanza unconditionally"
    );
    assert!(
        entrypoint.contains("env -i HOME=\"$home\" PATH=\"$PATH\" PYTHONPATH=/opt/coyote/rnsd-guard PYTHONUNBUFFERED=1 setsid rnsd -vv"),
        "docker-entrypoint.sh must put /opt/coyote/rnsd-guard on rnsd's PYTHONPATH inside the env -i: that is how rnsd imports the guard as sitecustomize, and env -i would drop it from anywhere else"
    );
    assert!(
        !entrypoint.contains("exec coyote"),
        "docker-entrypoint.sh must run coyote as a child, not exec it: the script has to outlive it to stop rnsd and return its exit code"
    );
    for needle in [r#"/proc/"$rnsd_pid"/stat"#, r#"[ "$ppid" = "$$" ]"#] {
        assert!(
            entrypoint.contains(needle),
            "docker-entrypoint.sh must identify its rnsd child by parent pid (`{needle}`): a comm-based check reads `env` or `setsid` on the not-yet-exec'd child and skips the TERM a main command that returns at once still owes it; the ppid survives every exec and setsid()"
        );
    }
    assert!(
        entrypoint.contains("${stat##*) }"),
        "docker-entrypoint.sh must strip the stat line through its LAST `) ` with parameter expansion: comm may hold spaces or `)`, and a `$(awk ...)` subshell (traps reset to default) hit by a group signal mid-stop would report a live rnsd as dead"
    );
    assert!(
        entrypoint.contains("did not exit within 5 s after TERM; sending KILL"),
        "docker-entrypoint.sh must say so on stderr before the KILL escalation: a daemon that ignored TERM is otherwise indistinguishable from one that exited in time"
    );
    assert!(
        !entrypoint.contains(r#"/proc/"$rnsd_pid"/comm"#),
        "docker-entrypoint.sh must not decide `ours` by /proc/<pid>/comm: see the ppid pin above"
    );
    assert!(
        entrypoint.contains("  \"$@\"\nelse\n  coyote \"$@\"\nfi\nrc=$?"),
        "docker-entrypoint.sh must dispatch the main command in the foreground and read its status straight from $?: dash hard-ignores SIGINT in an `&` child and gives it /dev/null as stdin, so a background job plus `wait` would make `docker run -it` uninterruptible and starve the command of the container's stdin"
    );
    assert!(
        !entrypoint.contains("sed -i"),
        "docker-entrypoint.sh must never edit a config in place: the rendered file is written once through mktemp + mv and an existing one is never touched"
    );
    assert!(
        !entrypoint.contains("# shellcheck"),
        "docker-entrypoint.sh must lint clean without shellcheck directives; fix the finding instead of disabling it"
    );
}

#[test]
fn the_image_smoke_is_bash_and_lints_clean_without_directives() {
    let smoke = read(scripts_dir().join("image-smoke.sh"));
    assert_eq!(
        smoke.lines().next(),
        Some("#!/usr/bin/env bash"),
        "image-smoke.sh is bash (/dev/tcp, [[ ]], here-strings)"
    );
    assert!(
        !smoke.contains("# shellcheck"),
        "image-smoke.sh must lint clean without shellcheck directives; fix the finding instead of disabling it"
    );
}

/// The GPL-2.0 and BSD 3-Clause texts the mesh dependencies rely on ship in the repository
/// root, NOTICE and CREDITS.md point at both files by name, and NOTICE no longer records the
/// texts as a release blocker.
#[test]
fn notice_and_credits_name_the_shipped_gpl_and_bsd_license_texts() {
    let gpl = read(repo_root().join("LICENSE-GPL-2.0"));
    for needle in ["GNU GENERAL PUBLIC LICENSE", "Version 2, June 1991"] {
        assert!(
            gpl.contains(needle),
            "LICENSE-GPL-2.0 must be the GPL version 2 text (lacks `{needle}`)"
        );
    }
    let bsd = read(repo_root().join("LICENSE-BSD-3-Clause"));
    assert!(
        bsd.contains("Redistribution and use in source and binary forms"),
        "LICENSE-BSD-3-Clause must carry the BSD license text"
    );
    for holder in [
        "isis agora lovecruft",
        "Henry de Valence",
        "DebugSteven",
        "Isis Agora Lovecruft, Henry de Valence",
    ] {
        assert!(
            bsd.contains(holder),
            "LICENSE-BSD-3-Clause must reproduce the copyright line naming `{holder}`"
        );
    }
    for crate_name in [
        "curve25519-dalek",
        "ed25519-dalek",
        "x25519-dalek",
        "subtle",
    ] {
        assert!(
            bsd.contains(&format!("{crate_name}:")),
            "LICENSE-BSD-3-Clause must label the `{crate_name}` notices"
        );
    }
    for (name, text) in [
        ("NOTICE", read(repo_root().join("NOTICE"))),
        ("CREDITS.md", read(repo_root().join("CREDITS.md"))),
    ] {
        for file in ["LICENSE-GPL-2.0", "LICENSE-BSD-3-Clause"] {
            assert!(text.contains(file), "{name} must point at {file}");
        }
    }
    let notice = read(repo_root().join("NOTICE"));
    for stale in ["release-blocking", "blocks a release", "Two obligations"] {
        assert!(
            !notice.contains(stale),
            "NOTICE still says `{stale}`: the license texts ship, so one obligation remains"
        );
    }
}

/// The crate Coyote depends on for the Reticulum transport: its own published fork.
const TRANSPORT_CRATE: &str = "coyote-rns-transport";
/// The upstream crate the fork tracks. Documents may name it only as the fork's origin.
const UPSTREAM_TRANSPORT_CRATE: &str = "reticulum-rs-transport";
const FORK_REPO: &str = "https://github.com/Dark-Alex-17/coyote-rns-transport";

/// The version `Cargo.toml` pins for the dependency `name`, read from its plain
/// `name = "x.y.z"` line; the mesh crates are pinned in that form on purpose.
fn cargo_toml_dependency_version(cargo_toml: &str, name: &str) -> String {
    let prefix = format!("{name} = \"");
    cargo_toml
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .unwrap_or_else(|| panic!("Cargo.toml has no `{name} = \"<version>\"` line"))
}

/// The run of comment lines directly above the `coyote-rns-transport` pin (every paragraph
/// of it, not only the fork-surface one), joined into one line.
fn transport_pin_comment() -> String {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    cargo_toml
        .split_once(&format!("\n{TRANSPORT_CRATE} = \""))
        .map(|(before, _)| before)
        .unwrap_or_else(|| panic!("Cargo.toml pins `{TRANSPORT_CRATE}`"))
        .lines()
        .rev()
        .take_while(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The comment above the `coyote-rns-transport` pin names the per-interface connect counter
/// the pinned release brings and its synchronous twin.
#[test]
fn the_transport_pin_comment_names_the_fork_connect_counter() {
    let comment = transport_pin_comment();
    for name in [
        "`Transport::interface_connect_count`",
        "`TcpRuntimeStatusHandle::connected_streams`",
    ] {
        assert!(
            comment.contains(name),
            "the comment above the `{TRANSPORT_CRATE}` pin must name {name}"
        );
    }
}

/// The comment above the `coyote-rns-transport` pin records that Coyote leaves the shared
/// instance tunnel off and why, and how `open_link` reads the activation wait's fail-fast
/// close.
#[test]
fn the_transport_pin_comment_records_the_tunnel_and_activation_contracts() {
    let comment = transport_pin_comment();
    for needle in [
        "`SharedInstanceOptions::with_tunnel_synthesis`",
        "Coyote leaves it off on purpose",
        "one transport identity per user",
        "`io::ErrorKind::ConnectionAborted`",
        "`link closed before activation: <reason>`",
        "`RequestError::LinkActivationTimeout`",
        "`RequestError::LinkNotOpened`",
    ] {
        assert!(
            comment.contains(needle),
            "the comment above the `{TRANSPORT_CRATE}` pin must say {needle}"
        );
    }
}

/// A `[[package]]` entry of `Cargo.lock`: its version and the source it resolves from
/// (`None` for a workspace member, which carries no `source` line).
struct LockPackage {
    version: String,
    source: Option<String>,
}

/// Every `[[package]]` named `name` in `Cargo.lock`, in file order.
fn lock_packages(lock: &str, name: &str) -> Vec<LockPackage> {
    let header = format!("name = \"{name}\"");
    let lines: Vec<&str> = lock.lines().collect();
    let field = |line: &str, key: &str| {
        line.strip_prefix(&format!("{key} = \""))
            .and_then(|rest| rest.strip_suffix('"'))
            .map(str::to_string)
    };
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| **line == header)
        .map(|(at, _)| LockPackage {
            version: lines
                .get(at + 1)
                .and_then(|line| field(line, "version"))
                .unwrap_or_else(|| panic!("Cargo.lock package `{name}` has no version line")),
            source: lines.get(at + 2).and_then(|line| field(line, "source")),
        })
        .collect()
}

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
const MESH_CRATES: [&str; 3] = [TRANSPORT_CRATE, "lxmf-wire", "reticulum-rs-core"];

/// Every `*.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, into: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, into);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            into.push(path);
        }
    }
}

/// The fork and `lxmf-wire` are on versions of their own (the fork moves ahead of upstream
/// on its own semver line), and what ties them is `reticulum-rs-core`: the lockfile
/// resolves exactly one core and both depend on that one entry, carries each mesh crate at
/// exactly the version `Cargo.toml` pins for it, and takes all three from crates.io, which
/// rules out a patch table or a path replacement wherever `Cargo.toml` or `Cargo.lock`
/// might declare it (a source replacement in a cargo config file is outside what these two
/// files show). The upstream transport crate is gone from the graph, and the pin block
/// names the fork and the one thing it changes.
#[test]
fn the_mesh_crates_resolve_one_core_from_crates_io() {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    let transport = cargo_toml_dependency_version(&cargo_toml, TRANSPORT_CRATE);
    let wire = cargo_toml_dependency_version(&cargo_toml, "lxmf-wire");
    for (crate_name, version) in [(TRANSPORT_CRATE, &transport), ("lxmf-wire", &wire)] {
        assert_eq!(
            version.split('.').count(),
            3,
            "`{crate_name}` is pinned as exact `major.minor.patch`, not `{version}`"
        );
    }
    let lock = read(repo_root().join("Cargo.lock"));
    for crate_name in MESH_CRATES {
        let packages = lock_packages(&lock, crate_name);
        assert_eq!(
            packages.len(),
            1,
            "Cargo.lock must resolve exactly one `{crate_name}`"
        );
        assert_eq!(
            packages[0].source.as_deref(),
            Some(CRATES_IO),
            "Cargo.lock must resolve `{crate_name}` from crates.io, not a patch, path or git source"
        );
    }
    for (crate_name, pinned) in [(TRANSPORT_CRATE, &transport), ("lxmf-wire", &wire)] {
        assert_eq!(
            &lock_packages(&lock, crate_name)[0].version,
            pinned,
            "Cargo.lock must carry `{crate_name}` at the version Cargo.toml pins"
        );
    }
    assert!(
        lock_packages(&lock, UPSTREAM_TRANSPORT_CRATE).is_empty(),
        "the upstream `{UPSTREAM_TRANSPORT_CRATE}` must not be in the graph beside the fork"
    );
    let entries = lock_entries(&lock);
    let core = &lock_packages(&lock, "reticulum-rs-core")[0];
    for crate_name in [TRANSPORT_CRATE, "lxmf-wire"] {
        let entry = entries
            .iter()
            .find(|entry| entry.name == crate_name)
            .unwrap_or_else(|| panic!("Cargo.lock has an entry for `{crate_name}`"));
        assert!(
            entry
                .dependencies
                .iter()
                .any(|dep| dep == "reticulum-rs-core"),
            "`{crate_name}` must depend on the one `reticulum-rs-core` {} in the graph, or the two mesh crates would carry two cores: {:?}",
            core.version,
            entry.dependencies
        );
    }
    let manifest_code: String = cargo_toml
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in ["[patch", "git = \"", "vendor/"] {
        assert!(
            !manifest_code.contains(forbidden),
            "Cargo.toml must not carry `{forbidden}`: patches to the transport are published in the fork"
        );
    }
    for needle in [
        FORK_REPO,
        "crates/libs/rns-transport/README.md",
        "next_watchdog_deadline.rs",
        "rebasing the fork",
    ] {
        assert!(
            cargo_toml.contains(needle),
            "the Cargo.toml pin block must name `{needle}`"
        );
    }
}

/// Every document that explains the dependency names the fork as the transport Coyote
/// uses and the upstream crate only as the fork's origin, and CONTRIBUTING.md keeps its
/// `## Dependency policy` heading. The CI error that links to that heading is checked in
/// tests/ci_workflow_invariants.rs.
#[test]
fn the_docs_name_the_fork_as_the_transport_and_the_upstream_only_as_its_origin() {
    let contributing = read(repo_root().join("CONTRIBUTING.md"));
    assert!(
        contributing.contains("\n## Dependency policy\n"),
        "CONTRIBUTING.md must keep the `## Dependency policy` heading the CI anchor points at"
    );
    for needle in [
        FORK_REPO,
        "`vendor/`",
        "`[patch.crates-io]`",
        "cargo install coyote-ai",
        "`lxmf-wire` and `reticulum-rs-core` stay upstream",
        "depend on the one `reticulum-rs-core` the lock resolves",
    ] {
        assert!(
            contributing.contains(needle),
            "the CONTRIBUTING.md fork paragraph must say `{needle}`"
        );
    }
    assert!(
        !contributing.contains("move together"),
        "CONTRIBUTING.md must not claim the two mesh crates move together; the fork has its own semver line"
    );
    for name in ["NOTICE", "CREDITS.md"] {
        let text = read(repo_root().join(name));
        for needle in [TRANSPORT_CRATE, FORK_REPO, "EPL-2.0 OR GPL-2.0-or-later"] {
            assert!(text.contains(needle), "{name} must name `{needle}`");
        }
    }
    for name in [
        "Cargo.toml",
        "CONTRIBUTING.md",
        "NOTICE",
        "CREDITS.md",
        "scripts/mesh-interop/README.md",
    ] {
        let text = read(repo_root().join(name));
        for paragraph in text.split("\n\n") {
            if paragraph.contains(UPSTREAM_TRANSPORT_CRATE) {
                assert!(
                    paragraph.contains("fork"),
                    "{name} names `{UPSTREAM_TRANSPORT_CRATE}` without calling it the fork's origin:\n{paragraph}"
                );
            }
        }
    }
}

/// The interop verification record names each of the three mesh crates next to the
/// version the lockfile resolves it at, carries no other crate version, says which host
/// it was taken on and which rows that host cannot run, keeps the sentence that defers
/// those rows to the CI matrix and the Linux job. The name of that job is checked in
/// tests/ci_workflow_invariants.rs.
#[test]
fn the_interop_record_names_the_pinned_mesh_crates() {
    let lock = read(repo_root().join("Cargo.lock"));
    let readme = read(scripts_dir().join("mesh-interop").join("README.md"));
    let record = readme
        .split_once("### Verification record")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split_once("\n## ").map(|(record, _)| record))
        .expect("scripts/mesh-interop/README.md has a `### Verification record` section");
    let mut versions = Vec::new();
    for crate_name in MESH_CRATES {
        let version = lock_packages(&lock, crate_name)
            .pop()
            .unwrap_or_else(|| panic!("Cargo.lock resolves `{crate_name}`"))
            .version;
        let named = Regex::new(&format!(
            "`{}`[^`]*`{}`",
            fancy_regex::escape(crate_name),
            fancy_regex::escape(&version)
        ))
        .unwrap();
        assert!(
            named.is_match(record).unwrap(),
            "the verification record must name `{crate_name}` next to its locked version `{version}`"
        );
        versions.push(version);
    }
    let rns = dockerfile_rns_version();
    let semver = Regex::new(r"`(\d+\.\d+\.\d+)`").unwrap();
    for found in semver.captures_iter(record) {
        let found = found.unwrap().get(1).unwrap().as_str();
        assert!(
            versions.iter().any(|version| version == found)
                || found == rns
                || record.contains(&format!("LXMF `{found}` (the two commits pinned above)")),
            "the verification record carries a version `{found}` that is neither a locked mesh crate nor a Python pin"
        );
    }
    assert!(
        record.contains("`Mesh Interop` job"),
        "the verification record must say which CI job runs the Linux rows"
    );
    for needle in [
        "in the project's offload gate sandbox (Linux), where the 11\nnetns rows are counted but the namespace tests skip without root.",
        "Rows 2 and 3 also run on all three legs of the CI matrix, and row 1 runs only in the Linux\n`Mesh Interop` job; none of those runs is part of this record.",
    ] {
        assert!(
            record.contains(needle),
            "the verification record must keep its host clause and its CI-coverage sentence; missing:\n{needle}"
        );
    }
}

/// `text` as the scanner reads it: each run of consecutive `//` comment lines folded into
/// one entry with the markers stripped (so a name on one line and its version on the next
/// are read together), every other line as itself, each with the line it starts on.
fn folded_comment_runs(text: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut in_comment = false;
    for (at, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let body = ["///", "//!", "//"]
            .iter()
            .find_map(|marker| trimmed.strip_prefix(marker));
        match body {
            Some(body) if in_comment => {
                let run = out.last_mut().expect("a comment run is open");
                run.1.push(' ');
                run.1.push_str(body.trim());
            }
            Some(body) => {
                out.push((at + 1, body.trim().to_string()));
                in_comment = true;
            }
            None => {
                out.push((at + 1, line.to_string()));
                in_comment = false;
            }
        }
    }
    out
}

/// Comment runs and code lines under `src/mesh` that cite a transport crate version
/// (comments and assertion messages alike) cite `coyote-rns-transport` at the version
/// `Cargo.toml` pins: never the upstream name with a version, never the shortened
/// `rns-transport x.y.z` spelling a crate-name grep misses, and never a git revision or a
/// transport `release x.y.z` phrase, which is how the pre-release pin used to be cited.
/// Comment runs are folded first, so a citation wrapped across two lines is read whole,
/// and a name may carry backticks or a `v` before the version.
#[test]
fn mesh_comments_cite_the_pinned_transport_version() {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    let version = cargo_toml_dependency_version(&cargo_toml, TRANSPORT_CRATE);
    let cited = Regex::new(
        r"(?<![\w-])`?((?:coyote-rns|reticulum-rs)-transport|rns-transport)`? v?(\d+\.\d+\.\d+)",
    )
    .unwrap();
    let stale =
        Regex::new(r"\b(?:rev|commit) [0-9a-f]{7,40}\b|transport[^.]*\brelease \d+\.\d+\.\d+")
            .unwrap();
    let mut files = Vec::new();
    rust_files(&repo_root().join("src").join("mesh"), &mut files);
    let mut citations = 0;
    let mut wrong = Vec::new();
    for path in files {
        let text = read(&path);
        let file = path
            .strip_prefix(repo_root())
            .unwrap()
            .display()
            .to_string();
        for (at, run) in folded_comment_runs(&text) {
            for found in cited.captures_iter(&run) {
                let found = found.unwrap();
                citations += 1;
                let name = found.get(1).unwrap().as_str();
                let cited_version = found.get(2).unwrap().as_str();
                if name != TRANSPORT_CRATE || cited_version != version {
                    wrong.push(format!("{file}:{at}: {name} {cited_version}"));
                }
            }
            if let Some(found) = stale.find(&run).unwrap() {
                wrong.push(format!("{file}:{at}: {}", found.as_str()));
            }
        }
    }
    assert!(
        citations > 0,
        "src/mesh cites the transport version somewhere"
    );
    assert!(
        wrong.is_empty(),
        "every transport version cited under src/mesh must read `{TRANSPORT_CRATE} {version}`, with no git revision or release phrase:\n{}",
        wrong.join("\n")
    );
}

/// Every `[[package]]` block of `Cargo.lock`: name, version, the `source` line when there
/// is one (the workspace's own package has none) and the `dependencies = [...]` entries.
struct LockEntry {
    name: String,
    version: String,
    source: Option<String>,
    dependencies: Vec<String>,
}

fn lock_entries(lock: &str) -> Vec<LockEntry> {
    let field = |line: &str, key: &str| {
        line.strip_prefix(&format!("{key} = \""))
            .and_then(|rest| rest.strip_suffix('"'))
            .map(str::to_string)
    };
    let mut entries = Vec::new();
    let mut lines = lock.lines().peekable();
    while let Some(line) = lines.next() {
        if line != "[[package]]" {
            continue;
        }
        let mut name = None;
        let mut version = None;
        let mut source = None;
        let mut dependencies = Vec::new();
        while let Some(line) = lines.peek().copied() {
            if line == "[[package]]" {
                break;
            }
            lines.next();
            if let Some(found) = field(line, "name") {
                name = Some(found);
            } else if let Some(found) = field(line, "version") {
                version = Some(found);
            } else if let Some(found) = field(line, "source") {
                source = Some(found);
            } else if let Some(entry) = line
                .trim()
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix("\","))
            {
                dependencies.push(entry.to_string());
            }
        }
        entries.push(LockEntry {
            name: name.expect("every Cargo.lock package has a name"),
            version: version.expect("every Cargo.lock package has a version"),
            source,
            dependencies,
        });
    }
    entries
}

/// The one dependency line `Cargo.toml` has for `name`, whether it is written as a plain
/// `name = "x.y"` string or as an inline table carrying `version = "x.y"`.
fn cargo_toml_dependency_requirement(cargo_toml: &str, name: &str) -> String {
    let plain = format!("{name} = \"");
    let table = format!("{name} = {{");
    cargo_toml
        .lines()
        .find_map(|line| {
            if let Some(rest) = line.strip_prefix(&plain) {
                return rest.strip_suffix('"').map(str::to_string);
            }
            line.strip_prefix(&table).and_then(|rest| {
                rest.split_once("version = \"")
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(version, _)| version.to_string())
            })
        })
        .unwrap_or_else(|| panic!("Cargo.toml has no dependency line for `{name}`"))
}

/// The package name `Cargo.toml` declares for this crate, the only lock entry without a
/// `source`.
fn workspace_package_name(cargo_toml: &str) -> String {
    cargo_toml
        .split_once("[package]")
        .map(|(_, rest)| rest)
        .and_then(|rest| {
            rest.lines()
                .find_map(|line| line.strip_prefix("name = \""))
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .map(str::to_string)
        .expect("Cargo.toml [package] has a name")
}

/// Patches to the transport are published in the fork crate, never applied locally, so
/// nothing in the graph may come from anywhere but crates.io: every package `Cargo.lock`
/// resolves other than this crate itself carries the crates.io registry as its source (no
/// `git+`, no path, no alternate registry), and no cargo config file or `vendor/` tree sits
/// in the checkout to redirect a source behind the lockfile's back. This is the file-level
/// twin of the CI merge gate's `cargo metadata --locked` grep for `"source":"git+"`.
#[test]
fn every_lock_entry_but_the_crate_itself_resolves_from_crates_io_and_nothing_redirects_a_source() {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    let own = workspace_package_name(&cargo_toml);
    let entries = lock_entries(&read(repo_root().join("Cargo.lock")));
    assert!(
        entries.len() > 100,
        "Cargo.lock parsed into {} packages",
        entries.len()
    );
    let elsewhere: Vec<String> = entries
        .iter()
        .filter(|entry| entry.name != own)
        .filter(|entry| entry.source.as_deref() != Some(CRATES_IO))
        .map(|entry| {
            format!(
                "{} {} <- {}",
                entry.name,
                entry.version,
                entry
                    .source
                    .as_deref()
                    .unwrap_or("(no source: path dependency)")
            )
        })
        .collect();
    assert!(
        elsewhere.is_empty(),
        "every dependency must resolve from crates.io; `cargo install coyote-ai` sees nothing else:\n{}",
        elsewhere.join("\n")
    );
    assert_eq!(
        entries.iter().filter(|entry| entry.name == own).count(),
        1,
        "Cargo.lock carries the crate itself exactly once"
    );
    assert!(
        !repo_root().join("vendor").exists(),
        "a `vendor/` tree must not exist: vendored transport patches would be invisible to `cargo install`"
    );
    for name in [".cargo/config.toml", ".cargo/config"] {
        let path = repo_root().join(name);
        if !path.exists() {
            continue;
        }
        let text = read(&path);
        for forbidden in ["[source", "[patch", "replace-with", "paths = ["] {
            assert!(
                !text.contains(forbidden),
                "{name} must not carry `{forbidden}`: a source replacement would make the lockfile lie about where the transport comes from"
            );
        }
    }
}

/// The RNG the transport's constructors take is named through the fork's `rand_core`
/// re-export, so `Cargo.toml` has no `rand_core` entry and the lockfile shows no direct
/// edge from this crate to it, only the fork's one edge. `rmpv` still "moves together"
/// with the transport as the pin comment says, and that is a fact about the graph: its
/// `Value` sits in the transport's request signatures, so it exists exactly once in the
/// graph at the 1.3 line the fork pins, as a dependency of both the crate and the fork.
#[test]
fn rand_core_comes_through_the_fork_and_rmpv_follows_its_generation() {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    let own = workspace_package_name(&cargo_toml);
    let entries = lock_entries(&read(repo_root().join("Cargo.lock")));
    let find = |name: &str| {
        let found: Vec<&LockEntry> = entries.iter().filter(|entry| entry.name == name).collect();
        assert_eq!(found.len(), 1, "Cargo.lock resolves `{name}` exactly once");
        found[0]
    };
    let transport = find(TRANSPORT_CRATE);
    let coyote = find(&own);

    assert!(
        !cargo_toml
            .lines()
            .any(|line| line.starts_with("rand_core =") || line == "[dependencies.rand_core]"),
        "Cargo.toml must not depend on rand_core directly: the RNG is named through `rns_transport::rand_core`"
    );
    let rand_core_edges = |entry: &LockEntry| -> Vec<String> {
        entry
            .dependencies
            .iter()
            .filter(|dep| *dep == "rand_core" || dep.starts_with("rand_core "))
            .cloned()
            .collect()
    };
    assert_eq!(
        rand_core_edges(transport).len(),
        1,
        "`{TRANSPORT_CRATE}` depends on exactly one rand_core generation, the one it re-exports: {:?}",
        rand_core_edges(transport)
    );
    assert!(
        rand_core_edges(coyote).is_empty(),
        "`{own}` must reach rand_core only through the fork's re-export, not a direct edge: {:?}",
        rand_core_edges(coyote)
    );

    let rmpv_req = cargo_toml_dependency_requirement(&cargo_toml, "rmpv");
    let rmpv = find("rmpv");
    assert!(
        rmpv.version.starts_with(&format!("{rmpv_req}.")),
        "the one rmpv in the graph is `{}` but Cargo.toml pins `{rmpv_req}`",
        rmpv.version
    );
    for entry in [transport, coyote] {
        assert!(
            entry.dependencies.iter().any(|dep| dep == "rmpv"),
            "`{}` must depend on the single unqualified `rmpv` entry so `Value` is one type on both sides",
            entry.name
        );
    }
}

/// Text files Coyote ships or runs under `dir`, recursively: source, docs, scripts,
/// workflows and manifests. Binary fixtures are left alone.
fn text_files(dir: &Path, into: &mut Vec<PathBuf>) {
    const TEXT: [&str; 12] = [
        "rs", "md", "sh", "ps1", "py", "yaml", "yml", "toml", "tmpl", "txt", "json", "template",
    ];
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text_files(&path, into);
        } else if path
            .extension()
            .is_some_and(|ext| TEXT.iter().any(|t| ext == *t))
            || path.file_name().is_some_and(|name| name == "Dockerfile")
        {
            into.push(path);
        }
    }
}

/// Across everything that ships or runs (not just the five dependency documents and
/// `src/mesh`), the upstream crate is named only as the fork's origin, and the retired pin
/// is cited nowhere: no git revision, no transport version other than the one `Cargo.toml`
/// holds. A stale `0.12.0` in a README or a workflow is exactly what a bump leaves behind.
#[test]
fn no_shipped_file_names_the_upstream_transport_as_the_dependency_or_cites_the_retired_pin() {
    let cargo_toml = read(repo_root().join("Cargo.toml"));
    let version = cargo_toml_dependency_version(&cargo_toml, TRANSPORT_CRATE);
    let cited = Regex::new(
        r"(?<![\w-])`?((?:coyote-rns|reticulum-rs)-transport|rns-transport)`? v?(\d+\.\d+\.\d+)",
    )
    .unwrap();
    let git_rev = Regex::new(r"\b(?:rev|commit) [0-9a-f]{7,40}\b").unwrap();
    let mut files = vec![
        repo_root().join("README.md"),
        repo_root().join("Cargo.toml"),
        repo_root().join("Dockerfile"),
        repo_root().join("config.example.yaml"),
    ];
    for dir in ["src", "tests", "scripts", "deployment", ".github", "assets"] {
        text_files(&repo_root().join(dir), &mut files);
    }
    let mut wrong = Vec::new();
    let mut upstream_mentions = 0;
    for path in &files {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let file = path
            .strip_prefix(repo_root())
            .unwrap()
            .display()
            .to_string();
        for paragraph in text.split("\n\n") {
            if paragraph.contains(UPSTREAM_TRANSPORT_CRATE) {
                upstream_mentions += 1;
                if !paragraph.contains("fork") {
                    wrong.push(format!(
                        "{file}: names {UPSTREAM_TRANSPORT_CRATE} without calling it the fork's origin:\n{}",
                        paragraph.trim()
                    ));
                }
            }
        }
        for (at, run) in folded_comment_runs(&text) {
            for found in cited.captures_iter(&run) {
                let found = found.unwrap();
                let name = found.get(1).unwrap().as_str();
                let cited_version = found.get(2).unwrap().as_str();
                if name != TRANSPORT_CRATE || cited_version != version {
                    wrong.push(format!("{file}:{at}: cites {name} {cited_version}"));
                }
            }
            if run.contains("transport")
                && let Some(found) = git_rev.find(&run).unwrap()
            {
                wrong.push(format!(
                    "{file}:{at}: cites a transport git revision: {}",
                    found.as_str()
                ));
            }
        }
    }
    assert!(
        upstream_mentions > 0,
        "the sweep saw the fork-origin paragraphs, so it is reading the right files"
    );
    assert!(
        wrong.is_empty(),
        "the upstream transport may be named only as the fork's origin and the transport version only as `{TRANSPORT_CRATE} {version}`:\n{}",
        wrong.join("\n")
    );
}

/// The interop verification record says which host it was taken on and keeps the Python
/// reference pinned where the harness pins it: the two commits in the README's table are
/// the ones `setup.sh` checks out and `Reference::spawn` re-checks, and the RNS release
/// named in the record is the one the root Dockerfile installs.
#[test]
fn the_interop_record_names_its_host_and_its_python_pins_match_the_harness() {
    let readme = read(scripts_dir().join("mesh-interop").join("README.md"));
    let record = readme
        .split_once("### Verification record")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split_once("\n## ").map(|(record, _)| record))
        .expect("scripts/mesh-interop/README.md has a `### Verification record` section");
    let host = Regex::new(
        r"Last verified \d{4}-\d{2}-\d{2}\b[\s\S]*Row 1 was taken on \d{4}-\d{2}-\d{2} in [^(]*\((Linux|macOS|Windows)\)",
    )
    .unwrap();
    assert!(
        host.is_match(record).unwrap(),
        "the verification record must open with `Last verified <date>` and say `Row 1 was taken on <date> in <place> (<Linux|macOS|Windows>)`"
    );
    let rns = dockerfile_rns_version();
    assert!(
        record.contains(&format!("RNS `{rns}`")),
        "the record must name the Python side at RNS `{rns}`, the release the root Dockerfile installs"
    );
    let table_pin = |repo: &str| -> String {
        let row = Regex::new(&format!(
            r"\| https://github\.com/markqvist/{repo} \| `([0-9a-f]{{40}})` \|"
        ))
        .unwrap();
        row.captures(&readme)
            .unwrap()
            .unwrap_or_else(|| {
                panic!("the README pins table has a {repo} row with a 40-hex commit")
            })
            .get(1)
            .unwrap()
            .as_str()
            .to_string()
    };
    let setup = read(scripts_dir().join("mesh-interop").join("setup.sh"));
    let harness = read(
        repo_root()
            .join("src")
            .join("mesh")
            .join("conformance")
            .join("interop.rs"),
    );
    for (repo, var) in [("Reticulum", "RETICULUM_PIN"), ("LXMF", "LXMF_PIN")] {
        let pin = table_pin(repo);
        assert!(
            setup.contains(&format!("{var}=\"{pin}\"")),
            "setup.sh must pin {repo} at the README's `{pin}`"
        );
        assert!(
            harness.contains(&format!("const {var}: &str = \"{pin}\";")),
            "src/mesh/conformance/interop.rs must re-check {repo} at the README's `{pin}`"
        );
    }
}

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "coyote-scripts-pins-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::write(path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn wait_for_text(path: &Path, needle: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[cfg(unix)]
fn sigterm(child: &std::process::Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -TERM {} failed", child.id());
}

/// A stand-in for `coyote --repl` that mesh_peer.py can drive. Each prompt ends
/// with the cursor position query reedline sends, and the answer arrives ahead
/// of the typed line. `list` shows a peer only from its second call on, and
/// `ask <text>` posts the text to its config's api_base and prints the answer.
/// It logs its start, the api_base, display_name and rnsd lines of its config,
/// whether its model still answered when it quit, and its exit, to `@LOG@`.
#[cfg(unix)]
const FAKE_REPL: &str = r##"#!/bin/bash
log='@LOG@'
[ "$1" = --repl ] || exit 64
echo "coyote started" >> "$log"
grep -E 'api_base|display_name|rnsd:' "$COYOTE_CONFIG_DIR/config.yaml" 2> /dev/null | sed 's/^/peer: /' >> "$log"
api_base="$(sed -n "s/^ *api_base: '\(.*\)'$/\1/p" "$COYOTE_CONFIG_DIR/config.yaml" 2> /dev/null)"
stty -echo
session=
lists=0
while :; do
  printf '> \033[6n'
  IFS= read -r -d R _ || exit 0
  IFS= read -r line || exit 0
  case "$line" in
    ".session "*) session="${line#.session }"; echo "in session $session" ;;
    ".mesh on --yes") echo "Joined the mesh as you / $session (0a1b2c3d); .mesh help shows the verbs" ;;
    list)
      lists=$((lists + 1))
      if [ "$lists" -lt 2 ]; then echo "nobody yet"; else echo "5e6f7a8b ada"; fi
      ;;
    "greet "*) echo "hello to ${line#greet }" ;;
    "ask "*)
      curl -s "$api_base/chat/completions" -d "{\"messages\": [{\"role\": \"user\", \"content\": \"${line#ask }\"}]}"
      echo
      ;;
    .exit)
      if curl -s "$api_base/models" > /dev/null 2>&1; then echo "model up at exit" >> "$log"; fi
      echo "coyote exit" >> "$log"; echo "left the mesh"; exit 0
      ;;
    *) echo "said $line" ;;
  esac
done
"##;

/// Starts mesh_peer.py on the fake REPL with a peer object of session `ben`
/// and the given steps. The REPL logs to `repl.log` and the peer to `peer.log`
/// in the returned dir.
#[cfg(unix)]
fn spawn_mesh_peer(steps: &str) -> (TempDir, std::process::Child) {
    let dir = TempDir::new("mesh-peer");
    let binary = dir.0.join("coyote");
    let repl_log = dir.0.join("repl.log").display().to_string();
    write_executable(&binary, &FAKE_REPL.replace("@LOG@", &repl_log));
    let scenario = dir.0.join("scenario.json");
    fs::write(
        &scenario,
        format!(r#"{{"peer": {{"session": "ben", "steps": {steps}}}}}"#),
    )
    .unwrap();
    let child = Command::new("python3")
        .arg(scripts_dir().join("record-demos").join("mesh_peer.py"))
        .arg("--binary")
        .arg(&binary)
        .arg("--dir")
        .arg(dir.0.join("peer"))
        .arg("--scenario")
        .arg(&scenario)
        .arg("--log")
        .arg(dir.0.join("peer.log"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start mesh_peer.py");
    (dir, child)
}

#[cfg(unix)]
#[test]
fn mesh_peer_resends_until_a_match_fills_captured_names_and_quits_on_sigterm() {
    let (dir, child) = spawn_mesh_peer(
        r#"[
            {"until": "list", "expect": "(?P<who>[0-9a-f]{8}) ada", "timeout_s": 20},
            {"send": "greet {who}"},
            {"expect": "hello to 5e6f7a8b"}
        ]"#,
    );
    let log = dir.0.join("peer.log");
    let finished = wait_for_text(&log, "mesh_peer: steps done", Duration::from_secs(60));
    sigterm(&child);
    let out = child.wait_with_output().expect("wait for mesh_peer.py");
    let text = read(&log);
    assert!(
        finished,
        "mesh_peer.py never finished its steps: {out:?}\n{text}"
    );
    assert!(
        out.status.success(),
        "mesh_peer.py failed after SIGTERM: {out:?}\n{text}"
    );
    assert!(
        text.ends_with("\ndone\n"),
        "the peer log must end with the done line record.sh checks for:\n{text}"
    );
    assert_eq!(
        text.matches("mesh_peer: send \"list\"").count(),
        2,
        "until must type its line again while the output does not match, and stop once it does:\n{text}"
    );
    assert!(
        text.contains("mesh_peer: send \"greet 5e6f7a8b\""),
        "a named group an expect captured must fill {{who}} in a later line:\n{text}"
    );
    assert!(
        read(dir.0.join("repl.log")).contains("coyote exit"),
        "SIGTERM must end the session with .exit, which leaves the mesh"
    );
}

#[cfg(unix)]
#[test]
fn mesh_peer_exits_1_without_a_done_line_when_a_step_cannot_finish() {
    for (steps, reason) in [
        (
            r#"[{"expect": "never printed", "timeout_s": 1}]"#,
            "no 'never printed' in 1s",
        ),
        (
            r#"[{"send": "greet {nobody}"}]"#,
            "names {nobody}, which no expect captured",
        ),
    ] {
        let (dir, child) = spawn_mesh_peer(steps);
        let out = child.wait_with_output().expect("wait for mesh_peer.py");
        let text = read(dir.0.join("peer.log"));
        assert_eq!(out.status.code(), Some(1), "{steps}: {out:?}\n{text}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{steps} must fail naming why ({reason}): {out:?}"
        );
        assert!(
            !text.contains("\ndone\n"),
            "{steps} must leave no done line:\n{text}"
        );
    }
    let (dir, child) = spawn_mesh_peer(r#"[{"expect": "never printed", "timeout_s": 60}]"#);
    let log = dir.0.join("peer.log");
    let waiting = wait_for_text(
        &log,
        "mesh_peer: expect \"never printed\"",
        Duration::from_secs(30),
    );
    sigterm(&child);
    let out = child.wait_with_output().expect("wait for mesh_peer.py");
    let text = read(&log);
    assert!(
        waiting,
        "mesh_peer.py never reached its step: {out:?}\n{text}"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "a SIGTERM before the steps finished must fail: {out:?}\n{text}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("stopped while waiting for 'never printed'"),
        "an early SIGTERM must say which step it cut short: {out:?}"
    );
    assert!(
        !text.contains("\ndone\n"),
        "an early SIGTERM must leave no done line:\n{text}"
    );
}

#[cfg(unix)]
#[test]
fn mesh_peer_refuses_a_malformed_step_before_starting_coyote() {
    for (steps, reason) in [
        (
            r#"[{"until": "list"}]"#,
            r#"peer step 1 {"until": "list"}: an until step needs an expect"#,
        ),
        (
            r#"[{"send": "wave"}, {"expect": "("}]"#,
            "peer step 2 {\"expect\": \"(\"}: expect is not a valid regex",
        ),
        (
            r#"[{"send": "wave", "timeout_s": 2}]"#,
            "send steps do not take timeout_s",
        ),
        (
            r#"[{"expect": "x", "timeout_s": 0}]"#,
            "timeout_s must be a positive number",
        ),
        (r#"[{"sleep_s": 1}]"#, "has none of send, expect or until"),
    ] {
        let (dir, child) = spawn_mesh_peer(steps);
        let out = child.wait_with_output().expect("wait for mesh_peer.py");
        let text = read(dir.0.join("peer.log"));
        assert_eq!(out.status.code(), Some(1), "{steps}: {out:?}\n{text}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{steps} must fail naming why ({reason}): {out:?}"
        );
        assert!(
            text.contains("mesh_peer: failed: ") && text.contains(reason),
            "{steps} must log why it failed:\n{text}"
        );
        assert!(
            !text.contains("\ndone\n"),
            "{steps} must leave no done line:\n{text}"
        );
        assert!(
            !fs::read_to_string(dir.0.join("repl.log"))
                .unwrap_or_default()
                .contains("coyote started"),
            "{steps} must be refused before Coyote starts"
        );
    }
}

/// Logs how it was called and the filmed session's mesh block, waits for the
/// peer to finish or fail its steps when there is one, and leaves the screen
/// log, text dump and gif a real recording would. When the peer has a mock
/// model, it logs that mock's port, pid and whether its log exists.
#[cfg(unix)]
const STUB_VHS: &str = r#"#!/bin/bash
log='@LOG@'
echo "vhs $*" >> "$log"
grep -A2 '^mesh:' /tmp/demo/.config/coyote/config.yaml | sed 's/^/filmed: /' >> "$log"
if [ -d /tmp/demo/.demo/peer ]; then
  for _ in $(seq 300); do
    grep -qE '^mesh_peer: (steps done|failed)' /tmp/demo/.demo/peer.log 2> /dev/null && break
    sleep 0.1
  done
fi
if [ -s /tmp/demo/.demo/peer/port ]; then
  echo "peer mock port $(cat /tmp/demo/.demo/peer/port)" >> "$log"
  echo "peer mock pid $(pgrep -f 'mock_llm.py --scenario /tmp/demo/.demo/peer/' | head -n 1)" >> "$log"
  if [ -f /tmp/demo/.demo/peer/mock.log ]; then echo "peer mock log" >> "$log"; fi
fi
echo 'the demo session' > /tmp/demo/.demo/screen.log
echo 'the demo session' > demo.txt
printf 'GIF89a' > demo.gif
"#;

/// Listens on the shared instance port of the config it is given until
/// SIGTERM, logging its arguments, that port, whatever its config lists under
/// [interfaces], and its stop.
#[cfg(unix)]
const STUB_RNSD: &str = r#"#!/usr/bin/env python3
import os, re, signal, socket, sys
log = open("@LOG@", "a", buffering=1)
config_dir = sys.argv[sys.argv.index("--config") + 1]
with open(os.path.join(config_dir, "config"), encoding="utf-8") as f:
    config = f.read()
port = re.search(r"shared_instance_port = (\d+)", config).group(1)
log.write(f"rnsd {' '.join(sys.argv[1:])}\n")
log.write(f"rnsd port {port}\n")
log.write(f"rnsd interfaces {config.split('[interfaces]', 1)[1].strip()!r}\n")
sock = socket.socket()
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.bind(("127.0.0.1", int(port)))
sock.listen()

def stop(*_):
    log.write("rnsd stopped\n")
    sys.exit(0)

signal.signal(signal.SIGTERM, stop)
while True:
    signal.pause()
"#;

/// One tape per case, each with the scenario that selects it.
#[cfg(unix)]
const RECORDER_TAPES: [(&str, &str); 8] = [
    ("plain", r#"{"replies": []}"#),
    (
        "mesh--peer",
        r#"{"replies": [], "peer": {"steps": [{"send": "wave"}, {"expect": "said wave"}]}}"#,
    ),
    (
        "mesh--peer-model",
        r#"{"replies": [], "peer": {"replies": [{"match": "hello", "text": "hi from the model"}],
            "steps": [{"send": "ask hello"}, {"expect": "hi from the model"}]}}"#,
    ),
    (
        "mesh--peer-unused",
        r#"{"replies": [], "peer": {"replies": [{"match": "hello", "text": "hi from the model"}],
            "steps": [{"send": "wave"}, {"expect": "said wave"}]}}"#,
    ),
    (
        "mesh--own-mesh",
        r#"{"replies": [], "config": "mesh:\n  enabled: true\n", "peer": {"steps": []}}"#,
    ),
    (
        "mesh--leaky-peer",
        r#"{"replies": [], "peer": {"steps": [{"send": "api_key"}]}}"#,
    ),
    (
        "mesh--stalled-peer",
        r#"{"replies": [], "peer": {"steps": [{"expect": "never printed", "timeout_s": 1}]}}"#,
    ),
    ("broken", r#"{"replies": [], "peer": {"#),
];

/// A copy of scripts/record-demos holding only the RECORDER_TAPES, with the
/// fake REPL as its release binary and stubs for the tools record.sh needs.
/// Every stub logs to one file, read back after each run. Dropping it also
/// removes /tmp/demo when that did not exist before.
#[cfg(unix)]
struct RecorderTree {
    root: TempDir,
    log: PathBuf,
    owns_demo: bool,
}

#[cfg(unix)]
impl RecorderTree {
    fn new() -> Self {
        let owns_demo = !Path::new("/tmp/demo").exists();
        let root = TempDir::new("recorder");
        let log = root.0.join("stub.log");
        let log_text = log.display().to_string();
        let demos = root.0.join("scripts").join("record-demos");
        for dir in [
            demos.join("tapes"),
            demos.join("scenarios"),
            root.0.join("target").join("release"),
            root.0.join("tools"),
            root.0.join("rnsd"),
            root.0.join("wiki"),
            root.0.join("home"),
            root.0.join("tmp"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in [
            "record.sh",
            "leak_scan.sh",
            "mock_llm.py",
            "mesh_peer.py",
            "settings.tape",
        ] {
            let from = scripts_dir().join("record-demos").join(name);
            fs::copy(&from, demos.join(name))
                .unwrap_or_else(|e| panic!("copy {}: {e}", from.display()));
        }
        for (tape, scenario) in RECORDER_TAPES {
            fs::write(
                demos.join("tapes").join(format!("{tape}.tape")),
                "Output demo.gif\n",
            )
            .unwrap();
            fs::write(
                demos.join("scenarios").join(format!("{tape}.json")),
                scenario,
            )
            .unwrap();
        }
        write_executable(
            &root.0.join("target").join("release").join("coyote"),
            &FAKE_REPL.replace("@LOG@", &log_text),
        );
        // A wrapper rather than the dir python3 is in, which may hold a real
        // rnsd too.
        let python = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("python3 on PATH");
        let python = String::from_utf8(python.stdout).unwrap();
        let tools = root.0.join("tools");
        write_executable(
            &tools.join("python3"),
            &format!("#!/bin/sh\nexec '{}' \"$@\"\n", python.trim()),
        );
        write_executable(&tools.join("hostname"), "#!/bin/sh\necho wombathost\n");
        for tool in ["ttyd", "ffmpeg", "gifsicle"] {
            write_executable(&tools.join(tool), "#!/bin/sh\nexit 0\n");
        }
        write_executable(&tools.join("vhs"), &STUB_VHS.replace("@LOG@", &log_text));
        write_executable(
            &root.0.join("rnsd").join("rnsd"),
            &STUB_RNSD.replace("@LOG@", &log_text),
        );
        Self {
            root,
            log,
            owns_demo,
        }
    }

    /// Runs record.sh on `tape` under a clean env and returns its output and
    /// what the stubs logged. A failed run's dir under /tmp is removed.
    fn record(&self, tape: &str, with_rnsd: bool) -> (Output, String) {
        let _ = fs::remove_file(&self.log);
        let mut path = self.root.0.join("tools").display().to_string();
        if with_rnsd {
            path = format!("{path}:{}", self.root.0.join("rnsd").display());
        }
        let out = Command::new("/bin/bash")
            .arg(
                self.root
                    .0
                    .join("scripts")
                    .join("record-demos")
                    .join("record.sh"),
            )
            .arg("--wiki")
            .arg(self.root.0.join("wiki"))
            .arg(tape)
            .env_clear()
            .env("PATH", format!("{path}:/usr/bin:/bin:/usr/sbin:/sbin"))
            .env("HOME", self.root.0.join("home"))
            .env("USER", "quokkauser")
            .env("TMPDIR", self.root.0.join("tmp"))
            .output()
            .expect("run record.sh");
        for line in String::from_utf8_lossy(&out.stderr).lines() {
            if let Some(run) = line
                .strip_prefix("record.sh: left ")
                .and_then(|rest| rest.strip_suffix(" for inspection"))
            {
                let _ = fs::remove_dir_all(run);
            }
        }
        (out, fs::read_to_string(&self.log).unwrap_or_default())
    }
}

#[cfg(unix)]
impl Drop for RecorderTree {
    fn drop(&mut self) {
        if self.owns_demo {
            let _ = fs::remove_dir_all("/tmp/demo");
        }
    }
}

/// One test, because record.sh records in the fixed /tmp/demo and the cases
/// cannot share it.
#[cfg(unix)]
#[test]
fn record_sh_films_a_peer_scenario_on_its_own_rnsd_and_a_plain_one_as_before() {
    assert!(
        !Path::new("/tmp/demo").exists(),
        "/tmp/demo exists, and record.sh needs it free; finish or remove the recording that left it"
    );
    let tree = RecorderTree::new();
    let stderr = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();

    let (out, log) = tree.record("mesh--peer", false);
    assert_eq!(
        stderr(&out),
        "record.sh: rnsd is not on PATH for mesh--peer; bash scripts/mesh-relay.sh --no-service installs it\n",
        "a peer scenario must need rnsd before anything starts: {out:?}"
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        log.is_empty(),
        "nothing may start before the rnsd check:\n{log}"
    );

    let (out, log) = tree.record("broken", true);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stderr(&out).contains("scenarios/broken.json is not valid JSON"),
        "a scenario that is not JSON must stop the run naming it, not read as one without a peer: {out:?}"
    );
    assert!(
        log.is_empty(),
        "nothing may start for a broken scenario:\n{log}"
    );

    let (out, log) = tree.record("mesh--own-mesh", true);
    assert_eq!(
        stderr(&out),
        "record.sh: the scenario of mesh tape mesh--own-mesh sets mesh: in its config, which would take its sessions off the demo rnsd; drop it\n",
        "a peer scenario must not replace the recorder's mesh block: {out:?}"
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        log.is_empty(),
        "nothing may start for a peer scenario with its own mesh block:\n{log}"
    );

    let (out, log) = tree.record("plain", false);
    assert!(
        out.status.success(),
        "a scenario without a peer must record with no rnsd on PATH: {out:?}\n{log}"
    );
    assert!(log.contains("vhs "), "vhs never ran:\n{log}");
    for absent in ["rnsd", "peer: ", "peer mock", "filmed: ", "coyote "] {
        assert!(
            !log.contains(absent),
            "a scenario without a peer must start no rnsd or peer and add no mesh block ({absent}):\n{log}"
        );
    }
    assert!(tree.root.0.join("wiki/images/tui/demo.gif").is_file());

    let (out, log) = tree.record("mesh--peer", true);
    assert!(
        out.status.success(),
        "the peer scenario failed: {out:?}\n{log}"
    );
    let port = log
        .lines()
        .find_map(|line| line.strip_prefix("rnsd port "))
        .unwrap_or_else(|| panic!("rnsd never started:\n{log}"));
    for line in [
        "rnsd --config /tmp/demo/.demo/rnsd".to_string(),
        "rnsd interfaces ''".to_string(),
        format!("filmed:   rnsd: {{port: {port}}}"),
        "filmed:   display_name: \"ada\"".to_string(),
        format!("peer:   rnsd: {{port: {port}}}"),
        "peer:   display_name: \"ben\"".to_string(),
        "peer:     api_base: 'http://127.0.0.1:1/v1'".to_string(),
    ] {
        assert!(
            log.lines().any(|logged| logged == line),
            "the stubs never logged `{line}`:\n{log}"
        );
    }
    let at = |needle: &str| {
        log.lines()
            .position(|logged| logged == needle)
            .unwrap_or_else(|| panic!("the stubs never logged `{needle}`:\n{log}"))
    };
    assert!(
        at("coyote exit") < at("rnsd stopped"),
        "the peer must leave the mesh before rnsd stops:\n{log}"
    );
    assert!(tree.root.0.join("wiki/images/mesh/tui-demo.gif").is_file());

    let (out, log) = tree.record("mesh--peer-model", true);
    assert!(
        out.status.success(),
        "the peer scenario with replies failed: {out:?}\n{log}"
    );
    let mock_port = log
        .lines()
        .find_map(|line| line.strip_prefix("peer mock port "))
        .unwrap_or_else(|| panic!("the peer's mock never reported its port:\n{log}"));
    for line in [
        "peer mock log".to_string(),
        format!("peer:     api_base: 'http://127.0.0.1:{mock_port}/v1'"),
    ] {
        assert!(
            log.lines().any(|logged| logged == line),
            "the stubs never logged `{line}`:\n{log}"
        );
    }
    let at = |needle: &str| {
        log.lines()
            .position(|logged| logged == needle)
            .unwrap_or_else(|| panic!("the stubs never logged `{needle}`:\n{log}"))
    };
    assert!(
        at("model up at exit") < at("coyote exit"),
        "the peer's mock must outlive the peer:\n{log}"
    );
    let mock_pid = log
        .lines()
        .find_map(|line| line.strip_prefix("peer mock pid "))
        .filter(|pid| !pid.is_empty())
        .unwrap_or_else(|| panic!("the peer's mock pid was never logged:\n{log}"));
    let alive = Command::new("kill")
        .args(["-0", mock_pid])
        .stderr(Stdio::null())
        .status()
        .expect("run kill");
    assert!(
        !alive.success(),
        "the peer's mock {mock_pid} outlived the tape"
    );

    let (out, log) = tree.record("mesh--peer-unused", true);
    assert_eq!(out.status.code(), Some(1), "{out:?}\n{log}");
    assert!(
        stderr(&out).contains("mesh--peer-unused's peer left scripted replies unused"),
        "the peer's mock log must be checked like the filmed session's: {out:?}"
    );

    let (out, log) = tree.record("mesh--leaky-peer", true);
    assert_eq!(out.status.code(), Some(1), "{out:?}\n{log}");
    assert!(
        stderr(&out).contains("mesh--leaky-peer/peer.txt shows: api_key"),
        "the peer's log must be leak-scanned: {out:?}"
    );
    assert!(
        log.contains("rnsd stopped"),
        "rnsd outlived the tape:\n{log}"
    );

    let (out, log) = tree.record("mesh--stalled-peer", true);
    assert_eq!(out.status.code(), Some(1), "{out:?}\n{log}");
    assert!(
        stderr(&out).contains("the demo peer of mesh--stalled-peer did not finish its steps"),
        "a peer log without its done line must fail the tape: {out:?}"
    );
    assert!(
        log.contains("rnsd stopped"),
        "rnsd outlived the tape:\n{log}"
    );
    assert!(
        !Path::new("/tmp/demo").exists(),
        "record.sh left /tmp/demo behind"
    );
}
