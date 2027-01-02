use super::*;
use crate::config::rns_block::Setting;
use crate::mesh::test_support::TempDir;
use std::collections::VecDeque;
use std::fs;
use std::sync::Mutex;

const RELAY_SH: &str = include_str!("../../../scripts/mesh-relay.sh");
const RELAY_PS1: &str = include_str!("../../../scripts/mesh-relay.ps1");

/// A dir with a space and a `'`, which every quoting layer must carry.
const SPACED_DIR: &str = "/home/ada/rns 'dir'/.reticulum";
const WINDOWS_DIR: &str = "C:\\Users\\Ada O'Hara\\.reticulum";

enum Reply {
    Answer(ToolOutput),
    Spawn(io::ErrorKind),
    Hang,
}

fn answer(code: i32, stdout: impl Into<String>, stderr: &str) -> Reply {
    Reply::Answer(ToolOutput {
        code: Some(code),
        stdout: stdout.into(),
        stderr: stderr.to_string(),
    })
}

/// Answers each call with the next scripted reply after checking it is the expected call
/// line, with an `-EncodedCommand` argument shown decoded, and records each call's env.
struct ScriptedTools {
    script: Mutex<VecDeque<(String, Reply)>>,
    envs: Mutex<Vec<Vec<(String, String)>>>,
}

impl ScriptedTools {
    fn new(script: impl IntoIterator<Item = (String, Reply)>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            envs: Mutex::new(Vec::new()),
        }
    }

    fn envs(&self) -> Vec<Vec<(String, String)>> {
        self.envs.lock().unwrap().clone()
    }

    fn assert_done(&self) {
        let left: Vec<String> = self
            .script
            .lock()
            .unwrap()
            .iter()
            .map(|(call, _)| call.clone())
            .collect();
        assert!(left.is_empty(), "calls never made: {left:?}");
    }
}

#[async_trait]
impl ServiceTools for ScriptedTools {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> io::Result<ToolOutput> {
        let call = call_line(program, args);
        self.envs.lock().unwrap().push(
            env.iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        );
        let (expected, reply) = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unscripted call: {call}"));
        assert_eq!(call, expected);
        match reply {
            Reply::Answer(output) => Ok(output),
            Reply::Spawn(kind) => Err(io::Error::from(kind)),
            Reply::Hang => std::future::pending().await,
        }
    }
}

fn call_line(program: &str, args: &[&str]) -> String {
    let mut words = vec![program.to_string()];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        words.push(arg.to_string());
        if *arg == "-EncodedCommand" {
            words.push(decoded(args.next().unwrap()));
        }
    }
    words.join(" ")
}

fn decoded(encoded: &str) -> String {
    let bytes = STANDARD.decode(encoded).unwrap();
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).unwrap()
}

fn call(line: &str, reply: Reply) -> (String, Reply) {
    (line.to_string(), reply)
}

/// Answers each poll with the next scripted list, and the last one forever after.
struct ScriptedProbe {
    answers: Mutex<VecDeque<Option<Vec<InterfaceHosts>>>>,
    polls: Mutex<Vec<Instant>>,
}

impl ScriptedProbe {
    fn new(answers: impl IntoIterator<Item = Option<Vec<InterfaceHosts>>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            polls: Mutex::new(Vec::new()),
        }
    }

    fn polls(&self) -> usize {
        self.polls.lock().unwrap().len()
    }
}

#[async_trait]
impl InterfaceProbe for ScriptedProbe {
    async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
        self.polls.lock().unwrap().push(Instant::now());
        let mut answers = self.answers.lock().unwrap();
        if answers.len() > 1 {
            answers.pop_front().unwrap()
        } else {
            answers.front().cloned().flatten()
        }
    }
}

fn interface(short_name: &str, online: bool) -> InterfaceHosts {
    InterfaceHosts {
        name: format!("TCPInterface[{short_name}/hub.example.net:4242]"),
        short_name: short_name.to_string(),
        kind: "TCPClientInterface".to_string(),
        hosts: None,
        online,
        spawned: false,
    }
}

