use super::*;
use crate::config::rns_block::{Applied, Change};
use crate::mesh::RnsdLocator;
use crate::mesh::platform::Platform;
pub(super) use crate::mesh::quoted_names;
use crate::mesh::service_restart::{
    ConfigProbe, Detection, Expectation, InterfaceProbe, RestartFailed, Service, ServiceTools,
    SystemTools, TOOL_TIMEOUT, Unidentified, VERIFY_WAIT, Verified, detect, restart, verify,
};

pub(crate) const RESTART_QUESTION: &str = "Restart the mesh service now?";

const NO_SERVICE: &str = "Coyote did not restart the mesh service: it found no service set up by the Coyote relay script, so it cannot tell how yours was started. The change waits until the mesh service restarts; restart it the way you started it.";
const UNSUPPORTED_PLATFORM: &str = "Coyote restarts the mesh service only on Linux, macOS and Windows. The change waits until the mesh service restarts; restart it the way you started it.";
const NOT_CHECKABLE: &str =
    "The mesh service restarted. Coyote cannot check the discovery settings from here.";

/// A config change `config::rns_block` made, or would have the user make, and what its
/// apply did.
pub(super) struct RestartRequest<'a> {
    pub config_path: &'a Path,
    pub changes: &'a [Change],
    pub applied: &'a Applied,
}

/// After a config change: finds the relay-script service that runs the mesh service, asks
/// before restarting it (`yes` skips the question), restarts it and checks that it loaded
/// the change. A change made by hand gets the restart line; a change already loaded gets
/// no offer.
pub(super) async fn offer_restart(
    prompter: &dyn Prompter,
    tools: &dyn ServiceTools,
    probe: &dyn InterfaceProbe,
    platform: Platform,
    req: RestartRequest<'_>,
    yes: bool,
) -> Result<()> {
    let check = restart_check(tools, probe, platform, req).await?;
    say_restart(prompter, tools, probe, check, yes).await
}

/// The restart Coyote can run: the relay-script service found, the preview shown before
/// it, and what the mesh service must show once restarted.
pub(crate) struct RestartOffer {
    pub(crate) service: Service,
    pub(crate) preview: String,
    expect: Expectation,
}

/// What follows a config change: a restart to offer, or the one line said instead.
pub(crate) enum RestartCheck {
    Offer(RestartOffer),
    Said(String),
}

impl RestartCheck {
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
    pub(crate) fn offer(&self) -> Option<&RestartOffer> {
        match self {
            RestartCheck::Offer(offer) => Some(offer),
            RestartCheck::Said(_) => None,
        }
    }
}

/// What `offer_restart` would say or offer for `req`, found without printing.
pub(super) async fn restart_check(
    tools: &dyn ServiceTools,
    probe: &dyn InterfaceProbe,
    platform: Platform,
    req: RestartRequest<'_>,
) -> Result<RestartCheck> {
    let expect = Expectation::from_changes(req.changes)?;
    match req.applied {
        Applied::Manual { .. } => {
            let service = match detect(tools, platform, req.config_path).await {
                Detection::Found(service) => Some(service),
                Detection::NotFound(_) => None,
            };
            return Ok(RestartCheck::Said(manual_restart_text(service.as_ref())));
        }
        Applied::Unchanged => {
            if let Some(states) = probe.interface_states().await
                && expect.met_by(&states)
            {
                let listed = expect.listed();
                let line = if listed.is_empty() {
                    no_longer_has_text(&expect.gone())
                } else {
                    already_loaded_text(&listed)
                };
                return Ok(RestartCheck::Said(line));
            }
        }
        Applied::Written { .. } => {}
    }
    Ok(match detect(tools, platform, req.config_path).await {
        Detection::Found(service) => RestartCheck::Offer(RestartOffer {
            preview: restart_preview(&service, req.config_path),
            service,
            expect,
        }),
        Detection::NotFound(why) => RestartCheck::Said(unidentified_text(&why, req.config_path)),
    })
}

/// Prints the line `check` came to, or offers its restart (`yes` skips the question) and
/// runs it.
pub(super) async fn say_restart(
    prompter: &dyn Prompter,
    tools: &dyn ServiceTools,
    probe: &dyn InterfaceProbe,
    check: RestartCheck,
    yes: bool,
) -> Result<()> {
    let offer = match check {
        RestartCheck::Said(line) => {
            out_path_text(&line);
            return Ok(());
        }
        RestartCheck::Offer(offer) => offer,
    };
    out_path_text(&offer.preview);
    if !confirm_preview_or_flag(prompter, &offer.preview, RESTART_QUESTION, "--yes", yes)? {
        out_path_text(&declined_text(&offer.service));
        return Ok(());
    }
    say_outcome_skipping_default(restart_with(tools, probe, &offer).await);
    Ok(())
}

