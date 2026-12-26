use super::service_restart::{RestartRequest, offer_restart, other_config_refusal, quoted_names};
use super::*;
use crate::config::mesh_config::MeshRnsd;
use crate::config::rns_block::{self, Applied, ManualStep, Setting};
use crate::mesh::RnsdLocator;
use crate::mesh::public_nodes::{
    Candidate, CandidateList, DIRECTORY_URL, Hidden, HostResolver, ListSource, Platform,
    PreviewRow, SystemResolver, bundled, candidates, directory_client, first_private, offerable,
    pick_for_me, plan_add,
};
use crate::mesh::service_restart::{
    ConfigProbe, Detection, InterfaceProbe, ServiceTools, SystemTools, Unidentified, detect,
};

const LOOKING_UP: &str = "Looking up public entries...";
const LIVE_LIST: &str = "Public entries from directory.rns.recipes, fetched just now.";
const EMPTY_LIST: &str = "No public entry in the list works on this machine. Nothing was changed.";

const CHOOSE_QUESTION: &str = "How do you want to choose?";
const PICK_FOR_ME: &str = "Pick for me: 2 entries run by different operators";
const PICK_UP_TO_THREE: &str = "Let me pick 1 to 3";
const PICK_FROM_ALL: &str = "Let me pick from all, I2P and Yggdrasil entries included";
const DONE: &str = "Done";
const MAX_PICKS: usize = 3;

const PRIVACY_NOTICE: &str = "Before you add a public entry:\n  \
     - Everyone on the public network can see this session when it is seen online, its display name included.\n  \
     - Strangers can send this session a request to be trusted. Only sessions you trust get in.\n  \
     - This machine passes other people's traffic along on the public network.\n  \
     - Messages stay end-to-end encrypted.";

const WRITE_QUESTION: &str = "Write this change?";
const NOT_SET: &str = "not set";

/// `.mesh network find`: adds public entries to the mesh service config, then offers to
/// restart the mesh service so it loads them.
pub(super) async fn network_find(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_args(rest, &["--keep", "--yes"], "network", "find")?;
    let locator = RnsdLocator::default();
    let rnsd = &ctx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(locator.clone(), rnsd);
    let deps = FindDeps {
        list_url: DIRECTORY_URL,
        platform: Platform::current(),
        locator,
        rnsd,
        tools: &SystemTools,
        probe: &probe,
        resolver: &SystemResolver,
        start: rand::random::<u32>() as usize,
    };
    find_with(
        ctx.prompter.as_ref(),
        deps,
        args.has("--keep"),
        args.has("--yes"),
    )
    .await
}

/// What `find_with` reads from and acts on, so a test can stand in for the directory, the
/// service manager, the mesh service and the resolver.
pub(super) struct FindDeps<'a> {
    list_url: &'a str,
    platform: Platform,
    locator: RnsdLocator,
    rnsd: &'a MeshRnsd,
    tools: &'a dyn ServiceTools,
    probe: &'a dyn InterfaceProbe,
    resolver: &'a dyn HostResolver,
    /// Where "pick for me" starts walking the list.
    start: usize,
}