fn add(name: &str) -> Change {
    Change::Add {
        name: name.to_string(),
        settings: Vec::new(),
    }
}

fn remove(name: &str) -> Change {
    Change::Remove {
        name: name.to_string(),
    }
}

fn systemd() -> Service {
    Service {
        kind: ServiceKind::SystemdUser,
        config_dir: PathBuf::from(SPACED_DIR),
    }
}

fn launchd(dir: &str) -> Service {
    Service {
        kind: ServiceKind::LaunchdAgent {
            domain: "gui/501".to_string(),
        },
        config_dir: PathBuf::from(dir),
    }
}

fn scheduled_task(dir: &str) -> Service {
    Service {
        kind: ServiceKind::ScheduledTask,
        config_dir: PathBuf::from(dir),
    }
}

/// The body of the shell function or PowerShell function opened by `opening`, up to the
/// first line that is exactly `}`.
fn function_body<'a>(script: &'a str, opening: &str) -> Vec<&'a str> {
    script
        .lines()
        .skip_while(|line| *line != opening)
        .skip(1)
        .take_while(|line| *line != "}")
        .collect()
}

#[test]
fn the_service_names_match_the_relay_scripts() {
    let sh: Vec<&str> = RELAY_SH.lines().collect();
    assert!(sh.contains(&format!("SERVICE_NAME=\"{SYSTEMD_UNIT}\"").as_str()));
    assert!(sh.contains(&format!("LAUNCHD_LABEL=\"{LAUNCHD_LABEL}\"").as_str()));
    let ps1: Vec<&str> = RELAY_PS1.lines().collect();
    assert!(ps1.contains(&format!("$TaskName = '{SCHEDULED_TASK}'").as_str()));
}

#[test]
fn the_restart_commands_match_the_relay_scripts() {
    let echoed: Vec<String> = function_body(RELAY_SH, "restart_command() {")
        .iter()
        .filter_map(|line| line.trim().strip_prefix("echo \""))
        .map(|line| {
            line.trim_end_matches('"')
                .replace("$(id -u)", "501")
                .replace("$LAUNCHD_LABEL", LAUNCHD_LABEL)
                .replace("$SERVICE_NAME", SYSTEMD_UNIT)
        })
        .collect();
    assert_eq!(
        echoed,
        [
            launchd(SPACED_DIR).restart_command(),
            systemd().restart_command()
        ]
    );

    let template = function_body(RELAY_PS1, "function Get-RestartCommand {")
        .iter()
        .find_map(|line| line.trim().strip_prefix("return \""))
        .unwrap()
        .strip_suffix('"')
        .unwrap();
    let doubled = WINDOWS_DIR.replace('\'', "''");
    let script_line = template
        .replace("$TaskName", SCHEDULED_TASK)
        .replace("$dir", &doubled)
        .replace("`$", "$")
        .replace("`\"", "\"");
    assert_eq!(script_line, scheduled_task(WINDOWS_DIR).restart_command());
}

#[test]
fn the_service_definitions_the_scripts_write_parse_to_their_config_dir() {
    let unit: Vec<&str> = function_body(RELAY_SH, "systemd_unit_text() {")
        .into_iter()
        .skip_while(|line| *line != "  cat <<EOF")
        .skip(1)
        .take_while(|line| *line != "EOF")
        .collect();
    let unit = unit
        .join("\n")
        .replace("$RNSD", "/home/ada/.local/bin/rnsd")
        .replace("$RNS_DIR", SPACED_DIR);
    assert!(unit.contains("ExecStart="), "{unit}");
    assert_eq!(unit_config_dir(&unit), Some(PathBuf::from(SPACED_DIR)));

    let action = function_body(RELAY_PS1, "function Get-TaskActionArgument {")
        .iter()
        .find_map(|line| line.trim().strip_prefix("return \""))
        .unwrap()
        .strip_suffix('"')
        .unwrap()
        .replace("$script:RnsdCmd", "C:\\Users\\Ada\\bin\\rnsd.cmd")
        .replace(
            "$script:GuardDir",
            "C:\\Users\\Ada\\AppData\\Roaming\\coyote\\mesh\\rnsd-guard",
        )
        .replace("$script:RnsDir", WINDOWS_DIR)
        .replace("$script:LogFile", "C:\\Users\\Ada\\rnsd.log")
        .replace("`\"", "\"");
    assert_eq!(config_arg(&action), Some(PathBuf::from(WINDOWS_DIR)));

    assert_eq!(
        launchd_config_dir(&launchctl_print("running", SPACED_DIR)),
        Some(PathBuf::from(SPACED_DIR))
    );
}