/// Restarts the service `offer` found and checks that it loaded the change. Only the
/// progress line prints while it runs; the result is the outcome.
pub(super) async fn restart_with(
    tools: &dyn ServiceTools,
    probe: &dyn InterfaceProbe,
    offer: &RestartOffer,
) -> CoreOutcome {
    out_path_text(&progress_text(&offer.service));
    let line = match restart(tools, &offer.service).await {
        Err(failed) => failed_text(&offer.service, &failed),
        Ok(()) => verified_text(&offer.service, &verify(probe, &offer.expect).await),
    };
    CoreOutcome {
        text: NoticeText::default().peer(line),
        warnings: Vec::new(),
    }
}

/// Runs the restart `offer` names through the system's service manager. Being called is
/// the agreement, so any consent will do.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn restart_core(
    cx: &CoreCx<'_>,
    offer: &RestartOffer,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let probe = ConfigProbe::new(RnsdLocator::default(), &cx.app.config.mesh.rnsd);
    Ok(restart_with(&SystemTools, &probe, offer).await)
}

pub(super) fn restart_preview(service: &Service, config_path: &Path) -> String {
    format!(
        "Your mesh service config at {} has changed. The change applies when the mesh service restarts.\n\
         Coyote can restart it now through {}:\n  {}\n\
         While it restarts, every program using the mesh service, Coyote's mesh included, loses it for a few seconds.",
        config_path.display(),
        service.label(),
        service.restart_command()
    )
}

pub(crate) fn declined_text(service: &Service) -> String {
    format!(
        "The mesh service was not restarted, so the change waits until it restarts. To restart it yourself, run:\n  {}",
        service.restart_command()
    )
}

fn progress_text(service: &Service) -> String {
    format!("Restarting the mesh service through {}...", service.label())
}

pub(super) fn unidentified_text(why: &Unidentified, config_path: &Path) -> String {
    match why {
        Unidentified::NoService => NO_SERVICE.to_string(),
        Unidentified::NotRunning(service) => {
            let label = service.label();
            format!(
                "Coyote did not restart the mesh service: {label} is set up but not running, so either something else runs the mesh service here or nothing does. The change waits until the mesh service restarts. If {label} should run it, start it with:\n  {}",
                service.restart_command()
            )
        }
        Unidentified::OtherConfig(service) => {
            let label = service.label();
            let service_dir = service.config_dir.display();
            format!(
                "Coyote did not restart the mesh service: {label} starts it with the config in {service_dir}, but Coyote changed {}. A restart would not load the change. Make {label} use {}, or make the same change in {service_dir} by hand.",
                config_path.display(),
                config_path.parent().unwrap_or(config_path).display()
            )
        }
        Unidentified::ManagerUnavailable {
            manager,
            detail,
            service: Some(service),
        } => format!(
            "Coyote did not restart the mesh service: {manager} did not answer ({detail}). The change waits until the mesh service restarts. From a login session, run:\n  {}",
            service.restart_command()
        ),
        Unidentified::ManagerUnavailable {
            manager,
            detail,
            service: None,
        } => format!(
            "Coyote did not restart the mesh service: {manager} did not answer ({detail}). The change waits until the mesh service restarts; restart it the way you started it."
        ),
        Unidentified::UnsupportedPlatform => UNSUPPORTED_PLATFORM.to_string(),
    }
}

/// Why the config is not changed when the service runs the mesh service with another
/// config dir: the change would never reach it.
pub(super) fn other_config_refusal(service: &Service, config_path: &Path) -> String {
    format!(
        "Nothing was changed: {} starts the mesh service with the config in {}, but Coyote found {} first, so a change there would not reach the running service. Move or remove one of the two configs, then try again.",
        service.label(),
        service.config_dir.display(),
        config_path.display()
    )
}

pub(super) fn manual_restart_text(service: Option<&Service>) -> String {
    match service {
        Some(service) => format!(
            "After you make the change, restart the mesh service:\n  {}",
            service.restart_command()
        ),
        None => "After you make the change, restart the mesh service the way you started it."
            .to_string(),
    }
}