/// Lists the public entries, asks which to add, writes them once the human agrees (`yes`
/// agrees to the write and the restart, never to the picks) and offers the restart.
/// `keep` writes entries the mesh service keeps for good.
pub(super) async fn find_with(
    prompter: &dyn Prompter,
    deps: FindDeps<'_>,
    keep: bool,
    yes: bool,
) -> Result<()> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    out_text(LOOKING_UP);
    let list = match directory_client() {
        Ok(client) => candidates(&client, deps.list_url, deps.platform).await,
        Err(err) => CandidateList {
            live_error: Some(format!("{err:#}")),
            ..bundled(deps.platform)
        },
    };
    // The reason the directory gave can hold a URL, which a hint rewrite must not touch.
    out_path_text(&source_text(&list));
    if !list.entries.iter().any(|entry| offerable(entry, false)) {
        out_text(EMPTY_LIST);
        return Ok(());
    }
    let Some(picks) = ask_picks(prompter, &list.entries, deps.start)? else {
        // With no terminal the first question has printed the usage instead.
        if can_ask() {
            out_text(NOTHING_CHANGED);
        }
        return Ok(());
    };
    out_text(PRIVACY_NOTICE);

    let plan = plan_add(&rns, &picks, keep)?;
    // An unchanged file is checked against every pick, a written one against what was written.
    let (applied, changes) = if plan.rows.is_empty() {
        out_path_text(&already_text(rns.path(), &plan.already));
        (Applied::Unchanged, &plan.intended)
    } else {
        if let Detection::NotFound(Unidentified::OtherConfig(service)) =
            detect(deps.tools, deps.platform, rns.path()).await
        {
            out_path_text(&other_config_refusal(&service, rns.path()));
            return Ok(());
        }
        if let Some(private) = first_private(deps.resolver, &picks).await {
            out_path_text(&private_refusal(private));
            return Ok(());
        }
        let preview = preview_text(rns.path(), &plan.rows);
        out_path_text(&preview);
        if !confirm_preview_or_flag(prompter, &preview, WRITE_QUESTION, "--yes", yes)? {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
        let applied = rns.apply(&plan.apply)?;
        match &applied {
            Applied::Written { backup } => out_path_text(&written_text(rns.path(), backup)),
            Applied::Manual {
                path,
                reason,
                steps,
            } => out_path_text(&manual_text(path, reason, steps, &plan.rows)),
            Applied::Unchanged => {}
        }
        (applied, &plan.apply)
    };
    offer_restart(
        prompter,
        deps.tools,
        deps.probe,
        deps.platform,
        RestartRequest {
            config_path: rns.path(),
            changes,
            applied: &applied,
        },
        yes,
    )
    .await
}

fn source_text(list: &CandidateList) -> String {
    match list.source {
        ListSource::Live => LIVE_LIST.to_string(),
        ListSource::Bundled => {
            let from = list
                .fetched_at
                .map(|at| format!(", from {}", DateTime::<Utc>::from(at).format("%Y-%m-%d")))
                .unwrap_or_default();
            format!(
                "directory.rns.recipes did not answer ({}), so this is the list shipped with Coyote{from}. Some entries may be offline.",
                list.live_error.as_deref().unwrap_or_default(),
            )
        }
    }
}

/// The picks, `None` when a question went unanswered.
fn ask_picks<'a>(
    prompter: &dyn Prompter,
    entries: &'a [Candidate],
    start: usize,
) -> Result<Option<Vec<&'a Candidate>>> {
    let mut options = vec![PICK_FOR_ME.to_string(), PICK_UP_TO_THREE.to_string()];
    if entries
        .iter()
        .any(|entry| entry.hidden_reason.is_some() && offerable(entry, true))
    {
        options.push(PICK_FROM_ALL.to_string());
    }
    let Some(choice) = pick(prompter, CHOOSE_QUESTION, options)? else {
        return Ok(None);
    };
    match choice.as_str() {
        PICK_FOR_ME => Ok(Some(pick_for_me(entries, start))),
        PICK_UP_TO_THREE => pick_by_hand(prompter, entries, false),
        _ => pick_by_hand(prompter, entries, true),
    }
}

fn pick_by_hand<'a>(
    prompter: &dyn Prompter,
    entries: &'a [Candidate],
    show_all: bool,
) -> Result<Option<Vec<&'a Candidate>>> {
    let mut picked: Vec<&Candidate> = Vec::new();
    while picked.len() < MAX_PICKS {
        let left: Vec<&Candidate> = entries
            .iter()
            .filter(|entry| offerable(entry, show_all))
            .filter(|entry| !picked.iter().any(|p| p.name == entry.name))
            .collect();
        if left.is_empty() {
            break;
        }
        let mut options = Vec::new();
        if !picked.is_empty() {
            options.push(DONE.to_string());
        }
        options.extend(left.iter().map(|entry| option_text(entry)));
        let question = format!(
            "Pick public entry {} of up to {MAX_PICKS}",
            picked.len() + 1
        );
        let Some(choice) = pick(prompter, &question, options)? else {
            return Ok(None);
        };
        if choice == DONE {
            break;
        }
        picked.extend(left.into_iter().find(|entry| option_text(entry) == choice));
    }
    Ok(Some(picked))
}