/// `launchctl print` of the agent the relay script loads, trimmed to the lines around the
/// ones read, in the layout macOS prints it.
fn launchctl_print(state: &str, dir: &str) -> String {
    format!(
        "gui/501/com.coyote.rnsd = {{\n\
         \tactive count = 1\n\
         \tpath = /Users/ada/Library/LaunchAgents/com.coyote.rnsd.plist\n\
         \ttype = LaunchAgent\n\
         \tstate = {state}\n\
         \n\
         \tprogram = /Users/ada/.local/bin/rnsd\n\
         \targuments = {{\n\
         \t\t/Users/ada/.local/bin/rnsd\n\
         \t\t--config\n\
         \t\t{dir}\n\
         \t}}\n\
         \n\
         \tdefault environment = {{\n\
         \t\tPATH => /usr/bin:/bin:/usr/sbin:/sbin\n\
         \t}}\n\
         }}\n"
    )
}

/// The service manager's view on Linux: `systemctl show` with the unit written under
/// `tmp`, starting rnsd with `--config "<service_dir>"`.
fn systemd_show(tmp: &TempDir, state: &str, service_dir: &Path) -> (String, Reply) {
    let unit = tmp.path.join("coyote-rnsd.service");
    fs::write(
        &unit,
        format!(
            "[Service]\nExecStart=\"/usr/bin/rnsd\" --config \"{}\"\n",
            service_dir.display()
        ),
    )
    .unwrap();
    let shown = format!("ActiveState={state}\nFragmentPath={}\n", unit.display());
    call(SYSTEMD_SHOW, answer(0, shown, ""))
}

const SYSTEMD_SHOW: &str = "systemctl --user show coyote-rnsd --property=ActiveState,FragmentPath";

async fn detect_with(
    script: impl IntoIterator<Item = (String, Reply)>,
    platform: Platform,
    config_dir: &Path,
) -> Detection {
    let tools = ScriptedTools::new(script);
    let found = detect(&tools, platform, &config_dir.join("config")).await;
    tools.assert_done();
    found
}

fn linux_service(dir: &Path) -> Service {
    Service {
        kind: ServiceKind::SystemdUser,
        config_dir: dir.to_path_buf(),
    }
}

#[tokio::test]
async fn linux_finds_the_running_unit_that_reads_this_config() {
    let tmp = TempDir::new("restart-systemd-found");
    let found = [systemd_show(&tmp, "active", &tmp.path)];
    assert_eq!(
        detect_with(found, Platform::Linux, &tmp.path).await,
        Detection::Found(linux_service(&tmp.path))
    );
}

#[tokio::test]
async fn linux_without_the_unit_or_with_a_foreign_one_finds_no_service() {
    let tmp = TempDir::new("restart-systemd-none");
    let none = [call(
        SYSTEMD_SHOW,
        answer(0, "ActiveState=inactive\nFragmentPath=\n", ""),
    )];
    assert_eq!(
        detect_with(none, Platform::Linux, &tmp.path).await,
        Detection::NotFound(Unidentified::NoService)
    );

    let unit = tmp.path.join("other.service");
    fs::write(&unit, "[Service]\nExecStart=/usr/bin/rnsd\n").unwrap();
    let shown = format!("ActiveState=active\nFragmentPath={}\n", unit.display());
    let foreign = [call(SYSTEMD_SHOW, answer(0, shown, ""))];
    assert_eq!(
        detect_with(foreign, Platform::Linux, &tmp.path).await,
        Detection::NotFound(Unidentified::NoService)
    );
}