pub(super) fn failed_text(service: &Service, failed: &RestartFailed) -> String {
    let label = sentence_start(&service.label());
    let check = format!(
        "The mesh service may be stopped. Check it with:\n  {}\nthen run:\n  {}",
        service.status_command(),
        service.restart_command()
    );
    match failed {
        RestartFailed::Exited { detail } => format!("{label} did not restart ({detail}). {check}"),
        RestartFailed::TimedOut => format!(
            "{label} did not finish restarting within {} s. {check}",
            TOOL_TIMEOUT.as_secs()
        ),
        RestartFailed::NotRun { detail } => format!(
            "Coyote could not run the restart ({detail}). The change waits until the mesh service restarts; run:\n  {}",
            service.restart_command()
        ),
    }
}

pub(super) fn verified_text(service: &Service, verified: &Verified) -> String {
    match verified {
        Verified::Loaded { connecting, .. } if !connecting.is_empty() => format!(
            "The mesh service restarted and loaded {}, but {} not connected yet. A connection to a public entry can take a minute; if it stays offline, the entry may be down or a firewall may block the connection.",
            quoted_names(connecting),
            if connecting.len() == 1 {
                "it is"
            } else {
                "they are"
            }
        ),
        Verified::Loaded { online, gone, .. } => {
            let clauses: Vec<String> = [(online, "online"), (gone, "gone")]
                .into_iter()
                .filter(|(names, _)| !names.is_empty())
                .map(|(names, state)| format!("{} {} {state}.", quoted_names(names), is_are(names)))
                .collect();
            format!(
                "The mesh service restarted and loaded the change: {}",
                clauses.join(" ")
            )
        }
        Verified::NotLoaded {
            missing,
            still_there,
        } => {
            let mut found = Vec::new();
            if !missing.is_empty() {
                found.push(format!(
                    "{} {} missing",
                    quoted_names(missing),
                    is_are(missing)
                ));
            }
            if !still_there.is_empty() {
                found.push(format!("still has {}", quoted_names(still_there)));
            }
            format!(
                "The mesh service restarted, but the one that answered did not load the change ({}). Another copy of the mesh service is probably running with a different config, started by hand or by another service. Stop that copy, then restart {}:\n  {}",
                found.join("; "),
                service.label(),
                service.restart_command()
            )
        }
        Verified::NotCheckable => NOT_CHECKABLE.to_string(),
        Verified::NoAnswer => format!(
            "The mesh service did not answer within {} s of the restart, so Coyote cannot tell whether it loaded the change. It may still be starting. Check it with:\n  {}",
            VERIFY_WAIT.as_secs(),
            service.status_command()
        ),
    }
}

fn already_loaded_text(names: &[String]) -> String {
    format!(
        "Nothing changed: the mesh service already has {}.",
        quoted_names(names)
    )
}

fn no_longer_has_text(names: &[String]) -> String {
    format!(
        "Nothing changed: the mesh service no longer has {}.",
        quoted_names(names)
    )
}

fn is_are(names: &[String]) -> &'static str {
    if names.len() == 1 { "is" } else { "are" }
}