fn pick(prompter: &dyn Prompter, question: &str, options: Vec<String>) -> Result<Option<String>> {
    pick_one(
        prompter,
        Pick {
            group: "network",
            verb: "find",
            question,
            options,
            help: None,
        },
    )
}

fn option_text(entry: &Candidate) -> String {
    let marked = match entry.hidden_reason {
        Some(Hidden::I2p) => " (I2P)",
        Some(Hidden::Yggdrasil) => " (Yggdrasil)",
        None => "",
    };
    format!(
        "{} -- {}{marked}",
        entry.name,
        address(&entry.host, entry.port)
    )
}

/// `host:port`, an IPv6 address in brackets, or the host alone for an I2P entry.
fn address(host: &str, port: Option<u16>) -> String {
    match port {
        Some(port) if host.contains(':') => format!("[{host}]:{port}"),
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// `discover_interfaces = yes`, as the preview and the steps by hand spell a setting.
fn setting_line(setting: Setting) -> String {
    let value = match setting {
        Setting::DiscoverInterfaces(true) => "yes".to_string(),
        Setting::DiscoverInterfaces(false) => "no".to_string(),
        Setting::AutoconnectDiscoveredInterfaces(count) => count.to_string(),
    };
    format!("{} = {value}", setting.key())
}

fn preview_text(path: &Path, rows: &[PreviewRow]) -> String {
    let width = rows
        .iter()
        .filter_map(|row| match row {
            PreviewRow::Set { setting, .. } => Some(setting_line(*setting).len()),
            PreviewRow::Add { .. } => None,
        })
        .max()
        .unwrap_or_default();
    let mut lines = vec![format!(
        "Coyote will change the mesh service (rnsd) config at {}:",
        path.display()
    )];
    lines.extend(rows.iter().map(|row| match row {
        PreviewRow::Add {
            name,
            host,
            port,
            keep,
        } => {
            let how_long = if *keep {
                "kept for good"
            } else {
                "used until the mesh service finds others"
            };
            format!("  add  {name}  {}, {how_long}", address(host, *port))
        }
        PreviewRow::Set { setting, now } => format!(
            "  set  {:width$}  (now: {})",
            setting_line(*setting),
            now.as_deref().unwrap_or(NOT_SET)
        ),
    }));
    lines.push(format!("The old file is kept as {}.", backup_name(path)));
    lines.join("\n")
}

fn backup_name(path: &Path) -> String {
    format!(
        "{}.bak",
        path.file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default()
    )
}

fn written_text(path: &Path, backup: &Path) -> String {
    format!(
        "Wrote the change to {}; the old file is {}.",
        path.display(),
        backup
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default()
    )
}

fn already_text(path: &Path, names: &[String]) -> String {
    format!(
        "{} already has {} and the discovery settings.",
        path.display(),
        quoted_names(names)
    )
}

fn private_refusal(entry: &Candidate) -> String {
    format!(
        "Nothing was changed: {} ({}) points to a private or local address now, so Coyote will not add it. Pick another entry.",
        entry.name, entry.host
    )
}

/// What to change by hand when Coyote cannot write the file: the blocks `steps` holds,
/// then the settings the preview listed.
fn manual_text(path: &Path, reason: &str, steps: &[ManualStep], rows: &[PreviewRow]) -> String {
    let blocks: Vec<&str> = steps
        .iter()
        .filter_map(|step| match step {
            ManualStep::AddBlock { text } => Some(text.as_str()),
            ManualStep::RemoveBlock { .. } | ManualStep::SetKey { .. } => None,
        })
        .collect();
    let settings: Vec<String> = rows
        .iter()
        .filter_map(|row| match row {
            PreviewRow::Set { setting, .. } => Some(setting_line(*setting)),
            PreviewRow::Add { .. } => None,
        })
        .collect();
    let mut text = format!(
        "Coyote cannot write {} ({reason}). To make the change yourself, ",
        path.display()
    );
    if blocks.is_empty() {
        text.push_str("set these under [reticulum]:");
    } else {
        text.push_str("add this under [interfaces]:");
        for line in blocks.iter().flat_map(|block| block.lines()) {
            text.push_str(&format!("\n  {line}"));
        }
        if !settings.is_empty() {
            text.push_str("\nand set these under [reticulum]:");
        }
    }
    for line in settings {
        text.push_str(&format!("\n  {line}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::super::service_restart::fakes::{
        KICKSTART, LAUNCHCTL_PRINT, Probe, Tools, running_agent,
    };
    use super::super::service_restart::restart_preview;
    use super::*;
    use crate::mesh::public_nodes::{Kind, Network};
    use crate::mesh::service_restart::{InterfaceHosts, Service, ServiceKind};
    use crate::mesh::test_support::TempDir;
    use serde_json::{Value, json};
    use serial_test::serial;
    use std::io;
    use std::net::IpAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TEMPLATE: &str = include_str!("../../../scripts/reticulum.config.tmpl");

    fn tcp(name: &str, host: &str) -> Value {
        json!({
            "id": 1, "name": name, "type": "tcp", "typeName": "TCPClientInterface",
            "network": "clearnet", "host": host, "port": 4242, "status": "online",
            "config": format!(
                "[[{name}]]\n  type = TCPClientInterface\n  enabled = yes\n  target_host = {host}\n  target_port = 4242"
            ),
        })
    }

    fn i2p(name: &str, host: &str) -> Value {
        json!({
            "id": 2, "name": name, "type": "i2p", "typeName": "I2PInterface",
            "network": "i2p", "host": host, "port": null, "status": "online",
            "config": format!("[[{name}]]\n  type = I2PInterface\n  enabled = yes\n  peers = {host}"),
        })
    }

    /// The live directory, answering one request with `rows`.
    async fn directory(rows: Vec<Value>) -> String {
        let body = json!({ "data": rows }).to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body.as_bytes()).await.unwrap();
        });
        format!("http://{addr}/api/directory")
    }

    async fn two_operators() -> String {
        directory(vec![tcp("A", "a.alpha.org"), tcp("B", "b.beta.net")]).await
    }

    fn config_dir() -> TempDir {
        let dir = TempDir::new("network-find");
        fs::write(dir.path.join("config"), TEMPLATE).unwrap();
        dir
    }

    fn config_path(dir: &TempDir) -> PathBuf {
        dir.path.join("config")
    }

    /// Answers names from `answers`; any other name fails to resolve.
    struct FakeResolver {
        answers: Vec<(&'static str, IpAddr)>,
    }

    #[async_trait::async_trait]
    impl HostResolver for FakeResolver {
        async fn resolve(&self, host: &str, _port: u16) -> io::Result<Vec<IpAddr>> {
            let found: Vec<IpAddr> = self
                .answers
                .iter()
                .filter(|(name, _)| *name == host)
                .map(|(_, ip)| *ip)
                .collect();
            if found.is_empty() {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok(found)
        }
    }

    const NO_NAMES: FakeResolver = FakeResolver {
        answers: Vec::new(),
    };

    /// The macOS service manager with the relay script's agent running the mesh service
    /// with the config in `dir`.
    fn agent_in(dir: &Path) -> Tools {
        let printed = running_agent(&dir.display().to_string());
        Tools::new(move |call| match call {
            "id -u" => (0, "501\n".to_string()),
            LAUNCHCTL_PRINT => (0, printed.clone()),
            _ => (0, String::new()),
        })
    }

    fn agent(dir: &Path) -> Service {
        Service {
            kind: ServiceKind::LaunchdAgent {
                domain: "gui/501".to_string(),
            },
            config_dir: dir.to_path_buf(),
        }
    }

    fn online(names: &[&str]) -> Option<Vec<InterfaceHosts>> {
        Some(
            names
                .iter()
                .map(|name| InterfaceHosts {
                    name: format!("TCPInterface[Coyote: {name}/{name}.example:4242]"),
                    short_name: format!("Coyote: {name}"),
                    kind: "TCPClientInterface".to_string(),
                    hosts: None,
                    online: true,
                    spawned: false,
                })
                .collect(),
        )
    }

    struct Run<'a> {
        dir: &'a TempDir,
        url: &'a str,
        platform: Platform,
        tools: &'a Tools,
        probe: &'a Probe,
        resolver: &'a FakeResolver,
    }

    async fn find(run: Run<'_>, keep: bool, yes: bool) -> Result<()> {
        let rnsd = MeshRnsd::default();
        let deps = FindDeps {
            list_url: run.url,
            platform: run.platform,
            locator: RnsdLocator {
                dir_override: Some(run.dir.path.clone()),
            },
            rnsd: &rnsd,
            tools: run.tools,
            probe: run.probe,
            resolver: run.resolver,
            start: 0,
        };
        find_with(&prompt_script::Scripted, deps, keep, yes).await
    }

    fn selected(text: &str) -> PromptAnswer {
        PromptAnswer::Selected(text.to_string())
    }

    fn preview_of_both(path: &Path) -> String {
        format!(
            "Coyote will change the mesh service (rnsd) config at {}:\n  \
             add  A  a.alpha.org:4242, used until the mesh service finds others\n  \
             add  B  b.beta.net:4242, used until the mesh service finds others\n  \
             set  discover_interfaces = yes              (now: not set)\n  \
             set  autoconnect_discovered_interfaces = 3  (now: not set)\n\
             The old file is kept as config.bak.",
            path.display()
        )
    }

    #[tokio::test]
    #[serial]
    async fn yes_writes_the_entries_picked_for_me_and_restarts_the_mesh_service() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let dir = config_dir();
        let url = two_operators().await;
        let tools = agent_in(&dir.path);
        let probe = Probe::new(online(&["A", "B"]));
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, true).await.unwrap();

        let path = config_path(&dir);
        assert_eq!(
            capture::stdout_lines(),
            [
                LOOKING_UP.to_string(),
                LIVE_LIST.to_string(),
                PRIVACY_NOTICE.to_string(),
                preview_of_both(&path),
                format!(
                    "Wrote the change to {}; the old file is config.bak.",
                    path.display()
                ),
                restart_preview(&agent(&dir.path), &path),
                "Restarting the mesh service through the `com.coyote.rnsd` launchd agent..."
                    .to_string(),
                "The mesh service restarted and loaded the change: 'A' and 'B' are online."
                    .to_string(),
            ]
        );
        assert_eq!(
            tools.calls(),
            [
                "id -u",
                LAUNCHCTL_PRINT,
                "id -u",
                LAUNCHCTL_PRINT,
                KICKSTART
            ]
        );
        let [choose] = prompt_script::requests().try_into().unwrap();
        assert_eq!(choose.question, CHOOSE_QUESTION);
        assert_eq!(choose.options, [PICK_FOR_ME, PICK_UP_TO_THREE]);

        let written = fs::read_to_string(&path).unwrap();
        for line in [
            "[[Coyote: A]]",
            "target_host = a.alpha.org",
            "[[Coyote: B]]",
            "bootstrap_only = Yes",
            "discover_interfaces = Yes",
            "autoconnect_discovered_interfaces = 3",
        ] {
            assert!(written.contains(line), "{line} missing from {written}");
        }
        assert_eq!(
            fs::read_to_string(dir.path.join("config.bak")).unwrap(),
            TEMPLATE
        );
    }

    #[tokio::test]
    #[serial]
    async fn picking_by_hand_offers_done_after_the_first_pick_and_esc_changes_nothing() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[
            selected(PICK_UP_TO_THREE),
            selected("B -- b.beta.net:4242"),
            PromptAnswer::Cancelled,
        ]);
        let dir = config_dir();
        let url = directory(vec![
            tcp("A", "a.alpha.org"),
            tcp("B", "b.beta.net"),
            i2p("I2P hub", "abcdef.b32.i2p"),
        ])
        .await;
        let tools = Tools::new(|_| panic!("nothing is detected before the picks"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, false).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [LOOKING_UP, LIVE_LIST, NOTHING_CHANGED]
        );
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        let requests = prompt_script::requests();
        let asked: Vec<(&str, &[String])> = requests
            .iter()
            .map(|req| (req.question.as_str(), req.options.as_slice()))
            .collect();
        assert_eq!(
            asked,
            [
                (
                    CHOOSE_QUESTION,
                    &[
                        PICK_FOR_ME.to_string(),
                        PICK_UP_TO_THREE.to_string(),
                        PICK_FROM_ALL.to_string()
                    ][..]
                ),
                (
                    "Pick public entry 1 of up to 3",
                    &[
                        "A -- a.alpha.org:4242".to_string(),
                        "B -- b.beta.net:4242".to_string()
                    ][..]
                ),
                (
                    "Pick public entry 2 of up to 3",
                    &[DONE.to_string(), "A -- a.alpha.org:4242".to_string()][..]
                ),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn picking_from_all_marks_hidden_entries_and_a_declined_write_changes_nothing() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks_and_answers(
            &[
                selected(PICK_FROM_ALL),
                selected("I2P hub -- abcdef.b32.i2p (I2P)"),
                selected("Ygg -- [200:cea:10::1]:4242 (Yggdrasil)"),
                selected("A -- a.alpha.org:4242"),
            ],
            &[false],
        );
        let dir = config_dir();
        let url = directory(vec![
            tcp("A", "a.alpha.org"),
            i2p("I2P hub", "abcdef.b32.i2p"),
            tcp("Ygg", "200:cea:10::1"),
        ])
        .await;
        let tools = Tools::new(|_| (0, String::new()));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::Other,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, true, false).await.unwrap();

        let preview = format!(
            "Coyote will change the mesh service (rnsd) config at {}:\n  \
             add  I2P hub  abcdef.b32.i2p, kept for good\n  \
             add  Ygg  [200:cea:10::1]:4242, kept for good\n  \
             add  A  a.alpha.org:4242, kept for good\n  \
             set  discover_interfaces = yes              (now: not set)\n  \
             set  autoconnect_discovered_interfaces = 3  (now: not set)\n\
             The old file is kept as config.bak.",
            config_path(&dir).display()
        );
        assert_eq!(
            capture::stdout_lines(),
            [
                LOOKING_UP.to_string(),
                LIVE_LIST.to_string(),
                PRIVACY_NOTICE.to_string(),
                preview,
                NOTHING_CHANGED.to_string(),
            ]
        );
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        let confirm = prompt_script::requests().pop().unwrap();
        assert_eq!(confirm.question, WRITE_QUESTION);
        assert_eq!(confirm.default, Some(json!(false)));
    }

    #[tokio::test]
    #[serial]
    async fn the_bundled_list_is_offered_when_the_directory_does_not_answer() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[PromptAnswer::Cancelled]);
        let dir = config_dir();
        let tools = Tools::new(|_| panic!("nothing is detected before the picks"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: "http://127.0.0.1:1/",
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, false).await.unwrap();

        let lines = capture::stdout_lines();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], LOOKING_UP);
        let date = DateTime::<Utc>::from(bundled(Platform::MacOs).fetched_at.unwrap())
            .format("%Y-%m-%d")
            .to_string();
        assert!(
            lines[1].starts_with(
                "directory.rns.recipes did not answer (the directory could not be reached"
            ),
            "{}",
            lines[1]
        );
        assert!(
            lines[1].ends_with(&format!(
                "), so this is the list shipped with Coyote, from {date}. Some entries may be offline."
            )),
            "{}",
            lines[1]
        );
        assert_eq!(lines[2], NOTHING_CHANGED);
    }

    #[tokio::test]
    #[serial]
    async fn a_list_with_nothing_this_machine_can_use_changes_nothing() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[]);
        let dir = config_dir();
        let url = directory(vec![i2p("I2P hub", "abcdef.b32.i2p")]).await;
        let tools = Tools::new(|_| panic!("nothing is detected for an empty list"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, false).await.unwrap();

        assert_eq!(capture::stdout_lines(), [LOOKING_UP, LIVE_LIST, EMPTY_LIST]);
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn without_a_terminal_only_the_usage_follows_the_list() {
        let usage = {
            let _capture = capture::install();
            MeshOutput.usage("network", "find");
            capture::stdout_lines()
        };
        let _capture = capture::install();
        let _script = prompt_script::install_non_interactive();
        let dir = config_dir();
        let url = two_operators().await;
        let tools = Tools::new(|_| panic!("nothing is detected without a terminal"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, true).await.unwrap();

        let mut expected = vec![LOOKING_UP.to_string(), LIVE_LIST.to_string()];
        expected.extend(usage);
        assert_eq!(capture::stdout_lines(), expected);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn a_service_reading_another_config_is_refused_before_writing() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let dir = config_dir();
        let elsewhere = dir.path.join("elsewhere");
        let url = two_operators().await;
        let tools = agent_in(&elsewhere);
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, true).await.unwrap();

        let path = config_path(&dir);
        assert_eq!(
            capture::stdout_lines(),
            [
                LOOKING_UP.to_string(),
                LIVE_LIST.to_string(),
                PRIVACY_NOTICE.to_string(),
                other_config_refusal(&agent(&elsewhere), &path),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE);
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_host_that_now_resolves_to_a_private_address_is_refused_before_writing() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let dir = config_dir();
        let url = two_operators().await;
        let tools = Tools::new(|_| (0, String::new()));
        let probe = Probe::new(None);
        let resolver = FakeResolver {
            answers: vec![
                ("a.alpha.org", "8.8.8.8".parse().unwrap()),
                ("b.beta.net", "192.168.1.20".parse().unwrap()),
            ],
        };
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::Other,
            tools: &tools,
            probe: &probe,
            resolver: &resolver,
        };

        find(run, false, true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [
                LOOKING_UP,
                LIVE_LIST,
                PRIVACY_NOTICE,
                "Nothing was changed: B (b.beta.net) points to a private or local address now, so Coyote will not add it. Pick another entry.",
            ]
        );
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
    }

    /// The config once both entries and the discovery settings were written.
    async fn written_before(dir: &TempDir) {
        let url = two_operators().await;
        let tools = Tools::new(|_| (0, String::new()));
        let probe = Probe::new(None);
        let run = Run {
            dir,
            url: &url,
            platform: Platform::Other,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        find(run, false, true).await.unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn entries_already_written_and_online_get_both_lines_and_no_offer() {
        let dir = config_dir();
        written_before(&dir).await;
        let written = fs::read_to_string(config_path(&dir)).unwrap();
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let url = two_operators().await;
        let tools = Tools::new(|_| panic!("nothing is detected for a change already loaded"));
        let probe = Probe::new(online(&["A", "B"]));
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, false).await.unwrap();

        let path = config_path(&dir);
        assert_eq!(
            capture::stdout_lines()[3..],
            [
                format!(
                    "{} already has 'A' and 'B' and the discovery settings.",
                    path.display()
                ),
                "Nothing changed: the mesh service already has 'A' and 'B'.".to_string(),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
        assert_eq!(probe.polls(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn entries_already_written_but_offline_still_get_the_restart_offer() {
        let dir = config_dir();
        written_before(&dir).await;
        let _capture = capture::install();
        let _script = prompt_script::install_picks_and_answers(&[selected(PICK_FOR_ME)], &[false]);
        let url = two_operators().await;
        let tools = agent_in(&dir.path);
        let probe = Probe::new(online(&["A"]));
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, false).await.unwrap();

        let path = config_path(&dir);
        let lines = capture::stdout_lines();
        assert_eq!(
            lines[3..5],
            [
                format!(
                    "{} already has 'A' and 'B' and the discovery settings.",
                    path.display()
                ),
                restart_preview(&agent(&dir.path), &path),
            ]
        );
        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
    }

    #[tokio::test]
    #[serial]
    async fn writing_only_the_settings_does_not_claim_the_entries_were_loaded() {
        let dir = config_dir();
        written_before(&dir).await;
        let path = config_path(&dir);
        let without_settings: String = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| {
                !line.contains("discover_interfaces")
                    && !line.contains("autoconnect_discovered_interfaces")
            })
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without_settings).unwrap();
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let url = two_operators().await;
        let tools = agent_in(&dir.path);
        let probe = Probe::new(online(&["A", "B"]));
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        find(run, false, true).await.unwrap();

        let lines = capture::stdout_lines();
        assert_eq!(
            lines[3],
            format!(
                "Coyote will change the mesh service (rnsd) config at {}:\n  \
                 set  discover_interfaces = yes              (now: not set)\n  \
                 set  autoconnect_discovered_interfaces = 3  (now: not set)\n\
                 The old file is kept as config.bak.",
                path.display()
            )
        );
        assert_eq!(
            lines.last().unwrap(),
            "The mesh service restarted. Coyote cannot check the discovery settings from here."
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_config_that_cannot_be_located_is_refused_with_its_own_reason() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[]);
        let dir = TempDir::new("network-find-missing");
        let tools = Tools::new(|_| panic!("nothing is detected without a config"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: "http://127.0.0.1:1/",
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        let err = find(run, false, true).await.unwrap_err();

        let rnsd = MeshRnsd::default();
        let locator = RnsdLocator {
            dir_override: Some(dir.path.clone()),
        };
        assert_eq!(
            format!("{err:#}"),
            format!("{:#}", rns_block::locate(&locator, &rnsd).unwrap_err())
        );
        assert!(capture::stdout_lines().is_empty());
    }

    #[test]
    fn a_change_made_by_hand_lists_the_blocks_then_the_settings() {
        let path = Path::new("/etc/reticulum/config");
        let block = ManualStep::AddBlock {
            text: "  # Added by Coyote (managed entry)\n  [[Coyote: A]]\n    type = TCPClientInterface\n"
                .to_string(),
        };
        let set = |setting| PreviewRow::Set { setting, now: None };
        let add = PreviewRow::Add {
            name: "A".to_string(),
            host: "a.alpha.org".to_string(),
            port: Some(4242),
            keep: false,
        };
        let settings = [
            set(Setting::DiscoverInterfaces(true)),
            set(Setting::AutoconnectDiscoveredInterfaces(3)),
        ];
        let mut both = vec![add.clone()];
        both.extend(settings.clone());
        let lead = "Coyote cannot write /etc/reticulum/config (/etc/reticulum/config is read-only). To make the change yourself,";
        let reason = "/etc/reticulum/config is read-only";
        assert_eq!(
            manual_text(path, reason, std::slice::from_ref(&block), &both),
            format!(
                "{lead} add this under [interfaces]:\n    # Added by Coyote (managed entry)\n    [[Coyote: A]]\n      type = TCPClientInterface\n\
                 and set these under [reticulum]:\n  discover_interfaces = yes\n  autoconnect_discovered_interfaces = 3"
            )
        );
        assert_eq!(
            manual_text(path, reason, std::slice::from_ref(&block), &[add]),
            format!(
                "{lead} add this under [interfaces]:\n    # Added by Coyote (managed entry)\n    [[Coyote: A]]\n      type = TCPClientInterface"
            )
        );
        assert_eq!(
            manual_text(path, reason, &[], &settings),
            format!(
                "{lead} set these under [reticulum]:\n  discover_interfaces = yes\n  autoconnect_discovered_interfaces = 3"
            )
        );
    }

    #[test]
    fn every_text_keeps_to_the_glossary() {
        let path = Path::new("/home/ada/.config/rns/config");
        let entry = Candidate {
            name: "A".to_string(),
            kind: Kind::Tcp,
            written_as: Kind::Tcp,
            network: Network::Clearnet,
            host: "a.alpha.org".to_string(),
            port: Some(4242),
            network_name: None,
            ifac: false,
            supported_here: true,
            hidden_reason: None,
        };
        let rows = [
            PreviewRow::Add {
                name: "A".to_string(),
                host: "a.alpha.org".to_string(),
                port: Some(4242),
                keep: true,
            },
            PreviewRow::Set {
                setting: Setting::DiscoverInterfaces(true),
                now: Some("No".to_string()),
            },
        ];
        let bundled_list = CandidateList {
            live_error: Some("the directory answered with HTTP 500".to_string()),
            ..bundled(Platform::Linux)
        };
        let texts = [
            LOOKING_UP.to_string(),
            LIVE_LIST.to_string(),
            EMPTY_LIST.to_string(),
            CHOOSE_QUESTION.to_string(),
            PICK_FOR_ME.to_string(),
            PICK_UP_TO_THREE.to_string(),
            PICK_FROM_ALL.to_string(),
            DONE.to_string(),
            PRIVACY_NOTICE.to_string(),
            WRITE_QUESTION.to_string(),
            source_text(&bundled_list),
            preview_text(path, &rows).replace("(rnsd)", ""),
            written_text(path, &path.with_file_name("config.bak")),
            already_text(path, &["A".to_string()]),
            private_refusal(&entry),
            manual_text(path, "it is read-only", &[], &rows).replace("[reticulum]", ""),
        ];
        for text in texts {
            assert_eq!(
                crate::mesh::vocabulary::retired_terms(&text),
                Vec::<&str>::new(),
                "{text}"
            );
        }
    }
}