#[tokio::test]
async fn linux_tells_a_stopped_unit_and_one_on_another_config() {
    let tmp = TempDir::new("restart-systemd-stopped");
    let stopped = [systemd_show(&tmp, "inactive", &tmp.path)];
    assert_eq!(
        detect_with(stopped, Platform::Linux, &tmp.path).await,
        Detection::NotFound(Unidentified::NotRunning(linux_service(&tmp.path)))
    );

    let elsewhere = tmp.path.join("elsewhere");
    let other = [systemd_show(&tmp, "active", &elsewhere)];
    assert_eq!(
        detect_with(other, Platform::Linux, &tmp.path).await,
        Detection::NotFound(Unidentified::OtherConfig(linux_service(&elsewhere)))
    );

    let trailing = PathBuf::from(format!("{}/", tmp.path.display()));
    let same = [systemd_show(&tmp, "active", &trailing)];
    assert_eq!(
        detect_with(same, Platform::Linux, &tmp.path).await,
        Detection::Found(linux_service(&trailing))
    );
}

#[tokio::test]
async fn linux_without_a_user_bus_says_systemd_did_not_answer() {
    let tmp = TempDir::new("restart-systemd-bus");
    let no_bus = [call(
        SYSTEMD_SHOW,
        answer(1, "", "Failed to connect to bus: No medium found\n"),
    )];
    assert_eq!(
        detect_with(no_bus, Platform::Linux, &tmp.path).await,
        Detection::NotFound(Unidentified::ManagerUnavailable {
            manager: "systemd",
            detail: "Failed to connect to bus: No medium found".to_string(),
            service: Some(linux_service(&tmp.path)),
        })
    );
}

const LAUNCHCTL_PRINT: &str = "launchctl print gui/501/com.coyote.rnsd";

fn uid() -> (String, Reply) {
    call("id -u", answer(0, "501\n", ""))
}

#[tokio::test]
async fn macos_finds_the_running_agent_that_reads_this_config() {
    let tmp = TempDir::new("restart-launchd-found");
    let dir = tmp.path.display().to_string();
    let printed = launchctl_print("running", &dir);
    let found = detect_with(
        [uid(), call(LAUNCHCTL_PRINT, answer(0, printed, ""))],
        Platform::MacOs,
        &tmp.path,
    )
    .await;
    assert_eq!(found, Detection::Found(launchd(&dir)));
}

#[tokio::test]
async fn macos_tells_an_unloaded_a_waiting_and_a_foreign_agent() {
    let tmp = TempDir::new("restart-launchd-states");
    let dir = tmp.path.display().to_string();
    let not_loaded = [
        uid(),
        call(
            LAUNCHCTL_PRINT,
            answer(
                113,
                "",
                "Could not find service \"com.coyote.rnsd\" in domain for user gui: 501\n",
            ),
        ),
    ];
    assert_eq!(
        detect_with(not_loaded, Platform::MacOs, &tmp.path).await,
        Detection::NotFound(Unidentified::NoService)
    );

    let waiting = launchctl_print("waiting", &dir);
    assert_eq!(
        detect_with(
            [uid(), call(LAUNCHCTL_PRINT, answer(0, waiting, ""))],
            Platform::MacOs,
            &tmp.path
        )
        .await,
        Detection::NotFound(Unidentified::NotRunning(launchd(&dir)))
    );

    let foreign = launchctl_print("running", SPACED_DIR);
    assert_eq!(
        detect_with(
            [uid(), call(LAUNCHCTL_PRINT, answer(0, foreign, ""))],
            Platform::MacOs,
            &tmp.path
        )
        .await,
        Detection::NotFound(Unidentified::OtherConfig(launchd(SPACED_DIR)))
    );
}