fn sentence_start(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) mod fakes {
    //! The service manager and the interface list as the REPL tests that restart the mesh
    //! service script them.

    use crate::mesh::service_restart::{InterfaceHosts, InterfaceProbe, ServiceTools, ToolOutput};
    use async_trait::async_trait;
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub const LAUNCHCTL_PRINT: &str = "launchctl print gui/501/com.coyote.rnsd";
    pub const KICKSTART: &str = "launchctl kickstart -k gui/501/com.coyote.rnsd";

    type Answer = Box<dyn Fn(&str) -> (i32, String) + Send + Sync>;

    /// Answers each call from `answer` by its call line, recording the calls with any env
    /// as leading `KEY=value` words.
    pub struct Tools {
        answer: Answer,
        calls: Mutex<Vec<String>>,
    }

    impl Tools {
        pub fn new(answer: impl Fn(&str) -> (i32, String) + Send + Sync + 'static) -> Self {
            Self {
                answer: Box::new(answer),
                calls: Mutex::new(Vec::new()),
            }
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ServiceTools for Tools {
        async fn run(
            &self,
            program: &str,
            args: &[&str],
            env: &[(&str, &str)],
        ) -> io::Result<ToolOutput> {
            let call = env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .chain(std::iter::once(program.to_string()))
                .chain(args.iter().map(|arg| arg.to_string()))
                .collect::<Vec<_>>()
                .join(" ");
            let (code, stdout) = (self.answer)(&call);
            self.calls.lock().unwrap().push(call);
            Ok(ToolOutput {
                code: Some(code),
                stdout,
                stderr: String::new(),
            })
        }
    }

    /// `launchctl print` of the relay script's agent running the mesh service with the
    /// config in `dir`.
    pub fn running_agent(dir: &str) -> String {
        format!(
            "gui/501/com.coyote.rnsd = {{\n\tstate = running\n\targuments = {{\n\t\t/Users/ada/.local/bin/rnsd\n\t\t--config\n\t\t{dir}\n\t}}\n}}\n"
        )
    }

    pub fn agent_missing(call: &str) -> (i32, String) {
        match call {
            "id -u" => (0, "501\n".to_string()),
            _ => (113, String::new()),
        }
    }

    pub struct Probe {
        answer: Option<Vec<InterfaceHosts>>,
        polls: AtomicUsize,
    }

    impl Probe {
        pub fn new(answer: Option<Vec<InterfaceHosts>>) -> Self {
            Self {
                answer,
                polls: AtomicUsize::new(0),
            }
        }

        pub fn polls(&self) -> usize {
            self.polls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl InterfaceProbe for Probe {
        async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{KICKSTART, LAUNCHCTL_PRINT, Probe, Tools, agent_missing, running_agent};
    use super::*;
    use crate::config::rns_block::Setting;
    use crate::mesh::service_restart::{
        InterfaceHosts, LAUNCHD_LABEL, SCHEDULED_TASK, SYSTEMD_UNIT, ServiceKind,
    };
    use serial_test::serial;

    const CONFIG: &str = "/Users/ada/.reticulum/config";

    /// The relay script's agent runs the mesh service with the config's dir.
    fn agent_running(call: &str) -> (i32, String) {
        match call {
            "id -u" => (0, "501\n".to_string()),
            LAUNCHCTL_PRINT => (0, running_agent("/Users/ada/.reticulum")),
            _ => (0, String::new()),
        }
    }

    fn hub_online() -> Option<Vec<InterfaceHosts>> {
        Some(vec![InterfaceHosts {
            name: "TCPInterface[Coyote: Hub/hub.example.net:4242]".to_string(),
            short_name: "Coyote: Hub".to_string(),
            kind: "TCPClientInterface".to_string(),
            hosts: None,
            online: true,
            spawned: false,
        }])
    }

    fn add_hub() -> [Change; 1] {
        [Change::Add {
            name: "Hub".to_string(),
            settings: Vec::new(),
        }]
    }

    fn written() -> Applied {
        Applied::Written {
            backup: PathBuf::from("/Users/ada/.reticulum/config.bak"),
        }
    }

    fn agent() -> Service {
        Service {
            kind: ServiceKind::LaunchdAgent {
                domain: "gui/501".to_string(),
            },
            config_dir: PathBuf::from("/Users/ada/.reticulum"),
        }
    }

    fn unit() -> Service {
        Service {
            kind: ServiceKind::SystemdUser,
            config_dir: PathBuf::from("/home/ada/.reticulum"),
        }
    }

    fn task() -> Service {
        Service {
            kind: ServiceKind::ScheduledTask,
            config_dir: PathBuf::from("C:\\Users\\Ada\\.reticulum"),
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    async fn offer(
        tools: &Tools,
        probe: &Probe,
        changes: &[Change],
        applied: &Applied,
        yes: bool,
    ) -> Result<()> {
        let req = RestartRequest {
            config_path: Path::new(CONFIG),
            changes,
            applied,
        };
        offer_restart(
            &prompt_script::Scripted,
            tools,
            probe,
            Platform::MacOs,
            req,
            yes,
        )
        .await
    }

    #[test]
    fn the_preview_and_the_declined_line_name_the_service_and_its_restart_line() {
        assert_eq!(
            restart_preview(&agent(), Path::new(CONFIG)),
            "Your mesh service config at /Users/ada/.reticulum/config has changed. The change applies when the mesh service restarts.\n\
             Coyote can restart it now through the `com.coyote.rnsd` launchd agent:\n  launchctl kickstart -k gui/501/com.coyote.rnsd\n\
             While it restarts, every program using the mesh service, Coyote's mesh included, loses it for a few seconds."
        );
        assert_eq!(
            declined_text(&unit()),
            "The mesh service was not restarted, so the change waits until it restarts. To restart it yourself, run:\n  systemctl --user restart coyote-rnsd"
        );
        assert_eq!(
            progress_text(&task()),
            "Restarting the mesh service through the `Coyote rnsd` scheduled task..."
        );
    }

    #[test]
    fn each_unidentified_service_says_what_to_do_instead() {
        let config = Path::new("/home/ada/.reticulum/config");
        assert_eq!(
            unidentified_text(&Unidentified::NoService, config),
            NO_SERVICE
        );
        assert_eq!(
            unidentified_text(&Unidentified::NotRunning(unit()), config),
            "Coyote did not restart the mesh service: the `coyote-rnsd` systemd user service is set up but not running, so either something else runs the mesh service here or nothing does. The change waits until the mesh service restarts. If the `coyote-rnsd` systemd user service should run it, start it with:\n  systemctl --user restart coyote-rnsd"
        );
        let elsewhere = Service {
            config_dir: PathBuf::from("/srv/rns"),
            ..unit()
        };
        assert_eq!(
            unidentified_text(&Unidentified::OtherConfig(elsewhere.clone()), config),
            "Coyote did not restart the mesh service: the `coyote-rnsd` systemd user service starts it with the config in /srv/rns, but Coyote changed /home/ada/.reticulum/config. A restart would not load the change. Make the `coyote-rnsd` systemd user service use /home/ada/.reticulum, or make the same change in /srv/rns by hand."
        );
        let no_bus = |service| Unidentified::ManagerUnavailable {
            manager: "systemd",
            detail: "Failed to connect to bus".to_string(),
            service,
        };
        assert_eq!(
            unidentified_text(&no_bus(Some(unit())), config),
            "Coyote did not restart the mesh service: systemd did not answer (Failed to connect to bus). The change waits until the mesh service restarts. From a login session, run:\n  systemctl --user restart coyote-rnsd"
        );
        assert_eq!(
            unidentified_text(&no_bus(None), config),
            "Coyote did not restart the mesh service: systemd did not answer (Failed to connect to bus). The change waits until the mesh service restarts; restart it the way you started it."
        );
        assert_eq!(
            unidentified_text(&Unidentified::UnsupportedPlatform, config),
            "Coyote restarts the mesh service only on Linux, macOS and Windows. The change waits until the mesh service restarts; restart it the way you started it."
        );
        assert_eq!(
            other_config_refusal(&elsewhere, config),
            "Nothing was changed: the `coyote-rnsd` systemd user service starts the mesh service with the config in /srv/rns, but Coyote found /home/ada/.reticulum/config first, so a change there would not reach the running service. Move or remove one of the two configs, then try again."
        );
        assert_eq!(
            manual_restart_text(Some(&unit())),
            "After you make the change, restart the mesh service:\n  systemctl --user restart coyote-rnsd"
        );
        assert_eq!(
            manual_restart_text(None),
            "After you make the change, restart the mesh service the way you started it."
        );
    }

    #[test]
    fn a_failed_restart_names_the_status_and_restart_lines() {
        let check = "The mesh service may be stopped. Check it with:\n  launchctl print gui/501/com.coyote.rnsd\nthen run:\n  launchctl kickstart -k gui/501/com.coyote.rnsd";
        assert_eq!(
            failed_text(
                &agent(),
                &RestartFailed::Exited {
                    detail: "exit code 5".to_string()
                }
            ),
            format!("The `com.coyote.rnsd` launchd agent did not restart (exit code 5). {check}")
        );
        assert_eq!(
            failed_text(&agent(), &RestartFailed::TimedOut),
            format!(
                "The `com.coyote.rnsd` launchd agent did not finish restarting within 45 s. {check}"
            )
        );
        assert_eq!(
            failed_text(
                &agent(),
                &RestartFailed::NotRun {
                    detail: "not found".to_string()
                }
            ),
            "Coyote could not run the restart (not found). The change waits until the mesh service restarts; run:\n  launchctl kickstart -k gui/501/com.coyote.rnsd"
        );
        assert!(failed_text(&task(), &RestartFailed::TimedOut).contains(
            "  Get-ScheduledTask -TaskName 'Coyote rnsd'\nthen run:\n  Stop-ScheduledTask"
        ));
    }

    #[test]
    fn the_check_after_the_restart_reads_as_one_sentence_per_outcome() {
        let loaded = |online: &[&str], connecting: &[&str], gone: &[&str]| {
            verified_text(
                &unit(),
                &Verified::Loaded {
                    online: names(online),
                    connecting: names(connecting),
                    gone: names(gone),
                },
            )
        };
        assert_eq!(
            loaded(&["Hub"], &[], &[]),
            "The mesh service restarted and loaded the change: 'Hub' is online."
        );
        assert_eq!(
            loaded(&["A", "B", "C"], &[], &["Old"]),
            "The mesh service restarted and loaded the change: 'A', 'B' and 'C' are online. 'Old' is gone."
        );
        assert_eq!(
            loaded(&[], &[], &["Old", "Older"]),
            "The mesh service restarted and loaded the change: 'Old' and 'Older' are gone."
        );
        assert_eq!(
            verified_text(&unit(), &Verified::NotCheckable),
            "The mesh service restarted. Coyote cannot check the discovery settings from here."
        );
        let connecting_tail = "not connected yet. A connection to a public entry can take a minute; if it stays offline, the entry may be down or a firewall may block the connection.";
        assert_eq!(
            loaded(&[], &["Hub"], &[]),
            format!("The mesh service restarted and loaded 'Hub', but it is {connecting_tail}")
        );
        assert_eq!(
            loaded(&["A"], &["Hub", "Hub2"], &[]),
            format!(
                "The mesh service restarted and loaded 'Hub' and 'Hub2', but they are {connecting_tail}"
            )
        );

        let not_loaded = |missing: &[&str], still_there: &[&str]| {
            verified_text(
                &unit(),
                &Verified::NotLoaded {
                    missing: names(missing),
                    still_there: names(still_there),
                },
            )
        };
        let tail = "Another copy of the mesh service is probably running with a different config, started by hand or by another service. Stop that copy, then restart the `coyote-rnsd` systemd user service:\n  systemctl --user restart coyote-rnsd";
        assert_eq!(
            not_loaded(&["Hub"], &[]),
            format!(
                "The mesh service restarted, but the one that answered did not load the change ('Hub' is missing). {tail}"
            )
        );
        assert_eq!(
            not_loaded(&["A", "B"], &["Old"]),
            format!(
                "The mesh service restarted, but the one that answered did not load the change ('A' and 'B' are missing; still has 'Old'). {tail}"
            )
        );
        assert_eq!(
            verified_text(&unit(), &Verified::NoAnswer),
            "The mesh service did not answer within 30 s of the restart, so Coyote cannot tell whether it loaded the change. It may still be starting. Check it with:\n  systemctl --user status coyote-rnsd"
        );
        assert_eq!(
            already_loaded_text(&names(&["Hub"])),
            "Nothing changed: the mesh service already has 'Hub'."
        );
        assert_eq!(
            no_longer_has_text(&names(&["a"])),
            "Nothing changed: the mesh service no longer has 'a'."
        );
        assert_eq!(
            no_longer_has_text(&names(&["a", "b"])),
            "Nothing changed: the mesh service no longer has 'a' and 'b'."
        );
    }

    #[test]
    fn every_text_keeps_to_the_glossary_outside_the_service_names_and_paths() {
        let config = Path::new(CONFIG);
        let mut texts = Vec::new();
        for service in [unit(), agent(), task()] {
            texts.extend([
                restart_preview(&service, config),
                declined_text(&service),
                progress_text(&service),
                unidentified_text(&Unidentified::NotRunning(service.clone()), config),
                unidentified_text(&Unidentified::OtherConfig(service.clone()), config),
                other_config_refusal(&service, config),
                manual_restart_text(Some(&service)),
                failed_text(&service, &RestartFailed::TimedOut),
                verified_text(
                    &service,
                    &Verified::NotLoaded {
                        missing: names(&["Hub"]),
                        still_there: names(&["Old"]),
                    },
                ),
                verified_text(&service, &Verified::NoAnswer),
                verified_text(&service, &Verified::NotCheckable),
            ]);
        }
        texts.extend([
            NO_SERVICE.to_string(),
            UNSUPPORTED_PLATFORM.to_string(),
            already_loaded_text(&names(&["Hub"])),
            no_longer_has_text(&names(&["Hub"])),
        ]);
        for text in texts {
            // The fixtures' config dirs are named `.reticulum`, which is the user's text.
            let prose = [SYSTEMD_UNIT, LAUNCHD_LABEL, SCHEDULED_TASK, ".reticulum"]
                .iter()
                .fold(text.clone(), |prose, name| prose.replace(name, ""));
            assert_eq!(
                crate::mesh::vocabulary::retired_terms(&prose),
                Vec::<&str>::new(),
                "{text}"
            );
            assert!(!prose.contains("path"), "{text}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_declined_restart_runs_nothing_and_leaves_the_restart_line() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());

        offer(&tools, &probe, &add_hub(), &written(), false)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(probe.polls(), 0);
        let preview = restart_preview(&agent(), Path::new(CONFIG));
        assert_eq!(
            capture::stdout_lines(),
            [preview.clone(), declined_text(&agent())]
        );
        let [req] = prompt_script::requests().try_into().unwrap();
        assert_eq!(req.question, RESTART_QUESTION);
    }

    #[tokio::test]
    #[serial]
    async fn yes_restarts_without_asking_and_checks_the_change_loaded() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());

        offer(&tools, &probe, &add_hub(), &written(), true)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT, KICKSTART]);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            capture::stdout_lines(),
            [
                restart_preview(&agent(), Path::new(CONFIG)),
                progress_text(&agent()),
                "The mesh service restarted and loaded the change: 'Hub' is online.".to_string(),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn no_service_found_asks_nothing_and_restarts_nothing() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_missing);
        let probe = Probe::new(hub_online());

        offer(&tools, &probe, &add_hub(), &written(), false)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(probe.polls(), 0);
        assert_eq!(capture::stdout_lines(), [NO_SERVICE]);
    }

    #[tokio::test]
    #[serial]
    async fn an_unchanged_config_already_loaded_gets_no_offer() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());

        offer(&tools, &probe, &add_hub(), &Applied::Unchanged, false)
            .await
            .unwrap();

        assert!(tools.calls().is_empty());
        assert_eq!(probe.polls(), 1);
        assert_eq!(
            capture::stdout_lines(),
            ["Nothing changed: the mesh service already has 'Hub'."]
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_unchanged_removal_already_gone_says_so_without_an_offer() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(Some(Vec::new()));
        let remove = [
            Change::Remove {
                name: "a".to_string(),
            },
            Change::Remove {
                name: "b".to_string(),
            },
        ];

        offer(&tools, &probe, &remove, &Applied::Unchanged, false)
            .await
            .unwrap();

        assert!(tools.calls().is_empty());
        assert_eq!(probe.polls(), 1);
        assert_eq!(
            capture::stdout_lines(),
            ["Nothing changed: the mesh service no longer has 'a' and 'b'."]
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_unchanged_setting_still_gets_the_offer_since_the_list_cannot_show_it() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());
        let set = [Change::Set(Setting::DiscoverInterfaces(true))];

        offer(&tools, &probe, &set, &Applied::Unchanged, false)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(
            capture::stdout_lines(),
            [
                restart_preview(&agent(), Path::new(CONFIG)),
                declined_text(&agent())
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_change_made_by_hand_gets_the_restart_line_without_an_offer() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(None);
        let manual = Applied::Manual {
            path: PathBuf::from(CONFIG),
            reason: "owned by root".to_string(),
            steps: Vec::new(),
        };

        offer(&tools, &probe, &add_hub(), &manual, false)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            capture::stdout_lines(),
            [manual_restart_text(Some(&agent()))]
        );
    }

    fn mixed_change() -> Vec<Change> {
        vec![
            Change::Add {
                name: "Hub".to_string(),
                settings: Vec::new(),
            },
            Change::Add {
                name: "Hub2".to_string(),
                settings: Vec::new(),
            },
            Change::Set(Setting::DiscoverInterfaces(true)),
            Change::Set(Setting::AutoconnectDiscoveredInterfaces(3)),
        ]
    }

    fn hubs(hub2_online: bool) -> Option<Vec<InterfaceHosts>> {
        let mut states = hub_online().unwrap();
        states.push(InterfaceHosts {
            name: "TCPInterface[Coyote: Hub2/hub2.example.net:4242]".to_string(),
            short_name: "Coyote: Hub2".to_string(),
            online: hub2_online,
            ..states[0].clone()
        });
        Some(states)
    }

    #[tokio::test]
    #[serial]
    async fn an_unchanged_mixed_change_with_every_entry_online_gets_no_offer() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hubs(true));

        offer(&tools, &probe, &mixed_change(), &Applied::Unchanged, false)
            .await
            .unwrap();

        assert!(tools.calls().is_empty());
        assert_eq!(
            capture::stdout_lines(),
            ["Nothing changed: the mesh service already has 'Hub' and 'Hub2'."]
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_unchanged_mixed_change_with_an_entry_offline_gets_the_offer() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hubs(false));

        offer(&tools, &probe, &mixed_change(), &Applied::Unchanged, false)
            .await
            .unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(
            capture::stdout_lines(),
            [
                restart_preview(&agent(), Path::new(CONFIG)),
                declined_text(&agent())
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn a_restart_for_settings_only_says_they_cannot_be_checked() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());
        let set = [Change::Set(Setting::DiscoverInterfaces(true))];

        offer(&tools, &probe, &set, &written(), true).await.unwrap();

        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT, KICKSTART]);
        assert_eq!(probe.polls(), 1);
        assert_eq!(
            capture::stdout_lines(),
            [
                restart_preview(&agent(), Path::new(CONFIG)),
                progress_text(&agent()),
                NOT_CHECKABLE.to_string(),
            ]
        );
    }

    async fn check(
        tools: &Tools,
        probe: &Probe,
        changes: &[Change],
        applied: &Applied,
    ) -> RestartCheck {
        let req = RestartRequest {
            config_path: Path::new(CONFIG),
            changes,
            applied,
        };
        restart_check(tools, probe, Platform::MacOs, req)
            .await
            .unwrap()
    }

    fn said(check: RestartCheck) -> String {
        match check {
            RestartCheck::Said(line) => line,
            RestartCheck::Offer(_) => panic!("a restart was offered"),
        }
    }

    fn offer_of(service: Service, changes: &[Change]) -> RestartOffer {
        RestartOffer {
            preview: restart_preview(&service, Path::new(CONFIG)),
            service,
            expect: Expectation::from_changes(changes).unwrap(),
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_restart_check_says_the_line_that_replaces_the_offer() {
        let _capture = capture::install();
        let manual = Applied::Manual {
            path: PathBuf::from(CONFIG),
            reason: "owned by root".to_string(),
            steps: Vec::new(),
        };
        let online = Probe::new(hub_online());

        let no_service = check(&Tools::new(agent_missing), &online, &add_hub(), &written()).await;
        let loaded = check(
            &Tools::new(agent_running),
            &online,
            &add_hub(),
            &Applied::Unchanged,
        )
        .await;
        let by_hand = check(&Tools::new(agent_running), &online, &add_hub(), &manual).await;

        assert_eq!(said(no_service), NO_SERVICE);
        assert_eq!(
            said(loaded),
            "Nothing changed: the mesh service already has 'Hub'."
        );
        assert_eq!(said(by_hand), manual_restart_text(Some(&agent())));
        assert!(capture::stdout_lines().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn the_restart_check_offers_the_service_it_found_without_asking() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());

        let found = check(&tools, &probe, &add_hub(), &written()).await;

        let offer = found.offer().expect("a restart is offered");
        assert_eq!(offer.service, agent());
        assert_eq!(offer.preview, restart_preview(&agent(), Path::new(CONFIG)));
        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
        assert_eq!(probe.polls(), 0);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert!(capture::stdout_lines().is_empty());
        assert!(RestartCheck::Said(NO_SERVICE.to_string()).offer().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn a_restart_prints_only_its_progress_and_returns_what_it_found() {
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());
        let offer = offer_of(agent(), &add_hub());

        let (printed, outcome) = capture_core(restart_with(&tools, &probe, &offer)).await;

        assert_eq!(printed, format!("{}\n", progress_text(&agent())));
        assert_eq!(
            outcome.text.plain(),
            "The mesh service restarted and loaded the change: 'Hub' is online."
        );
        assert!(outcome.warnings.is_empty());
        assert_eq!(tools.calls(), [KICKSTART]);
    }

    #[tokio::test]
    #[serial]
    async fn a_restart_that_fails_returns_how_to_check_the_service() {
        let tools = Tools::new(|call| match call {
            KICKSTART => (5, String::new()),
            _ => agent_running(call),
        });
        let probe = Probe::new(hub_online());
        let offer = offer_of(agent(), &add_hub());

        let (_, outcome) = capture_core(restart_with(&tools, &probe, &offer)).await;

        let text = outcome.text.plain();
        assert!(
            text.starts_with("The `com.coyote.rnsd` launchd agent did not restart ("),
            "{text}"
        );
        assert!(text.ends_with(&agent().restart_command()), "{text}");
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn a_restart_for_settings_only_returns_that_they_cannot_be_checked() {
        let tools = Tools::new(agent_running);
        let probe = Probe::new(hub_online());
        let offer = offer_of(agent(), &[Change::Set(Setting::DiscoverInterfaces(true))]);

        let (_, outcome) = capture_core(restart_with(&tools, &probe, &offer)).await;

        assert_eq!(outcome.text.plain(), NOT_CHECKABLE);
    }

    /// The agent's domain names no launchd domain, so the system's service manager
    /// restarts nothing, or is not there to run at all.
    #[tokio::test]
    #[serial]
    async fn the_restart_core_runs_the_system_service_manager_and_reports_its_failure() {
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let prompter = crate::prompt::ScriptedPrompter::refusing();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        };
        let service = Service {
            kind: ServiceKind::LaunchdAgent {
                domain: "coyote-test-no-such-domain".to_string(),
            },
            config_dir: PathBuf::from("/nonexistent/coyote-test"),
        };
        let offer = offer_of(service.clone(), &add_hub());

        let (printed, outcome) = capture_core(restart_core(&cx, &offer, Consent::Yes)).await;

        assert_eq!(printed, format!("{}\n", progress_text(&service)));
        let text = outcome.unwrap().text.plain();
        assert!(text.ends_with(&service.restart_command()), "{text}");
    }
}