#[tokio::test]
async fn macos_without_a_user_id_says_launchd_did_not_answer() {
    let tmp = TempDir::new("restart-launchd-uid");
    assert_eq!(
        detect_with(
            [call("id -u", answer(0, "nobody\n", ""))],
            Platform::MacOs,
            &tmp.path
        )
        .await,
        Detection::NotFound(Unidentified::ManagerUnavailable {
            manager: "launchd",
            detail: "`id -u` printed 'nobody'".to_string(),
            service: None,
        })
    );
}

const TASK_QUERY: &str = "powershell.exe -NoProfile -NonInteractive -EncodedCommand $t = Get-ScheduledTask -TaskName 'Coyote rnsd' -ErrorAction SilentlyContinue; if ($t) { \"$($t.State)\"; $t.Actions | ForEach-Object { $_.Arguments } }";

fn task_answer(state: &str, dir: &str) -> (String, Reply) {
    let printed = format!(
        "{state}\r\n/c set \"PYTHONUNBUFFERED=1\" && \"C:\\Users\\Ada\\bin\\rnsd.cmd\" --config \"{dir}\" >> \"C:\\Users\\Ada\\rnsd.log\" 2>&1\r\n"
    );
    call(TASK_QUERY, answer(0, printed, ""))
}

#[tokio::test]
async fn windows_finds_the_running_task_that_reads_this_config_whatever_its_case() {
    let dir = Path::new(WINDOWS_DIR);
    let spelled = "c:/users/ada o'hara/.reticulum/";
    assert_eq!(
        detect_with([task_answer("Running", spelled)], Platform::Windows, dir).await,
        Detection::Found(scheduled_task(spelled))
    );
}

#[tokio::test]
async fn windows_tells_a_missing_a_ready_and_a_foreign_task() {
    let dir = Path::new(WINDOWS_DIR);
    assert_eq!(
        detect_with(
            [call(TASK_QUERY, answer(0, "\r\n", ""))],
            Platform::Windows,
            dir
        )
        .await,
        Detection::NotFound(Unidentified::NoService)
    );
    assert_eq!(
        detect_with([task_answer("Ready", WINDOWS_DIR)], Platform::Windows, dir).await,
        Detection::NotFound(Unidentified::NotRunning(scheduled_task(WINDOWS_DIR)))
    );
    let other = "D:\\rns";
    assert_eq!(
        detect_with([task_answer("Running", other)], Platform::Windows, dir).await,
        Detection::NotFound(Unidentified::OtherConfig(scheduled_task(other)))
    );
    assert_eq!(
        detect_with(
            [call(TASK_QUERY, Reply::Spawn(io::ErrorKind::NotFound))],
            Platform::Windows,
            dir
        )
        .await,
        Detection::NotFound(Unidentified::ManagerUnavailable {
            manager: "Task Scheduler",
            detail: io::Error::from(io::ErrorKind::NotFound).to_string(),
            service: None,
        })
    );
}

#[tokio::test]
async fn another_platform_runs_no_tool() {
    assert_eq!(
        detect_with([], Platform::Other, Path::new(SPACED_DIR)).await,
        Detection::NotFound(Unidentified::UnsupportedPlatform)
    );
}

async fn restart_with(script: (String, Reply), service: &Service) -> Result<(), RestartFailed> {
    let tools = ScriptedTools::new([script]);
    let restarted = restart(&tools, service).await;
    tools.assert_done();
    restarted
}

#[tokio::test]
async fn each_restart_runs_exactly_the_scripts_line() {
    let ok = || answer(0, "", "");
    let systemd_line = call("systemctl --user restart coyote-rnsd", ok());
    assert_eq!(restart_with(systemd_line, &systemd()).await, Ok(()));
    let launchd_line = call("launchctl kickstart -k gui/501/com.coyote.rnsd", ok());
    assert_eq!(
        restart_with(launchd_line, &launchd(SPACED_DIR)).await,
        Ok(())
    );
    let task = scheduled_task(WINDOWS_DIR);
    let tools = ScriptedTools::new([call(TASK_RESTART, ok())]);
    assert_eq!(restart(&tools, &task).await, Ok(()));
    tools.assert_done();
    assert_eq!(
        tools.envs(),
        [vec![(
            "COYOTE_RNSD_DIR".to_string(),
            WINDOWS_DIR.to_string()
        )]]
    );
}

const TASK_RESTART: &str = "powershell.exe -NoProfile -NonInteractive -EncodedCommand $ErrorActionPreference = 'Stop'; $needle = '--config \"' + $env:COYOTE_RNSD_DIR + '\"'; Stop-ScheduledTask -TaskName 'Coyote rnsd'; Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf($needle, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.ProcessId -ne $PID } | ForEach-Object { taskkill.exe /PID $_.ProcessId /T /F }; Start-ScheduledTask -TaskName 'Coyote rnsd'";

#[tokio::test]
async fn the_windows_restart_takes_a_dir_with_any_quote_as_data() {
    let dir = "C:\\Users\\Ada O\u{2019}Hara\\.reticulum";
    let tools = ScriptedTools::new([call(TASK_RESTART, answer(0, "", ""))]);

    assert_eq!(restart(&tools, &scheduled_task(dir)).await, Ok(()));

    tools.assert_done();
    assert!(!TASK_RESTART.contains(dir));
    assert_eq!(
        tools.envs(),
        [vec![("COYOTE_RNSD_DIR".to_string(), dir.to_string())]]
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_that_fails_hangs_or_cannot_run_says_which() {
    let line = "systemctl --user restart coyote-rnsd";
    assert_eq!(
        restart_with(
            call(line, answer(1, "", "Job for coyote-rnsd.service failed.\n")),
            &systemd()
        )
        .await,
        Err(RestartFailed::Exited {
            detail: "Job for coyote-rnsd.service failed.".to_string()
        })
    );
    assert_eq!(
        restart_with(call(line, answer(3, "", "")), &systemd()).await,
        Err(RestartFailed::Exited {
            detail: "exit code 3".to_string()
        })
    );
    let started = Instant::now();
    assert_eq!(
        restart_with(call(line, Reply::Hang), &systemd()).await,
        Err(RestartFailed::TimedOut)
    );
    assert_eq!(started.elapsed(), TOOL_TIMEOUT);
    assert_eq!(
        restart_with(
            call(line, Reply::Spawn(io::ErrorKind::NotFound)),
            &systemd()
        )
        .await,
        Err(RestartFailed::NotRun {
            detail: io::Error::from(io::ErrorKind::NotFound).to_string()
        })
    );
}

#[test]
fn the_expectation_names_added_and_removed_blocks_and_ignores_settings() {
    let expect = Expectation::from_changes(&[
        add("[Hub]"),
        remove("Old"),
        Change::Set(Setting::DiscoverInterfaces(true)),
    ])
    .unwrap();
    assert_eq!(expect.listed(), ["[Hub]"]);
    assert_eq!(expect.listed[0].block, "Coyote: Hub");
    assert_eq!(shown(&expect.gone), ["Old"]);
    assert_eq!(expect.gone[0].block, "Coyote: Old");
    assert_eq!(
        Expectation::from_changes(&[Change::Set(Setting::DiscoverInterfaces(true))]).unwrap(),
        Expectation::default()
    );
    assert!(Expectation::from_changes(&[add("a#b")]).is_err());

    assert!(expect.met_by(&[interface("Coyote: Hub", true)]));
    assert!(!expect.met_by(&[interface("Coyote: Hub", false)]));
    assert!(!expect.met_by(&[
        interface("Coyote: Hub", true),
        interface("Coyote: Old", true)
    ]));
    assert!(!Expectation::default().met_by(&[interface("Coyote: Hub", true)]));
}

fn loaded(online: &[&str], connecting: &[&str], gone: &[&str]) -> Verified {
    let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    Verified::Loaded {
        online: owned(online),
        connecting: owned(connecting),
        gone: owned(gone),
    }
}

async fn verify_with(
    answers: impl IntoIterator<Item = Option<Vec<InterfaceHosts>>>,
    changes: &[Change],
) -> (Verified, ScriptedProbe) {
    let probe = ScriptedProbe::new(answers);
    let expect = Expectation::from_changes(changes).unwrap();
    (verify(&probe, &expect).await, probe)
}

#[tokio::test(start_paused = true)]
async fn the_check_stops_at_the_first_answer_with_the_change_online() {
    let started = Instant::now();
    let (verified, probe) = verify_with(
        [
            None,
            Some(Vec::new()),
            Some(vec![interface("Coyote: Hub", true)]),
        ],
        &[add("Hub")],
    )
    .await;
    assert_eq!(verified, loaded(&["Hub"], &[], &[]));
    assert_eq!(probe.polls(), 3);
    assert_eq!(started.elapsed(), 2 * POLL_EVERY);
}

#[tokio::test(start_paused = true)]
async fn an_interface_offline_until_the_deadline_is_connecting() {
    let started = Instant::now();
    let (verified, probe) =
        verify_with([Some(vec![interface("Coyote: Hub", false)])], &[add("Hub")]).await;
    assert_eq!(verified, loaded(&[], &["Hub"], &[]));
    assert_eq!(started.elapsed(), VERIFY_WAIT);
    assert_eq!(probe.polls(), 31);
}

#[tokio::test(start_paused = true)]
async fn a_change_never_shown_is_not_loaded_and_silence_is_no_answer() {
    let (missing, _) = verify_with([Some(Vec::new())], &[add("Hub")]).await;
    assert_eq!(
        missing,
        Verified::NotLoaded {
            missing: vec!["Hub".to_string()],
            still_there: Vec::new(),
        }
    );
    let (still, _) = verify_with(
        [Some(vec![interface("Coyote: Old", true)])],
        &[remove("Old")],
    )
    .await;
    assert_eq!(
        still,
        Verified::NotLoaded {
            missing: Vec::new(),
            still_there: vec!["Old".to_string()],
        }
    );
    let (silent, _) = verify_with([None], &[add("Hub")]).await;
    assert_eq!(silent, Verified::NoAnswer);
    let (late_silence, _) = verify_with(
        [Some(vec![interface("Coyote: Hub", false)]), None],
        &[add("Hub")],
    )
    .await;
    assert_eq!(late_silence, loaded(&[], &["Hub"], &[]));
}

#[tokio::test(start_paused = true)]
async fn an_old_answer_is_polled_past_and_removals_and_settings_are_judged() {
    let (verified, probe) = verify_with(
        [
            Some(vec![interface("Coyote: Old", true)]),
            Some(vec![interface("Coyote: Hub", true)]),
        ],
        &[add("Hub"), remove("Old")],
    )
    .await;
    assert_eq!(verified, loaded(&["Hub"], &[], &["Old"]));
    assert_eq!(probe.polls(), 2);

    let (settings, probe) = verify_with(
        [None, Some(Vec::new())],
        &[Change::Set(Setting::DiscoverInterfaces(true))],
    )
    .await;
    assert_eq!(settings, Verified::NotCheckable);
    assert_eq!(probe.polls(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_change_of_settings_only_is_not_checkable_once_the_service_answers() {
    let started = Instant::now();
    let set = [
        Change::Set(Setting::DiscoverInterfaces(true)),
        Change::Set(Setting::AutoconnectDiscoveredInterfaces(3)),
    ];
    let (verified, probe) = verify_with([Some(vec![interface("Coyote: Hub", true)])], &set).await;
    assert_eq!(verified, Verified::NotCheckable);
    assert_eq!(probe.polls(), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);

    let (silent, probe) = verify_with([None], &set).await;
    assert_eq!(silent, Verified::NoAnswer);
    assert_eq!(probe.polls(), 31);
}

#[test]
fn a_mixed_change_is_met_only_when_every_added_interface_is_online() {
    let expect = Expectation::from_changes(&[
        add("A"),
        add("B"),
        Change::Set(Setting::DiscoverInterfaces(true)),
        Change::Set(Setting::AutoconnectDiscoveredInterfaces(3)),
    ])
    .unwrap();
    assert!(expect.met_by(&[interface("Coyote: A", true), interface("Coyote: B", true)]));
    assert!(!expect.met_by(&[interface("Coyote: A", true), interface("Coyote: B", false)]));
    assert!(!expect.met_by(&[interface("Coyote: A", true)]));
}

#[tokio::test(start_paused = true)]
async fn interfaces_are_matched_by_their_config_name_never_their_full_name() {
    let mut lookalike = interface("Coyote: a/b", true);
    lookalike.name = "TCPInterface[Coyote: a/b/hub:4242]".to_string();
    let mut by_name_only = interface("Hub", true);
    by_name_only.name = "TCPInterface[Coyote: a]".to_string();
    let (verified, _) = verify_with([Some(vec![lookalike, by_name_only])], &[add("a")]).await;
    assert_eq!(
        verified,
        Verified::NotLoaded {
            missing: vec!["a".to_string()],
            still_there: Vec::new(),
        }
    );
}

#[tokio::test]
async fn system_tools_refuse_in_tests() {
    let refused = SystemTools.run("true", &[], &[]).await.unwrap_err();
    assert_eq!(refused.to_string(), "a test never runs the service manager");
}

#[tokio::test]
async fn the_probe_answers_nothing_without_a_config_dir() {
    let tmp = TempDir::new("restart-probe-none");
    let locator = RnsdLocator {
        dir_override: Some(tmp.path.join("rnsd")),
    };
    let probe = ConfigProbe::new(locator, &MeshRnsd::default());
    assert_eq!(probe.interface_states().await, None);
}

#[cfg(unix)] // FakeRnsd, the stand-in RPC listener, is built on unix only.
#[tokio::test]
async fn the_probe_asks_afresh_each_time_and_reports_each_interfaces_config_name() {
    use crate::mesh::test_support::{FakeRnsd, map};
    use rmpv::Value;

    let fake = FakeRnsd::start(|(verb, what)| match (verb.as_str(), what.as_str()) {
        ("get", "interface_stats") => map(vec![(
            "interfaces",
            Value::Array(vec![map(vec![
                (
                    "name",
                    Value::from("TCPInterface[Coyote: Hub/hub.example.net:4242]"),
                ),
                ("short_name", Value::from("Coyote: Hub")),
                ("type", Value::from("TCPClientInterface")),
                ("status", Value::from(true)),
                ("rxb", Value::from(0)),
                ("txb", Value::from(0)),
            ])]),
        )]),
        _ => Value::Nil,
    })
    .await;
    let tmp = TempDir::new("restart-probe-fake");
    let locator = RnsdLocator {
        dir_override: Some(tmp.path.join("rnsd")),
    };
    let probe = ConfigProbe::new(locator, &MeshRnsd::default());
    assert_eq!(probe.interface_states().await, None, "no config dir yet");

    fake.locator(&tmp);
    let states = probe.interface_states().await.unwrap();
    assert_eq!(
        states,
        [InterfaceHosts {
            name: "TCPInterface[Coyote: Hub/hub.example.net:4242]".to_string(),
            short_name: "Coyote: Hub".to_string(),
            kind: "TCPClientInterface".to_string(),
            hosts: None,
            online: true,
            spawned: false,
        }]
    );
}
