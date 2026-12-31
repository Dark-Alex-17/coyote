use super::service_restart::{
    RestartCheck, RestartRequest, other_config_refusal, quoted_names, restart_check, say_restart,
};
use super::*;
use crate::config::mesh_config::MeshRnsd;
use crate::config::rns_block::{self, Applied, ManualStep, RnsConfig, Setting};
use crate::mesh::RnsdLocator;
use crate::mesh::platform::Platform;
use crate::mesh::public_nodes::{
    AddedEntry, Candidate, CandidateList, DIRECTORY_URL, EntryState, Hidden, HostResolver,
    ListSource, PreviewRow, RemovePlan, SystemResolver, WiderNetwork, added_entries, added_entry,
    bundled, candidates, directory_client, entry_states, first_private, is_last_with_discovery,
    offerable, pick_for_me, plan_add, plan_remove, read_wider,
};
use crate::mesh::rnsd_writes::RnsdWrites;
use crate::mesh::service_restart::{
    ConfigProbe, Detection, InterfaceProbe, ServiceTools, SystemTools, Unidentified, detect,
};

use log::{Level, log, warn};

const LOOKING_UP: &str = "Looking up public entries...";
const LIVE_LIST: &str = "Public entries from directory.rns.recipes, fetched just now.";
pub(crate) const EMPTY_LIST: &str =
    "No public entry in the list works on this machine. Nothing was changed.";

pub(crate) const CHOOSE_QUESTION: &str = "How do you want to choose?";
pub(crate) const PICK_FOR_ME: &str = "Pick for me: 2 entries run by different operators";
pub(crate) const PICK_UP_TO_THREE: &str = "Let me pick 1 to 3";
pub(crate) const PICK_FROM_ALL: &str = "Let me pick from all, I2P and Yggdrasil entries included";
pub(crate) const DONE: &str = "Done";
pub(crate) const MAX_PICKS: usize = 3;

pub(crate) const PRIVACY_NOTICE: &str = "Before you add a public entry:\n  \
     - Everyone on the public network can see this session when it is seen online, its display name included.\n  \
     - Strangers can send this session a request to be trusted. Only sessions you trust get in.\n  \
     - This machine passes other people's traffic along on the public network.\n  \
     - Messages stay end-to-end encrypted.";

pub(crate) const WRITE_QUESTION: &str = "Write this change?";
const STALE_FIND: &str = "The mesh service config changed while the question was open; nothing was changed. Run `.mesh network find` again.";
const STALE_REMOVE: &str = "The mesh service config changed while the question was open; nothing was changed. Run `.mesh network remove` again.";
const NOT_SET: &str = "not set";

pub(crate) const WAITS_FOR_RESTART: &str =
    "An entry that waits for a restart is loaded when the mesh service restarts.";
pub(crate) const NO_ANSWER: &str =
    "The mesh service did not answer, so Coyote cannot tell which entries are connected.";

/// `.mesh network find`: adds public entries to the mesh service config, then offers to
/// restart the mesh service so it loads them.
pub(super) async fn network_find(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_args(rest, &["--keep", "--yes"], "network", "find")?;
    let rnsd = &ctx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    find_with(
        ctx.prompter.as_ref(),
        system_deps(rnsd, &probe, &writes),
        args.has("--keep"),
        args.has("--yes"),
    )
    .await
}

/// The public entries `.mesh network find` offers and how to choose among them. Prints the
/// lookup line while the directory is asked.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_find_candidates(cx: &CoreCx<'_>) -> Result<Candidates> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    candidates_with(&system_deps(rnsd, &probe, &writes)).await
}

/// What writing `choice` asks first: the preview of the change and its question, `None`
/// when the config has every pick already, or the refusal that ends the command.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_find_confirm(
    cx: &CoreCx<'_>,
    choice: &FindChoice,
) -> Result<Confirmation<Option<Ask>>> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    find_confirm_with(&system_deps(rnsd, &probe, &writes), choice).await
}

/// Writes `choice` into the mesh service config and finds what follows: a restart to offer
/// or the line said instead. `consent` must be the token of the preview as it is now.
/// Another service's config and a private address are refused by `network_find_confirm`,
/// so a caller asks it first and passes its token.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_find_core(
    cx: &CoreCx<'_>,
    choice: FindChoice,
    consent: Consent,
) -> Result<FindDone> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    find_core_with(&system_deps(rnsd, &probe, &writes), choice, consent).await
}

fn system_deps<'a>(
    rnsd: &'a MeshRnsd,
    probe: &'a ConfigProbe,
    writes: &'a RnsdWrites,
) -> FindDeps<'a> {
    FindDeps {
        list_url: DIRECTORY_URL,
        platform: Platform::current(),
        locator: RnsdLocator::default(),
        rnsd,
        tools: &SystemTools,
        probe,
        resolver: &SystemResolver,
        writes,
        start: rand::random::<u32>() as usize,
    }
}

/// The public entry list `.mesh network find` offers from.
pub(crate) struct Candidates {
    pub(crate) list: CandidateList,
    /// Where the list came from, as the line above it says.
    pub(crate) source: String,
    /// The answers to `CHOOSE_QUESTION`; empty when no entry works on this machine, which
    /// `EMPTY_LIST` says.
    pub(crate) options: Vec<String>,
    start: usize,
}

impl Candidates {
    /// The entries `PICK_FOR_ME` adds.
    pub(crate) fn picked_for_me(&self) -> Vec<Candidate> {
        pick_for_me(&self.list.entries, self.start)
            .into_iter()
            .cloned()
            .collect()
    }
}

/// The entries to add and whether the mesh service keeps them for good.
pub(crate) struct FindChoice {
    pub(crate) picks: Vec<Candidate>,
    pub(crate) keep: bool,
}

/// What a find came to: its outcome line, then what follows it about the restart.
pub(crate) struct FindDone {
    pub(crate) outcome: CoreOutcome,
    /// An error means the outcome stands but what follows it could not be worked out.
    pub(crate) restart: Result<RestartCheck>,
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
    writes: &'a RnsdWrites,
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
    let candidates = candidates_with(&deps).await?;
    // The reason the directory gave can hold a URL, which a hint rewrite must not touch.
    out_path_text(&candidates.source);
    if candidates.options.is_empty() {
        out_text(EMPTY_LIST);
        return Ok(());
    }
    let Some(picks) = ask_picks(prompter, &candidates)? else {
        // With no terminal the first question has printed the usage instead.
        if can_ask() {
            out_text(NOTHING_CHANGED);
        }
        return Ok(());
    };
    out_text(PRIVACY_NOTICE);
    let choice = FindChoice { picks, keep };
    let consent = match find_confirm_with(&deps, &choice).await? {
        Confirmation::Settled(lines) => {
            for line in lines {
                MeshOutput.say(line);
            }
            return Ok(());
        }
        Confirmation::Needed(Some(ask)) => {
            let preview = ask.confirm.text().plain();
            out_path_text(&preview);
            if !confirm_preview_or_flag(prompter, &preview, &ask.question, "--yes", yes)? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            ask.confirm.consent_for(None)
        }
        Confirmation::Needed(None) => Consent::Yes,
    };
    let done = find_core_with(&deps, choice, consent).await?;
    say_outcome_skipping_default(done.outcome);
    say_restart(prompter, deps.tools, deps.probe, done.restart?, yes).await
}

/// Locates the config first, so a config that cannot be found fails before the lookup
/// line, then asks the directory, falling back to the list shipped with Coyote.
async fn candidates_with(deps: &FindDeps<'_>) -> Result<Candidates> {
    rns_block::locate(&deps.locator, deps.rnsd)?;
    out_text(LOOKING_UP);
    let list = match directory_client() {
        Ok(client) => candidates(&client, deps.list_url, deps.platform).await,
        Err(err) => CandidateList {
            live_error: Some(format!("{err:#}")),
            ..bundled(deps.platform)
        },
    };
    Ok(Candidates {
        source: source_text(&list),
        options: choose_options(&list.entries),
        list,
        start: deps.start,
    })
}

/// Every answer to `CHOOSE_QUESTION`, the hidden entries' only when one of them works here;
/// none when no shown entry does.
fn choose_options(entries: &[Candidate]) -> Vec<String> {
    if !entries.iter().any(|entry| offerable(entry, false)) {
        return Vec::new();
    }
    let mut options = vec![PICK_FOR_ME.to_string(), PICK_UP_TO_THREE.to_string()];
    if entries
        .iter()
        .any(|entry| entry.hidden_reason.is_some() && offerable(entry, true))
    {
        options.push(PICK_FROM_ALL.to_string());
    }
    options
}

/// The token a find's preview is agreed to with: a digest of the preview, which the core
/// rebuilds from the config as it is when it writes.
fn preview_token(preview: &str) -> String {
    hex_lower(&Sha256::digest(preview.as_bytes()))
}

async fn find_confirm_with(
    deps: &FindDeps<'_>,
    choice: &FindChoice,
) -> Result<Confirmation<Option<Ask>>> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    let picks: Vec<&Candidate> = choice.picks.iter().collect();
    let plan = plan_add(&rns, &picks, choice.keep)?;
    if plan.rows.is_empty() {
        return Ok(Confirmation::Needed(None));
    }
    if let Detection::NotFound(Unidentified::OtherConfig(service)) =
        detect(deps.tools, deps.platform, rns.path()).await
    {
        return Ok(Confirmation::Settled(vec![
            NoticeText::default().peer(other_config_refusal(&service, rns.path())),
        ]));
    }
    if let Some(private) = first_private(deps.resolver, &picks).await {
        return Ok(Confirmation::Settled(vec![
            NoticeText::default().peer(private_refusal(private)),
        ]));
    }
    let preview = preview_text(rns.path(), &plan.rows);
    Ok(Confirmation::Needed(Some(Ask {
        confirm: Confirm::Preview {
            token: preview_token(&preview),
            text: NoticeText::default().peer(preview),
        },
        question: WRITE_QUESTION.to_string(),
    })))
}

/// The service manager is not asked again here: the confirmation checked the service
/// before the preview, and the restart check asks once more after the write.
async fn find_core_with(
    deps: &FindDeps<'_>,
    choice: FindChoice,
    consent: Consent,
) -> Result<FindDone> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    let picks: Vec<&Candidate> = choice.picks.iter().collect();
    let plan = plan_add(&rns, &picks, choice.keep)?;
    // An unchanged file is checked against every pick, a written one against what was written.
    let (line, applied, changes) = if plan.rows.is_empty() {
        let line = NoticeText::default().peer(already_text(rns.path(), &plan.already));
        (line, Applied::Unchanged, &plan.intended)
    } else {
        let token = preview_token(&preview_text(rns.path(), &plan.rows));
        if !matches!(&consent, Consent::Token(given) if *given == token) {
            bail!(STALE_FIND);
        }
        let applied = rns.apply(&plan.apply)?;
        let line = match &applied {
            Applied::Written { backup } => {
                record_inserted(deps.writes, rns.target(), &plan.inserted);
                NoticeText::default().peer(written_text(rns.path(), backup))
            }
            Applied::Manual {
                path,
                reason,
                steps,
            } => NoticeText::default().peer(manual_text(path, reason, steps, &plan.rows)),
            Applied::Unchanged => NoticeText::default(),
        };
        (line, applied, &plan.apply)
    };
    let restart = restart_check(
        deps.tools,
        deps.probe,
        deps.platform,
        RestartRequest {
            config_path: rns.path(),
            changes,
            applied: &applied,
        },
    )
    .await;
    Ok(FindDone {
        outcome: CoreOutcome {
            text: line,
            warnings: Vec::new(),
        },
        restart,
    })
}

/// `.mesh network list`: the public entries Coyote added and whether each is connected.
pub(super) async fn network_list(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "network", "list")?;
    let rnsd = &ctx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    list_with(system_list_deps(rnsd, &probe)).await
}

/// The public entries Coyote added with what the running mesh service shows of each.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_list_core(cx: &CoreCx<'_>) -> Result<NetworkList> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    list_rows_with(&system_list_deps(rnsd, &probe)).await
}

fn system_list_deps<'a>(rnsd: &'a MeshRnsd, probe: &'a ConfigProbe) -> ListDeps<'a> {
    ListDeps {
        locator: RnsdLocator::default(),
        rnsd,
        probe,
    }
}

/// What `list_with` reads, so a test can stand in for the config and the mesh service.
pub(super) struct ListDeps<'a> {
    locator: RnsdLocator,
    rnsd: &'a MeshRnsd,
    probe: &'a dyn InterfaceProbe,
}

/// The public entries Coyote added to the mesh service config at `path`, in file order.
/// Names and hosts are as the config holds them, unsanitised.
pub(crate) struct NetworkList {
    pub(crate) path: PathBuf,
    pub(crate) rows: Vec<NetworkRow>,
    /// Whether the config has the mesh service discover other entries.
    pub(crate) discovery: bool,
}

/// One added entry and how the running mesh service holds it.
pub(crate) struct NetworkRow {
    pub(crate) entry: AddedEntry,
    pub(crate) state: EntryState,
}

/// Prints what `list_rows_with` finds.
pub(super) async fn list_with(deps: ListDeps<'_>) -> Result<()> {
    MeshOutput.say(network_list_text(&list_rows_with(&deps).await?));
    Ok(())
}

/// Reads the entries Coyote added, asking the running mesh service only when there is
/// an entry to show.
async fn list_rows_with(deps: &ListDeps<'_>) -> Result<NetworkList> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    let entries = added_entries(&rns);
    let states = if entries.is_empty() {
        Vec::new()
    } else {
        let list = deps.probe.interface_states().await;
        entry_states(&entries, list.as_deref())
    };
    Ok(NetworkList {
        path: rns.path().to_path_buf(),
        rows: entries
            .into_iter()
            .zip(states)
            .map(|(entry, state)| NetworkRow { entry, state })
            .collect(),
        discovery: rns.has_setting(Setting::DiscoverInterfaces(true)),
    })
}

/// What `.mesh network list` prints for `list`: the table with the discovery line and
/// its notes, or the empty-list line.
pub(crate) fn network_list_text(list: &NetworkList) -> NoticeText {
    if list.rows.is_empty() {
        return empty_list_text(&list.path);
    }
    let entries: Vec<AddedEntry> = list.rows.iter().map(|row| row.entry.clone()).collect();
    let states: Vec<EntryState> = list.rows.iter().map(|row| row.state).collect();
    list_text(&list.path, &entries, &states, list.discovery)
}

pub(crate) fn empty_list_text(path: &Path) -> NoticeText {
    NoticeText::from("Coyote has not added a public entry to the mesh service config at ")
        .peer(path.display().to_string())
        .frame(". `.mesh network find` adds one.")
}

/// How long the mesh service keeps an entry, as the list's "kept" column says it.
pub(crate) fn kept_text(keep: bool) -> &'static str {
    if keep {
        "for good"
    } else {
        "until others are found"
    }
}

/// An entry's state as the list's "state" column says it.
pub(crate) fn state_text(state: EntryState) -> &'static str {
    match state {
        EntryState::Connected => "connected",
        EntryState::NotConnected => "not connected",
        EntryState::WaitsForRestart => "waits for a restart",
        EntryState::NotKnown => "not known",
    }
}

fn list_text(
    path: &Path,
    entries: &[AddedEntry],
    states: &[EntryState],
    discovery: bool,
) -> NoticeText {
    let mut table = mesh_table(&["name", "address", "kept", "state"]);
    for (entry, state) in entries.iter().zip(states) {
        table.add_row([
            entry.name.clone(),
            address(&entry.host, entry.port),
            kept_text(entry.keep).to_string(),
            state_text(*state).to_string(),
        ]);
    }
    let mut footer = format!("\ndiscovery: {}", if discovery { "on" } else { "off" });
    if states.contains(&EntryState::WaitsForRestart) {
        footer.push_str(&format!("\n{WAITS_FOR_RESTART}"));
    }
    if states.contains(&EntryState::NotKnown) {
        footer.push_str(&format!("\n{NO_ANSWER}"));
    }
    NoticeText::from("Public entries Coyote added to the mesh service config at ")
        .peer(path.display().to_string())
        .frame(":\n")
        .peer(table.to_string())
        .frame(footer)
}

/// `.mesh network remove <name> [--yes]`: removes one public entry Coyote added, then
/// offers to restart the mesh service. The rest of the line is the name, so a name with
/// spaces needs no quotes.
pub(super) async fn network_remove(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let mut yes = false;
    let mut words = Vec::new();
    for token in split_tokens(rest.unwrap_or_default()) {
        match token.as_str() {
            "--yes" => yes = true,
            _ if token.starts_with("--") => return Err(unexpected(&token, "network", "remove")),
            _ => words.push(token),
        }
    }
    let name = (!words.is_empty()).then(|| words.join(" "));
    let rnsd = &ctx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    let deps = system_remove_deps(rnsd, &probe, &writes);
    remove_with(ctx.prompter.as_ref(), deps, name.as_deref(), yes).await
}

/// What removing `choice` asks first: the discovery question when it is the last entry
/// Coyote added and discovery is on, else the preview of the change and its question, or
/// the refusal that ends the command.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_remove_confirm(
    cx: &CoreCx<'_>,
    choice: &RemoveChoice,
) -> Result<Confirmation<RemoveAsk>> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    remove_confirm_with(&system_remove_deps(rnsd, &probe, &writes), choice).await
}

/// Removes `choice` from the mesh service config and finds what follows: a restart to
/// offer or the line said instead. `consent` must be the token of the preview as it is
/// now, which `network_remove_confirm` asks with after checking the service.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: a screen runs it"))]
pub(crate) async fn network_remove_core(
    cx: &CoreCx<'_>,
    choice: RemoveChoice,
    consent: Consent,
) -> Result<RemoveDone> {
    let rnsd = &cx.app.config.mesh.rnsd;
    let probe = ConfigProbe::new(RnsdLocator::default(), rnsd);
    let writes = RnsdWrites::new(&paths::config_dir());
    remove_core_with(&system_remove_deps(rnsd, &probe, &writes), choice, consent).await
}

fn system_remove_deps<'a>(
    rnsd: &'a MeshRnsd,
    probe: &'a ConfigProbe,
    writes: &'a RnsdWrites,
) -> RemoveDeps<'a> {
    RemoveDeps {
        platform: Platform::current(),
        locator: RnsdLocator::default(),
        rnsd,
        tools: &SystemTools,
        probe,
        writes,
    }
}

/// The entry to remove and, once asked, whether discovery goes off with it. The answer
/// counts only when it is the last entry Coyote added and discovery is on.
pub(crate) struct RemoveChoice {
    pub(crate) name: String,
    pub(crate) discovery_off: Option<bool>,
}

/// What a remove asks before it writes.
pub(crate) enum RemoveAsk {
    /// Whether to turn discovery off too, asked before the preview when the entry is the
    /// last one Coyote added, discovery is on and `RemoveChoice::discovery_off` is unset.
    Discovery(Confirm),
    /// The preview of the change and `WRITE_QUESTION`.
    Write(Ask),
}

/// What a remove came to: its outcome line, then what follows it about the restart.
pub(crate) struct RemoveDone {
    pub(crate) outcome: CoreOutcome,
    /// An error means the outcome stands but what follows it could not be worked out.
    pub(crate) restart: Result<RestartCheck>,
}

/// What `remove_with` reads from and acts on, so a test can stand in for the service
/// manager and the mesh service.
pub(super) struct RemoveDeps<'a> {
    platform: Platform,
    locator: RnsdLocator,
    rnsd: &'a MeshRnsd,
    tools: &'a dyn ServiceTools,
    probe: &'a dyn InterfaceProbe,
    writes: &'a RnsdWrites,
}

/// Removes the entry `name` names once the human agrees, then offers the restart. When
/// it is the last entry and discovery is on, asks first whether to turn discovery off
/// too. `yes` takes the default of every question: discovery off, write, restart.
pub(super) async fn remove_with(
    prompter: &dyn Prompter,
    deps: RemoveDeps<'_>,
    name: Option<&str>,
    yes: bool,
) -> Result<()> {
    let Some(name) = name else {
        MeshOutput.usage("network", "remove");
        return Ok(());
    };
    let mut choice = RemoveChoice {
        name: name.to_string(),
        discovery_off: None,
    };
    // A second pass carries the discovery answer, so it never asks the question again.
    let ask = loop {
        match remove_confirm_with(&deps, &choice).await? {
            Confirmation::Settled(lines) => {
                for line in lines {
                    MeshOutput.say(line);
                }
                return Ok(());
            }
            Confirmation::Needed(RemoveAsk::Discovery(confirm)) => {
                let question = confirm.text().plain();
                choice.discovery_off =
                    Some(confirm_yes_or_flag(prompter, &question, "--yes", yes)?);
            }
            Confirmation::Needed(RemoveAsk::Write(ask)) => break ask,
        }
    };
    let preview = ask.confirm.text().plain();
    out_path_text(&preview);
    if !confirm_preview_or_flag(prompter, &preview, &ask.question, "--yes", yes)? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let done = remove_core_with(&deps, choice, ask.confirm.consent_for(None)).await?;
    say_outcome_skipping_default(done.outcome);
    say_restart(prompter, deps.tools, deps.probe, done.restart?, yes).await
}

async fn remove_confirm_with(
    deps: &RemoveDeps<'_>,
    choice: &RemoveChoice,
) -> Result<Confirmation<RemoveAsk>> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    let Some(entry) = added_entry(&rns, &choice.name) else {
        return Ok(Confirmation::Settled(vec![not_added_text(&choice.name)]));
    };
    if choice.discovery_off.is_none() && is_last_with_discovery(&rns, &entry) {
        return Ok(Confirmation::Needed(RemoveAsk::Discovery(Confirm::YesNo(
            NoticeText::default().peer(discovery_question(&entry.name)),
        ))));
    }
    let plan = removal_plan(deps, &rns, &entry, choice, Level::Warn);
    if let Detection::NotFound(Unidentified::OtherConfig(service)) =
        detect(deps.tools, deps.platform, rns.path()).await
    {
        return Ok(Confirmation::Settled(vec![
            NoticeText::default().peer(other_config_refusal(&service, rns.path())),
        ]));
    }
    let preview = preview_text(rns.path(), &plan.rows);
    Ok(Confirmation::Needed(RemoveAsk::Write(Ask {
        confirm: Confirm::Preview {
            token: preview_token(&preview),
            text: NoticeText::default().peer(preview),
        },
        question: WRITE_QUESTION.to_string(),
    })))
}

/// The service manager is not asked here: the confirmation checked the service before
/// the preview, and the restart check asks once more after the write.
async fn remove_core_with(
    deps: &RemoveDeps<'_>,
    choice: RemoveChoice,
    consent: Consent,
) -> Result<RemoveDone> {
    let rns = rns_block::locate(&deps.locator, deps.rnsd)?;
    let Some(entry) = added_entry(&rns, &choice.name) else {
        bail!(STALE_REMOVE);
    };
    let plan = removal_plan(deps, &rns, &entry, &choice, Level::Debug);
    let token = preview_token(&preview_text(rns.path(), &plan.rows));
    if !matches!(&consent, Consent::Token(given) if *given == token) {
        bail!(STALE_REMOVE);
    }
    let applied = rns.apply(&plan.apply)?;
    let line = match &applied {
        Applied::Written { backup } => {
            if !plan.forget.is_empty()
                && let Err(err) = deps.writes.forget(rns.target(), &plan.forget)
            {
                warn!(
                    "Failed to update what Coyote wrote into the mesh service config: {}",
                    redact_hashes(&format!("{err:#}"))
                );
            }
            NoticeText::default().peer(written_text(rns.path(), backup))
        }
        Applied::Manual {
            path,
            reason,
            steps,
        } => NoticeText::default().peer(manual_remove_text(path, reason, steps, &plan.rows)),
        Applied::Unchanged => NoticeText::default(),
    };
    let restart = restart_check(
        deps.tools,
        deps.probe,
        deps.platform,
        RestartRequest {
            config_path: rns.path(),
            changes: &plan.apply,
            applied: &applied,
        },
    )
    .await;
    Ok(RemoveDone {
        outcome: CoreOutcome {
            text: line,
            warnings: Vec::new(),
        },
        restart,
    })
}

/// The change removing `entry` makes, turning discovery off only when `choice` says so
/// and it is the last entry Coyote added with discovery on. A record of what Coyote
/// wrote that cannot be read counts as empty and is logged at `read_failure`, so a
/// remove that plans twice over the same record warns only once.
fn removal_plan(
    deps: &RemoveDeps<'_>,
    rns: &RnsConfig,
    entry: &AddedEntry,
    choice: &RemoveChoice,
    read_failure: Level,
) -> RemovePlan {
    let discovery_off = choice.discovery_off == Some(true) && is_last_with_discovery(rns, entry);
    let written = deps.writes.written(rns.target()).unwrap_or_else(|err| {
        log!(
            read_failure,
            "Failed to read what Coyote wrote into the mesh service config: {}",
            redact_hashes(&format!("{err:#}"))
        );
        BTreeMap::new()
    });
    plan_remove(rns, entry, discovery_off, &written)
}

/// Records the discovery keys a written find inserted. A failed record costs only the
/// cleanup a later remove would have done, so it is logged and the find goes on.
fn record_inserted(writes: &RnsdWrites, config: &Path, inserted: &[Setting]) {
    if inserted.is_empty() {
        return;
    }
    let keys = inserted
        .iter()
        .map(|setting| (setting.key().to_string(), setting.value()))
        .collect();
    if let Err(err) = writes.record(config, keys) {
        warn!(
            "Failed to record what Coyote wrote into the mesh service config: {}",
            redact_hashes(&format!("{err:#}"))
        );
    }
}

fn not_added_text(name: &str) -> NoticeText {
    NoticeText::from("Nothing was changed: Coyote added no public entry named '")
        .peer(name)
        .frame("'. `.mesh network list` shows the ones it added.")
}

fn discovery_question(name: &str) -> String {
    format!(
        "'{name}' is the last public entry Coyote added. Turn discovery off too, so the mesh service stops finding others?"
    )
}

/// The wider network as the mesh service config and the running mesh service show it
/// now, for the doctor and the overview. A config that cannot be read counts as one
/// Coyote added nothing to.
pub(super) async fn wider_network_now(rnsd: &MeshRnsd) -> WiderNetwork {
    let locator = RnsdLocator::default();
    let rns = rns_block::locate(&locator, rnsd)
        .inspect_err(|err| {
            debug!(
                "mesh wider network read without the mesh service config: {}",
                redact_hashes(&format!("{err:#}"))
            );
        })
        .ok();
    read_wider(rns.as_ref(), &ConfigProbe::new(locator, rnsd)).await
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
fn ask_picks(prompter: &dyn Prompter, candidates: &Candidates) -> Result<Option<Vec<Candidate>>> {
    let Some(choice) = pick(prompter, CHOOSE_QUESTION, candidates.options.clone())? else {
        return Ok(None);
    };
    let entries = &candidates.list.entries;
    match choice.as_str() {
        PICK_FOR_ME => Ok(Some(candidates.picked_for_me())),
        PICK_UP_TO_THREE => pick_by_hand(prompter, entries, false),
        _ => pick_by_hand(prompter, entries, true),
    }
}

fn pick_by_hand(
    prompter: &dyn Prompter,
    entries: &[Candidate],
    show_all: bool,
) -> Result<Option<Vec<Candidate>>> {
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
        let Some(choice) = pick(prompter, &pick_question(picked.len() + 1), options)? else {
            return Ok(None);
        };
        if choice == DONE {
            break;
        }
        picked.extend(left.into_iter().find(|entry| option_text(entry) == choice));
    }
    Ok(Some(picked.into_iter().cloned().collect()))
}

/// The question that picks the `n`th entry by hand.
pub(crate) fn pick_question(n: usize) -> String {
    format!("Pick public entry {n} of up to {MAX_PICKS}")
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

pub(crate) fn option_text(entry: &Candidate) -> String {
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
    let verb_width = rows
        .iter()
        .map(|row| preview_verb(row).len())
        .max()
        .unwrap_or_default();
    let width = rows
        .iter()
        .filter_map(|row| match row {
            PreviewRow::Set { setting, .. } | PreviewRow::Unset { setting } => {
                Some(setting_line(*setting).len())
            }
            PreviewRow::Add { .. } | PreviewRow::Remove { .. } => None,
        })
        .max()
        .unwrap_or_default();
    let mut lines = vec![format!(
        "Coyote will change the mesh service (rnsd) config at {}:",
        path.display()
    )];
    lines.extend(rows.iter().map(|row| {
        let verb = format!("{:verb_width$}", preview_verb(row));
        match row {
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
                format!("  {verb}  {name}  {}, {how_long}", address(host, *port))
            }
            PreviewRow::Set { setting, now } => format!(
                "  {verb}  {:width$}  (now: {})",
                setting_line(*setting),
                now.as_deref().unwrap_or(NOT_SET)
            ),
            PreviewRow::Unset { setting } => format!("  {verb}  {}", setting_line(*setting)),
            PreviewRow::Remove { name, host, port } => {
                format!("  {verb}  {name}  {}", address(host, *port))
            }
        }
    }));
    lines.push(format!("The old file is kept as {}.", backup_name(path)));
    lines.join("\n")
}

fn preview_verb(row: &PreviewRow) -> &'static str {
    match row {
        PreviewRow::Add { .. } => "add",
        PreviewRow::Set { .. } => "set",
        PreviewRow::Remove { .. } | PreviewRow::Unset { .. } => "remove",
    }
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
            ManualStep::RemoveBlock { .. }
            | ManualStep::SetKey { .. }
            | ManualStep::UnsetKey { .. } => None,
        })
        .collect();
    let settings: Vec<String> = rows
        .iter()
        .filter_map(|row| match row {
            PreviewRow::Set { setting, .. } => Some(setting_line(*setting)),
            PreviewRow::Add { .. } | PreviewRow::Remove { .. } | PreviewRow::Unset { .. } => None,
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

/// What to change by hand when Coyote cannot write the file for a remove: the block
/// `steps` names, the lines it deletes, then the setting the preview listed.
fn manual_remove_text(
    path: &Path,
    reason: &str,
    steps: &[ManualStep],
    rows: &[PreviewRow],
) -> String {
    let mut text = format!(
        "Coyote cannot write {} ({reason}). To make the change yourself,",
        path.display()
    );
    for step in steps {
        if let ManualStep::RemoveBlock { name } = step {
            text.push_str(&format!(
                " delete the block [[{name}]] under [interfaces] and the comment line above it"
            ));
        }
    }
    let unset: Vec<&str> = steps
        .iter()
        .filter_map(|step| match step {
            ManualStep::UnsetKey { line } => Some(line.as_str()),
            ManualStep::AddBlock { .. }
            | ManualStep::RemoveBlock { .. }
            | ManualStep::SetKey { .. } => None,
        })
        .collect();
    match unset.as_slice() {
        [] => {}
        [line] => text.push_str(&format!(
            "\nand delete this line under [reticulum]:\n  {line}"
        )),
        lines => {
            text.push_str("\nand delete these lines under [reticulum]:");
            for line in lines {
                text.push_str(&format!("\n  {line}"));
            }
        }
    }
    for row in rows {
        if let PreviewRow::Set { setting, .. } = row {
            text.push_str(&format!(
                "\nand set this under [reticulum]:\n  {}",
                setting_line(*setting)
            ));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::super::service_restart::fakes::{
        KICKSTART, LAUNCHCTL_PRINT, Probe, Tools, running_agent,
    };
    use super::super::service_restart::{RESTART_QUESTION, restart_preview};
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
        let writes = writes(run.dir);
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
            writes: &writes,
            start: 0,
        };
        find_with(&prompt_script::Scripted, deps, keep, yes).await
    }

    /// The record of what Coyote wrote into the config in `dir`, kept beside it.
    fn writes(dir: &TempDir) -> RnsdWrites {
        RnsdWrites::new(&dir.path.join("coyote-config"))
    }

    fn recorded(dir: &TempDir) -> BTreeMap<String, String> {
        writes(dir).written(&config_path(dir)).unwrap()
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
    async fn a_written_find_records_the_discovery_keys_it_inserted() {
        let dir = config_dir();
        written_before(&dir).await;
        assert_eq!(
            recorded(&dir),
            BTreeMap::from([
                (
                    "autoconnect_discovered_interfaces".to_string(),
                    "3".to_string()
                ),
                ("discover_interfaces".to_string(), "Yes".to_string()),
            ])
        );

        let dir = config_dir();
        let path = config_path(&dir);
        let with_discovery = TEMPLATE.replace(
            "instance_name = default\n",
            "instance_name = default\ndiscover_interfaces = No\n",
        );
        fs::write(&path, with_discovery).unwrap();
        written_before(&dir).await;
        assert_eq!(
            recorded(&dir),
            BTreeMap::from([(
                "autoconnect_discovered_interfaces".to_string(),
                "3".to_string()
            )])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_find_made_by_hand_records_nothing() {
        let dir = config_dir();
        let _restore = crate::testing::RestoreMode::read_only(&config_path(&dir));
        written_before(&dir).await;
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        assert!(recorded(&dir).is_empty());
        assert!(!dir.path.join("coyote-config").exists());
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

    fn candidate(name: &str, host: &str) -> Candidate {
        Candidate {
            name: name.to_string(),
            kind: Kind::Tcp,
            written_as: Kind::Tcp,
            network: Network::Clearnet,
            host: host.to_string(),
            port: Some(4242),
            network_name: None,
            ifac: false,
            supported_here: true,
            hidden_reason: None,
        }
    }

    fn locator(dir: &TempDir) -> RnsdLocator {
        RnsdLocator {
            dir_override: Some(dir.path.clone()),
        }
    }

    /// The template with `entries` added as find adds them, each `(name, host, keep)`,
    /// and the discovery settings on.
    fn config_with(entries: &[(&str, &str, bool)]) -> TempDir {
        let dir = config_dir();
        for (name, host, keep) in entries {
            let rns = rns_block::locate(&locator(&dir), &MeshRnsd::default()).unwrap();
            let pick = candidate(name, host);
            rns.apply(&plan_add(&rns, &[&pick], *keep).unwrap().apply)
                .unwrap();
        }
        dir
    }

    async fn list(dir: &TempDir, probe: &Probe) -> Result<()> {
        let rnsd = MeshRnsd::default();
        list_with(ListDeps {
            locator: locator(dir),
            rnsd: &rnsd,
            probe,
        })
        .await
    }

    #[tokio::test]
    #[serial]
    async fn a_config_coyote_added_nothing_to_lists_no_entry_and_asks_nothing() {
        let _capture = capture::install();
        let dir = config_dir();
        let probe = Probe::new(online(&["A"]));

        list(&dir, &probe).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [format!(
                "Coyote has not added a public entry to the mesh service config at {}. `.mesh network find` adds one.",
                config_path(&dir).display()
            )]
        );
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn the_list_shows_each_added_entry_with_how_long_it_is_kept_and_its_state() {
        let _capture = capture::install();
        let dir = config_with(&[
            ("A", "a.alpha.org", false),
            ("B", "b.beta.net", true),
            ("C", "c.gamma.io", false),
        ]);
        let mut answer = online(&["A"]).unwrap();
        answer.extend(
            online(&["B"])
                .unwrap()
                .into_iter()
                .map(|state| InterfaceHosts {
                    online: false,
                    ..state
                }),
        );
        let probe = Probe::new(Some(answer));

        list(&dir, &probe).await.unwrap();

        let [text] = capture::stdout_lines().try_into().unwrap();
        assert_eq!(
            text.lines().next().unwrap(),
            format!(
                "Public entries Coyote added to the mesh service config at {}:",
                config_path(&dir).display()
            )
        );
        assert_eq!(
            crate::repl::mesh::tests::table_header(&text),
            ["name", "address", "kept", "state"]
        );
        assert_eq!(
            crate::repl::mesh::tests::table_rows(&text),
            [
                [
                    "A",
                    "a.alpha.org:4242",
                    "until others are found",
                    "connected"
                ],
                ["B", "b.beta.net:4242", "for good", "not connected"],
                [
                    "C",
                    "c.gamma.io:4242",
                    "until others are found",
                    "waits for a restart"
                ],
            ]
        );
        assert_eq!(
            crate::repl::mesh::tests::table_footer(&text),
            ["discovery: on", WAITS_FOR_RESTART]
        );
        assert_eq!(probe.polls(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn a_mesh_service_that_does_not_answer_leaves_every_state_unknown() {
        let _capture = capture::install();
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let off = fs::read_to_string(&path)
            .unwrap()
            .replace("discover_interfaces = Yes", "discover_interfaces = No");
        fs::write(&path, off).unwrap();

        list(&dir, &Probe::new(None)).await.unwrap();

        let [text] = capture::stdout_lines().try_into().unwrap();
        assert_eq!(
            crate::repl::mesh::tests::table_rows(&text),
            [[
                "A",
                "a.alpha.org:4242",
                "until others are found",
                "not known"
            ]]
        );
        assert_eq!(
            crate::repl::mesh::tests::table_footer(&text),
            ["discovery: off", NO_ANSWER]
        );
    }

    async fn list_of(dir: &TempDir, probe: &Probe) -> NetworkList {
        let rnsd = MeshRnsd::default();
        list_rows_with(&ListDeps {
            locator: locator(dir),
            rnsd: &rnsd,
            probe,
        })
        .await
        .unwrap()
    }

    fn typed_rows(list: &NetworkList) -> Vec<(AddedEntry, EntryState)> {
        list.rows
            .iter()
            .map(|row| (row.entry.clone(), row.state))
            .collect()
    }

    fn added(name: &str, host: &str, keep: bool) -> AddedEntry {
        AddedEntry {
            name: name.to_string(),
            host: host.to_string(),
            port: Some(4242),
            keep,
        }
    }

    #[tokio::test]
    #[serial]
    async fn an_empty_list_has_no_rows_and_does_not_ask_the_mesh_service() {
        let dir = config_dir();
        let probe = Probe::new(online(&["A"]));

        let list = list_of(&dir, &probe).await;

        assert!(list.rows.is_empty());
        assert_eq!(list.path, config_path(&dir));
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn the_list_rows_carry_each_entry_and_its_state() {
        let dir = config_with(&[
            ("A", "a.alpha.org", false),
            ("B", "b.beta.net", true),
            ("C", "c.gamma.io", false),
        ]);
        let mut answer = online(&["A"]).unwrap();
        answer.extend(
            online(&["B"])
                .unwrap()
                .into_iter()
                .map(|state| InterfaceHosts {
                    online: false,
                    ..state
                }),
        );
        let probe = Probe::new(Some(answer));

        let list = list_of(&dir, &probe).await;

        assert_eq!(
            typed_rows(&list),
            [
                (added("A", "a.alpha.org", false), EntryState::Connected),
                (added("B", "b.beta.net", true), EntryState::NotConnected),
                (added("C", "c.gamma.io", false), EntryState::WaitsForRestart),
            ]
        );
        assert!(list.discovery);
        assert_eq!(probe.polls(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn a_mesh_service_that_does_not_answer_leaves_every_row_not_known() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", true)]);

        let list = list_of(&dir, &Probe::new(None)).await;

        let states: Vec<EntryState> = list.rows.iter().map(|row| row.state).collect();
        assert_eq!(states, [EntryState::NotKnown, EntryState::NotKnown]);
    }

    #[tokio::test]
    #[serial]
    async fn the_list_text_of_the_rows_is_what_the_list_prints() {
        let _capture = capture::install();
        let empty = config_dir();
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", true)]);
        let probe = Probe::new(online(&["A"]));

        for dir in [&empty, &dir] {
            list(dir, &probe).await.unwrap();
            MeshOutput.say(network_list_text(&list_of(dir, &probe).await));
        }

        let [empty_printed, empty_text, printed, text] =
            capture::stdout_lines().try_into().unwrap();
        assert_eq!(empty_text, empty_printed);
        assert_eq!(text, printed);
    }

    struct Removal<'a> {
        dir: &'a TempDir,
        platform: Platform,
        tools: &'a Tools,
        probe: &'a Probe,
    }

    async fn remove(run: Removal<'_>, name: Option<&str>, yes: bool) -> Result<()> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        let deps = RemoveDeps {
            platform: run.platform,
            locator: locator(run.dir),
            rnsd: &rnsd,
            tools: run.tools,
            probe: run.probe,
            writes: &writes,
        };
        remove_with(&prompt_script::Scripted, deps, name, yes).await
    }

    fn preview_of_last(path: &Path) -> String {
        format!(
            "Coyote will change the mesh service (rnsd) config at {}:\n  \
             remove  A  a.alpha.org:4242\n  \
             set     discover_interfaces = no  (now: Yes)\n\
             The old file is kept as config.bak.",
            path.display()
        )
    }

    #[tokio::test]
    #[serial]
    async fn yes_removes_the_last_entry_turns_discovery_off_and_restarts_the_mesh_service() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(Some(Vec::new()));
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("a"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [
                preview_of_last(&path),
                format!(
                    "Wrote the change to {}; the old file is config.bak.",
                    path.display()
                ),
                restart_preview(&agent(&dir.path), &path),
                "Restarting the mesh service through the `com.coyote.rnsd` launchd agent..."
                    .to_string(),
                "The mesh service restarted and loaded the change: 'A' is gone.".to_string(),
            ]
        );
        assert_eq!(prompt_script::prompts_asked(), 0);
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
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: A"), "{written}");
        assert!(!written.contains("Added by Coyote"), "{written}");
        assert!(written.contains("discover_interfaces = No"), "{written}");
        assert!(
            written.contains("autoconnect_discovered_interfaces = 3"),
            "{written}"
        );
        assert_eq!(
            fs::read_to_string(dir.path.join("config.bak")).unwrap(),
            before
        );
    }

    /// The config after find wrote `A` and the discovery settings, as find records them.
    fn found_a() -> TempDir {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let inserted = BTreeMap::from([
            ("discover_interfaces".to_string(), "Yes".to_string()),
            (
                "autoconnect_discovered_interfaces".to_string(),
                "3".to_string(),
            ),
        ]);
        writes(&dir).record(&config_path(&dir), inserted).unwrap();
        dir
    }

    #[tokio::test]
    #[serial]
    async fn turning_discovery_off_deletes_the_keys_find_wrote_and_forgets_them() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = found_a();
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(Some(Vec::new()));
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("A"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines()[0],
            format!(
                "Coyote will change the mesh service (rnsd) config at {}:\n  \
                 remove  A  a.alpha.org:4242\n  \
                 remove  discover_interfaces = yes\n  \
                 remove  autoconnect_discovered_interfaces = 3\n\
                 The old file is kept as config.bak.",
                path.display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE);
        assert!(recorded(&dir).is_empty());
        assert_eq!(
            fs::read_to_string(dir.path.join("coyote-config/mesh/rnsd-writes.jsonl")).unwrap(),
            ""
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_remove_made_by_hand_keeps_the_record() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = found_a();
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(Some(Vec::new()));
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("A"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines()[1],
            format!(
                "Coyote cannot write {path} ({path} is read-only). To make the change \
                 yourself, delete the block [[Coyote: A]] under [interfaces] and the comment \
                 line above it\nand delete these lines under [reticulum]:\n  \
                 discover_interfaces = Yes\n  autoconnect_discovered_interfaces = 3",
                path = path.display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(recorded(&dir).len(), 2);
    }

    #[tokio::test]
    #[serial]
    async fn keeping_discovery_on_removes_only_the_entry_and_the_question_starts_on_yes() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false, true, false]);
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(Some(Vec::new()));
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("A"), false).await.unwrap();

        let requests = prompt_script::requests();
        let questions: Vec<&str> = requests.iter().map(|req| req.question.as_str()).collect();
        assert_eq!(
            questions,
            [
                "'A' is the last public entry Coyote added. Turn discovery off too, so the mesh service stops finding others?",
                WRITE_QUESTION,
                RESTART_QUESTION,
            ]
        );
        assert_eq!(requests[0].default, Some(json!(true)));
        assert_eq!(requests[1].default, Some(json!(false)));
        assert_eq!(
            capture::stdout_lines()[0],
            format!(
                "Coyote will change the mesh service (rnsd) config at {}:\n  \
                 remove  A  a.alpha.org:4242\n\
                 The old file is kept as config.bak.",
                path.display()
            )
        );
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: A"), "{written}");
        assert!(written.contains("discover_interfaces = Yes"), "{written}");
        assert!(!tools.calls().contains(&KICKSTART.to_string()));
    }

    #[tokio::test]
    #[serial]
    async fn an_entry_that_is_not_the_last_is_removed_without_the_discovery_question() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false]);
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("b"), false).await.unwrap();

        let questions: Vec<String> = prompt_script::requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(questions, [WRITE_QUESTION]);
        assert_eq!(
            capture::stdout_lines(),
            [
                format!(
                    "Coyote will change the mesh service (rnsd) config at {}:\n  \
                     remove  B  b.beta.net:4242\n\
                     The old file is kept as config.bak.",
                    path.display()
                ),
                NOTHING_CHANGED.to_string(),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn a_name_coyote_did_not_add_changes_nothing_and_runs_no_tool() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let tools = Tools::new(|_| panic!("nothing is detected for a name not added"));
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("Coyote Sessions"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [
                "Nothing was changed: Coyote added no public entry named 'Coyote Sessions'. `.mesh network list` shows the ones it added."
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(probe.polls(), 0);
    }

    const UNMARKED_HUB: &str = "  [[Coyote: Hub]]\n    type = TCPClientInterface\n    \
                                enabled = Yes\n    target_host = hub.example.org\n    \
                                target_port = 4242\n";

    /// `Mine` added as find adds it, with a hand-written `[[Coyote: Hub]]` and no marker
    /// line right above Mine's marker. The backup that adding Mine wrote is removed, so a
    /// `config.bak` afterwards comes from the remove.
    fn config_with_unmarked_hub() -> TempDir {
        let dir = config_with(&[("Mine", "mine.example.org", false)]);
        let path = config_path(&dir);
        let marker = "  # Added by Coyote (managed entry)\n";
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(marker).count(), 1, "{text}");
        fs::write(
            &path,
            text.replace(marker, &format!("{UNMARKED_HUB}{marker}")),
        )
        .unwrap();
        fs::remove_file(dir.path.join("config.bak")).unwrap();
        dir
    }

    #[tokio::test]
    #[serial]
    async fn a_block_without_the_marker_is_not_removed_even_when_its_name_matches() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = config_with_unmarked_hub();
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let tools = Tools::new(|_| panic!("no service tool runs for a block Coyote did not add"));
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("Hub"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [
                "Nothing was changed: Coyote added no public entry named 'Hub'. `.mesh network list` shows the ones it added."
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(!dir.path.join("config.bak").exists());
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn removing_a_marked_entry_leaves_the_unmarked_block_beside_it_byte_identical() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let reference = config_with(&[("Mine", "mine.example.org", false)]);
        let reference_tools = agent_in(&reference.path);
        let reference_probe = Probe::new(Some(Vec::new()));
        let reference_run = Removal {
            dir: &reference,
            platform: Platform::MacOs,
            tools: &reference_tools,
            probe: &reference_probe,
        };
        remove(reference_run, Some("Mine"), true).await.unwrap();
        let without_mine = fs::read_to_string(config_path(&reference)).unwrap();

        let dir = config_with_unmarked_hub();
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(Some(Vec::new()));
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("Mine"), true).await.unwrap();

        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(written.matches(UNMARKED_HUB).count(), 1, "{written}");
        assert!(!written.contains("Coyote: Mine"), "{written}");
        assert!(!written.contains("Added by Coyote"), "{written}");
        assert_eq!(
            written.replacen(UNMARKED_HUB, "", 1),
            without_mine,
            "removing Mine changed more than Mine's block and marker line"
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_service_reading_another_config_refuses_the_remove_before_the_preview() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let other = TempDir::new("network-remove-other");
        let tools = agent_in(&other.path);
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, Some("A"), true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [other_config_refusal(&agent(&other.path), &path)]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn remove_without_a_name_prints_its_usage() {
        let _capture = capture::install();
        let dir = config_dir();
        let tools = Tools::new(|_| panic!("nothing is detected without a name"));
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        remove(run, None, true).await.unwrap();

        assert_eq!(
            capture::stdout_lines(),
            [render_verb_help("network", "remove")]
        );
    }

    #[test]
    fn a_remove_made_by_hand_names_the_block_then_the_setting() {
        let path = Path::new("/etc/reticulum/config");
        let steps = [
            ManualStep::RemoveBlock {
                name: "Coyote: A".to_string(),
            },
            ManualStep::SetKey {
                line: "discover_interfaces = No".to_string(),
            },
        ];
        let remove = PreviewRow::Remove {
            name: "A".to_string(),
            host: "a.alpha.org".to_string(),
            port: Some(4242),
        };
        let set = PreviewRow::Set {
            setting: Setting::DiscoverInterfaces(false),
            now: Some("Yes".to_string()),
        };
        let lead = "Coyote cannot write /etc/reticulum/config (it is read-only). To make the change yourself, delete the block [[Coyote: A]] under [interfaces] and the comment line above it";
        assert_eq!(
            manual_remove_text(path, "it is read-only", &steps, &[remove.clone(), set]),
            format!("{lead}\nand set this under [reticulum]:\n  discover_interfaces = no")
        );
        assert_eq!(
            manual_remove_text(path, "it is read-only", &steps[..1], &[remove]),
            lead
        );
    }

    #[test]
    fn a_key_to_delete_is_previewed_without_its_value_now_and_sets_the_column() {
        let path = Path::new("/etc/reticulum/config");
        let rows = [
            PreviewRow::Remove {
                name: "A".to_string(),
                host: "a.alpha.org".to_string(),
                port: Some(4242),
            },
            PreviewRow::Set {
                setting: Setting::DiscoverInterfaces(false),
                now: Some("yes".to_string()),
            },
            PreviewRow::Unset {
                setting: Setting::AutoconnectDiscoveredInterfaces(3),
            },
        ];
        assert_eq!(
            preview_text(path, &rows),
            format!(
                "Coyote will change the mesh service (rnsd) config at /etc/reticulum/config:\n  \
                 remove  A  a.alpha.org:4242\n  \
                 set     {:37}  (now: yes)\n  \
                 remove  autoconnect_discovered_interfaces = 3\n\
                 The old file is kept as config.bak.",
                "discover_interfaces = no"
            )
        );
    }

    #[test]
    fn a_remove_made_by_hand_lists_the_lines_to_delete() {
        let path = Path::new("/etc/reticulum/config");
        let block = ManualStep::RemoveBlock {
            name: "Coyote: A".to_string(),
        };
        let unset = |line: &str| ManualStep::UnsetKey {
            line: line.to_string(),
        };
        let lead = "Coyote cannot write /etc/reticulum/config (it is read-only). To make the change yourself, delete the block [[Coyote: A]] under [interfaces] and the comment line above it";
        let both = [
            block.clone(),
            unset("discover_interfaces = Yes"),
            unset("autoconnect_discovered_interfaces = 3"),
        ];
        assert_eq!(
            manual_remove_text(path, "it is read-only", &both, &[]),
            format!(
                "{lead}\nand delete these lines under [reticulum]:\n  discover_interfaces = Yes\n  autoconnect_discovered_interfaces = 3"
            )
        );
        let one = [
            block,
            ManualStep::SetKey {
                line: "discover_interfaces = No".to_string(),
            },
            unset("autoconnect_discovered_interfaces = 3"),
        ];
        let set = PreviewRow::Set {
            setting: Setting::DiscoverInterfaces(false),
            now: Some("yes".to_string()),
        };
        assert_eq!(
            manual_remove_text(path, "it is read-only", &one, &[set]),
            format!(
                "{lead}\nand delete this line under [reticulum]:\n  autoconnect_discovered_interfaces = 3\nand set this under [reticulum]:\n  discover_interfaces = no"
            )
        );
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
        let removed = [
            PreviewRow::Remove {
                name: "A".to_string(),
                host: "a.alpha.org".to_string(),
                port: Some(4242),
            },
            PreviewRow::Set {
                setting: Setting::DiscoverInterfaces(false),
                now: Some("Yes".to_string()),
            },
        ];
        let remove_step = [ManualStep::RemoveBlock {
            name: "Coyote: A".to_string(),
        }];
        let added = [AddedEntry {
            name: "A".to_string(),
            host: "a.alpha.org".to_string(),
            port: Some(4242),
            keep: false,
        }];
        let states = [
            EntryState::Connected,
            EntryState::NotConnected,
            EntryState::WaitsForRestart,
            EntryState::NotKnown,
        ];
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
            preview_text(path, &removed).replace("(rnsd)", ""),
            manual_remove_text(path, "it is read-only", &remove_step, &removed)
                .replace("[reticulum]", ""),
            empty_list_text(path).plain(),
            not_added_text("A").plain(),
            discovery_question("A"),
            WAITS_FOR_RESTART.to_string(),
            NO_ANSWER.to_string(),
        ];
        let texts = texts.into_iter().chain(
            states
                .into_iter()
                .map(|state| list_text(path, &added, &[state], true).plain()),
        );
        for text in texts {
            assert_eq!(
                crate::mesh::vocabulary::retired_terms(&text),
                Vec::<&str>::new(),
                "{text}"
            );
        }
    }

    static UNRESOLVED: FakeResolver = NO_NAMES;

    fn mac<'a>(dir: &'a TempDir, url: &'a str, tools: &'a Tools, probe: &'a Probe) -> Run<'a> {
        Run {
            dir,
            url,
            platform: Platform::MacOs,
            tools,
            probe,
            resolver: &UNRESOLVED,
        }
    }

    fn deps<'a>(run: &Run<'a>, rnsd: &'a MeshRnsd, writes: &'a RnsdWrites) -> FindDeps<'a> {
        FindDeps {
            list_url: run.url,
            platform: run.platform,
            locator: locator(run.dir),
            rnsd,
            tools: run.tools,
            probe: run.probe,
            resolver: run.resolver,
            writes,
            start: 0,
        }
    }

    async fn candidates_of(run: &Run<'_>) -> Result<Candidates> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        candidates_with(&deps(run, &rnsd, &writes)).await
    }

    async fn confirm_of(run: &Run<'_>, choice: &FindChoice) -> Confirmation<Option<Ask>> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        find_confirm_with(&deps(run, &rnsd, &writes), choice)
            .await
            .unwrap()
    }

    async fn core_of(run: &Run<'_>, choice: FindChoice, consent: Consent) -> Result<FindDone> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        find_core_with(&deps(run, &rnsd, &writes), choice, consent).await
    }

    fn both(keep: bool) -> FindChoice {
        FindChoice {
            picks: vec![candidate("A", "a.alpha.org"), candidate("B", "b.beta.net")],
            keep,
        }
    }

    fn asked(confirmation: Confirmation<Option<Ask>>) -> Ask {
        match confirmation {
            Confirmation::Needed(Some(ask)) => ask,
            _ => panic!("the write was not asked"),
        }
    }

    fn settled(confirmation: Confirmation<Option<Ask>>) -> Vec<String> {
        match confirmation {
            Confirmation::Settled(lines) => lines.iter().map(NoticeText::plain).collect(),
            Confirmation::Needed(_) => panic!("the find was not settled"),
        }
    }

    fn token_of(confirm: Confirm) -> String {
        match confirm {
            Confirm::Preview { token, .. } => token,
            _ => panic!("the write is not asked with a preview"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_live_list_offers_picking_for_me_or_by_hand() {
        let _capture = capture::install();
        let dir = config_dir();
        let url = two_operators().await;
        let tools = Tools::new(|_| panic!("nothing is detected for the list"));
        let probe = Probe::new(None);

        let candidates = candidates_of(&mac(&dir, &url, &tools, &probe))
            .await
            .unwrap();

        assert_eq!(candidates.source, LIVE_LIST);
        assert_eq!(candidates.options, [PICK_FOR_ME, PICK_UP_TO_THREE]);
        let picked: Vec<String> = candidates
            .picked_for_me()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(picked, ["A", "B"]);
        assert_eq!(capture::stdout_lines(), [LOOKING_UP]);
    }

    #[tokio::test]
    #[serial]
    async fn a_hidden_entry_this_machine_can_use_adds_picking_from_all() {
        let _capture = capture::install();
        let dir = config_dir();
        let url = directory(vec![
            tcp("A", "a.alpha.org"),
            i2p("I2P hub", "abcdef.b32.i2p"),
        ])
        .await;
        let tools = Tools::new(|_| panic!("nothing is detected for the list"));
        let probe = Probe::new(None);

        let candidates = candidates_of(&mac(&dir, &url, &tools, &probe))
            .await
            .unwrap();

        assert_eq!(
            candidates.options,
            [PICK_FOR_ME, PICK_UP_TO_THREE, PICK_FROM_ALL]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_directory_that_does_not_answer_gives_the_bundled_list_and_says_so() {
        let _capture = capture::install();
        let dir = config_dir();
        let tools = Tools::new(|_| panic!("nothing is detected for the list"));
        let probe = Probe::new(None);

        let candidates = candidates_of(&mac(&dir, "http://127.0.0.1:1/", &tools, &probe))
            .await
            .unwrap();

        assert!(
            candidates
                .source
                .starts_with("directory.rns.recipes did not answer ("),
            "{}",
            candidates.source
        );
        assert_eq!(candidates.list.source, ListSource::Bundled);
        assert_eq!(candidates.options[..2], [PICK_FOR_ME, PICK_UP_TO_THREE]);
    }

    #[tokio::test]
    #[serial]
    async fn a_list_with_nothing_usable_offers_no_way_to_choose() {
        let _capture = capture::install();
        let dir = config_dir();
        let url = directory(vec![i2p("I2P hub", "abcdef.b32.i2p")]).await;
        let tools = Tools::new(|_| panic!("nothing is detected for the list"));
        let probe = Probe::new(None);

        let candidates = candidates_of(&mac(&dir, &url, &tools, &probe))
            .await
            .unwrap();

        assert_eq!(candidates.source, LIVE_LIST);
        assert!(candidates.options.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn the_write_is_asked_with_the_preview_find_prints_and_a_stable_token() {
        let dir = config_dir();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac(&dir, "", &tools, &probe);

        let first = asked(confirm_of(&run, &both(false)).await);
        let second = asked(confirm_of(&run, &both(false)).await);

        assert_eq!(
            first.confirm.text().plain(),
            preview_of_both(&config_path(&dir))
        );
        assert_eq!(first.question, WRITE_QUESTION);
        assert_eq!(token_of(first.confirm), token_of(second.confirm));
        assert_eq!(
            tools.calls(),
            ["id -u", LAUNCHCTL_PRINT, "id -u", LAUNCHCTL_PRINT]
        );
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn keeping_the_entries_changes_the_preview_and_its_token() {
        let dir = config_dir();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac(&dir, "", &tools, &probe);

        let kept = asked(confirm_of(&run, &both(true)).await);
        let dropped = asked(confirm_of(&run, &both(false)).await);

        let preview = kept.confirm.text().plain();
        assert!(
            preview.contains("add  A  a.alpha.org:4242, kept for good"),
            "{preview}"
        );
        assert!(
            preview.contains("add  B  b.beta.net:4242, kept for good"),
            "{preview}"
        );
        assert_ne!(token_of(kept.confirm), token_of(dropped.confirm));
    }

    #[tokio::test]
    #[serial]
    async fn a_service_reading_another_config_settles_the_find_unwritten() {
        let dir = config_dir();
        let elsewhere = dir.path.join("elsewhere");
        let tools = agent_in(&elsewhere);
        let probe = Probe::new(None);

        let lines = settled(confirm_of(&mac(&dir, "", &tools, &probe), &both(false)).await);

        let path = config_path(&dir);
        assert_eq!(lines, [other_config_refusal(&agent(&elsewhere), &path)]);
        assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn a_pick_that_resolves_to_a_private_address_settles_the_find() {
        let dir = config_dir();
        let tools = Tools::new(|_| (0, String::new()));
        let probe = Probe::new(None);
        let resolver = FakeResolver {
            answers: vec![("b.beta.net", "10.0.0.7".parse().unwrap())],
        };
        let run = Run {
            dir: &dir,
            url: "",
            platform: Platform::Other,
            tools: &tools,
            probe: &probe,
            resolver: &resolver,
        };

        let lines = settled(confirm_of(&run, &both(false)).await);

        assert_eq!(lines, [private_refusal(&candidate("B", "b.beta.net"))]);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn picks_the_config_has_already_need_no_question_and_no_service_manager() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let tools = Tools::new(|_| panic!("nothing is detected for picks already written"));
        let probe = Probe::new(None);

        let confirmation = confirm_of(&mac(&dir, "", &tools, &probe), &both(false)).await;

        assert!(matches!(confirmation, Confirmation::Needed(None)));
    }

    #[tokio::test]
    #[serial]
    async fn the_preview_token_writes_the_change_and_finds_the_restart_to_offer() {
        let dir = config_dir();
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac(&dir, "", &tools, &probe);
        let consent = asked(confirm_of(&run, &both(false)).await)
            .confirm
            .consent_for(None);

        let done = core_of(&run, both(false), consent).await.unwrap();

        assert_eq!(
            done.outcome.text.plain(),
            format!(
                "Wrote the change to {}; the old file is config.bak.",
                path.display()
            )
        );
        assert!(done.outcome.warnings.is_empty());
        let offer = done
            .restart
            .as_ref()
            .unwrap()
            .offer()
            .expect("a restart is offered");
        assert_eq!(offer.service, agent(&dir.path));
        assert_eq!(offer.preview, restart_preview(&agent(&dir.path), &path));
        assert!(fs::read_to_string(&path).unwrap().contains("[[Coyote: B]]"));
        assert_eq!(recorded(&dir).len(), 2);
        assert_eq!(
            tools.calls(),
            ["id -u", LAUNCHCTL_PRINT, "id -u", LAUNCHCTL_PRINT]
        );
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_config_edited_while_the_question_stood_is_not_written() {
        let dir = config_dir();
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac(&dir, "", &tools, &probe);
        let consent = asked(confirm_of(&run, &both(false)).await)
            .confirm
            .consent_for(None);
        let edited = TEMPLATE.replace(
            "instance_name = default\n",
            "instance_name = default\ndiscover_interfaces = No\n",
        );
        fs::write(&path, &edited).unwrap();

        let err = core_of(&run, both(false), consent).await.err().unwrap();

        assert_eq!(format!("{err:#}"), STALE_FIND);
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(!dir.path.join("config.bak").exists());
    }

    #[tokio::test]
    #[serial]
    async fn a_plain_yes_does_not_write_a_previewed_change() {
        let dir = config_dir();
        let tools = Tools::new(|_| panic!("nothing is detected for a refused write"));
        let probe = Probe::new(None);

        let err = core_of(&mac(&dir, "", &tools, &probe), both(false), Consent::Yes)
            .await
            .err()
            .unwrap();

        assert_eq!(format!("{err:#}"), STALE_FIND);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn picks_already_written_and_online_say_so_twice_without_an_offer() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let tools = Tools::new(|_| panic!("nothing is detected for a change already loaded"));
        let probe = Probe::new(online(&["A", "B"]));

        let done = core_of(&mac(&dir, "", &tools, &probe), both(false), Consent::Yes)
            .await
            .unwrap();

        assert_eq!(
            done.outcome.text.plain(),
            format!(
                "{} already has 'A' and 'B' and the discovery settings.",
                config_path(&dir).display()
            )
        );
        assert!(matches!(
            done.restart.unwrap(),
            RestartCheck::Said(line) if line == "Nothing changed: the mesh service already has 'A' and 'B'."
        ));
    }

    #[tokio::test]
    #[serial]
    async fn picks_already_written_but_offline_still_get_the_offer() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(online(&["A"]));

        let done = core_of(&mac(&dir, "", &tools, &probe), both(false), Consent::Yes)
            .await
            .unwrap();

        let offer = done
            .restart
            .as_ref()
            .unwrap()
            .offer()
            .expect("a restart is offered");
        assert_eq!(
            offer.preview,
            restart_preview(&agent(&dir.path), &config_path(&dir))
        );
        assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_find_made_by_hand_returns_the_steps_and_the_restart_line() {
        let dir = config_dir();
        let path = config_path(&dir);
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac(&dir, "", &tools, &probe);
        let consent = asked(confirm_of(&run, &both(false)).await)
            .confirm
            .consent_for(None);

        let done = core_of(&run, both(false), consent).await.unwrap();

        let text = done.outcome.text.plain();
        assert!(
            text.starts_with(&format!("Coyote cannot write {}", path.display())),
            "{text}"
        );
        assert!(text.contains("[[Coyote: A]]"), "{text}");
        assert!(matches!(
            done.restart.unwrap(),
            RestartCheck::Said(line)
                if line == super::super::service_restart::manual_restart_text(Some(&agent(&dir.path)))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE);
    }

    #[tokio::test]
    #[serial]
    async fn the_screen_entry_points_need_the_mesh_service_config_before_anything_prints() {
        let _capture = capture::install();
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let prompter = crate::prompt::ScriptedPrompter::refusing();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        };
        let expected = rns_block::locate(&RnsdLocator::default(), &MeshRnsd::default())
            .err()
            .unwrap();

        let errors = [
            network_find_candidates(&cx).await.err(),
            network_find_confirm(&cx, &both(false)).await.err(),
            network_find_core(&cx, both(false), Consent::Yes)
                .await
                .err(),
        ];

        for err in errors {
            assert_eq!(format!("{:#}", err.unwrap()), format!("{expected:#}"));
        }
        assert!(capture::stdout_lines().is_empty());
    }

    fn mac_removal<'a>(dir: &'a TempDir, tools: &'a Tools, probe: &'a Probe) -> Removal<'a> {
        Removal {
            dir,
            platform: Platform::MacOs,
            tools,
            probe,
        }
    }

    fn remove_deps<'a>(
        run: &Removal<'a>,
        rnsd: &'a MeshRnsd,
        writes: &'a RnsdWrites,
    ) -> RemoveDeps<'a> {
        RemoveDeps {
            platform: run.platform,
            locator: locator(run.dir),
            rnsd,
            tools: run.tools,
            probe: run.probe,
            writes,
        }
    }

    async fn remove_confirm_of(
        run: &Removal<'_>,
        choice: &RemoveChoice,
    ) -> Confirmation<RemoveAsk> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        remove_confirm_with(&remove_deps(run, &rnsd, &writes), choice)
            .await
            .unwrap()
    }

    async fn remove_core_of(
        run: &Removal<'_>,
        choice: RemoveChoice,
        consent: Consent,
    ) -> Result<RemoveDone> {
        let rnsd = MeshRnsd::default();
        let writes = writes(run.dir);
        remove_core_with(&remove_deps(run, &rnsd, &writes), choice, consent).await
    }

    fn removing(name: &str, discovery_off: Option<bool>) -> RemoveChoice {
        RemoveChoice {
            name: name.to_string(),
            discovery_off,
        }
    }

    fn write_asked(confirmation: Confirmation<RemoveAsk>) -> Ask {
        match confirmation {
            Confirmation::Needed(RemoveAsk::Write(ask)) => ask,
            _ => panic!("the write was not asked"),
        }
    }

    fn remove_settled(confirmation: Confirmation<RemoveAsk>) -> Vec<String> {
        match confirmation {
            Confirmation::Settled(lines) => lines.iter().map(NoticeText::plain).collect(),
            Confirmation::Needed(_) => panic!("the remove was not settled"),
        }
    }

    async fn remove_consent(run: &Removal<'_>, choice: &RemoveChoice) -> Consent {
        write_asked(remove_confirm_of(run, choice).await)
            .confirm
            .consent_for(None)
    }

    #[tokio::test]
    #[serial]
    async fn a_name_coyote_did_not_add_settles_the_remove_without_a_tool() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let tools = Tools::new(|_| panic!("nothing is detected for a name not added"));
        let probe = Probe::new(None);

        let lines = remove_settled(
            remove_confirm_of(
                &mac_removal(&dir, &tools, &probe),
                &removing("Coyote Sessions", None),
            )
            .await,
        );

        assert_eq!(lines, [not_added_text("Coyote Sessions").plain()]);
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn the_last_entry_with_discovery_on_asks_about_discovery_before_the_preview() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let tools = Tools::new(|_| panic!("nothing is detected before the discovery answer"));
        let probe = Probe::new(None);

        let confirmation =
            remove_confirm_of(&mac_removal(&dir, &tools, &probe), &removing("a", None)).await;

        let Confirmation::Needed(RemoveAsk::Discovery(Confirm::YesNo(text))) = confirmation else {
            panic!("the discovery question was not asked");
        };
        assert_eq!(text.plain(), discovery_question("A"));
    }

    #[tokio::test]
    #[serial]
    async fn the_discovery_answer_picks_the_preview_and_its_token_is_stable() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);

        let off = write_asked(remove_confirm_of(&run, &removing("A", Some(true))).await);
        let again = write_asked(remove_confirm_of(&run, &removing("A", Some(true))).await);
        let on = write_asked(remove_confirm_of(&run, &removing("A", Some(false))).await);

        assert_eq!(off.confirm.text().plain(), preview_of_last(&path));
        assert_eq!(off.question, WRITE_QUESTION);
        assert_eq!(
            on.confirm.text().plain(),
            format!(
                "Coyote will change the mesh service (rnsd) config at {}:\n  \
                 remove  A  a.alpha.org:4242\n\
                 The old file is kept as config.bak.",
                path.display()
            )
        );
        assert_eq!(token_of(off.confirm), token_of(again.confirm));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn an_entry_that_is_not_the_last_asks_the_write_and_ignores_a_discovery_answer() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);

        let unasked = write_asked(remove_confirm_of(&run, &removing("b", None)).await);
        let answered = write_asked(remove_confirm_of(&run, &removing("b", Some(true))).await);

        assert_eq!(
            unasked.confirm.text().plain(),
            format!(
                "Coyote will change the mesh service (rnsd) config at {}:\n  \
                 remove  B  b.beta.net:4242\n\
                 The old file is kept as config.bak.",
                config_path(&dir).display()
            )
        );
        assert_eq!(token_of(unasked.confirm), token_of(answered.confirm));
    }

    #[tokio::test]
    #[serial]
    async fn a_service_reading_another_config_settles_the_remove_unwritten() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let other = TempDir::new("network-remove-other");
        let tools = agent_in(&other.path);
        let probe = Probe::new(None);

        let lines = remove_settled(
            remove_confirm_of(&mac_removal(&dir, &tools, &probe), &removing("A", None)).await,
        );

        assert_eq!(lines, [other_config_refusal(&agent(&other.path), &path)]);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn the_preview_token_removes_the_entry_and_finds_the_restart_to_offer() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("A", Some(true));
        let consent = remove_consent(&run, &choice).await;

        let done = remove_core_of(&run, choice, consent).await.unwrap();

        assert_eq!(
            done.outcome.text.plain(),
            format!(
                "Wrote the change to {}; the old file is config.bak.",
                path.display()
            )
        );
        assert!(done.outcome.warnings.is_empty());
        let offer = done
            .restart
            .as_ref()
            .unwrap()
            .offer()
            .expect("a restart is offered");
        assert_eq!(offer.preview, restart_preview(&agent(&dir.path), &path));
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: A"), "{written}");
        assert!(written.contains("discover_interfaces = No"), "{written}");
        assert_eq!(
            tools.calls(),
            ["id -u", LAUNCHCTL_PRINT, "id -u", LAUNCHCTL_PRINT]
        );
        assert_eq!(probe.polls(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_config_edited_while_the_remove_question_stood_is_not_written() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        fs::remove_file(dir.path.join("config.bak")).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("A", Some(true));
        let consent = remove_consent(&run, &choice).await;
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("discover_interfaces = Yes", "discover_interfaces = No");
        fs::write(&path, &edited).unwrap();

        let err = remove_core_of(&run, choice, consent).await.err().unwrap();

        assert_eq!(format!("{err:#}"), STALE_REMOVE);
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(!dir.path.join("config.bak").exists());
    }

    #[tokio::test]
    #[serial]
    async fn an_entry_already_removed_is_not_removed_again() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let token =
            token_of(write_asked(remove_confirm_of(&run, &removing("A", None)).await).confirm);
        remove_core_of(&run, removing("A", None), Consent::Token(token.clone()))
            .await
            .unwrap();
        let after = fs::read_to_string(config_path(&dir)).unwrap();

        let err = remove_core_of(&run, removing("A", None), Consent::Token(token))
            .await
            .err()
            .unwrap();

        assert_eq!(format!("{err:#}"), STALE_REMOVE);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), after);
    }

    #[tokio::test]
    #[serial]
    async fn a_plain_yes_does_not_remove_a_previewed_entry() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let before = fs::read_to_string(config_path(&dir)).unwrap();
        let tools = Tools::new(|_| panic!("nothing is detected for a refused write"));
        let probe = Probe::new(None);

        let err = remove_core_of(
            &mac_removal(&dir, &tools, &probe),
            removing("A", Some(true)),
            Consent::Yes,
        )
        .await
        .err()
        .unwrap();

        assert_eq!(format!("{err:#}"), STALE_REMOVE);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn an_unreadable_record_of_what_coyote_wrote_still_previews_and_removes() {
        let dir = config_with(&[("A", "a.alpha.org", false)]);
        let path = config_path(&dir);
        fs::remove_file(dir.path.join("config.bak")).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("A", Some(true));
        let readable = write_asked(remove_confirm_of(&run, &choice).await);
        fs::create_dir_all(dir.path.join("coyote-config/mesh/rnsd-writes.jsonl")).unwrap();
        assert!(writes(&dir).written(&path).is_err());

        let unreadable = write_asked(remove_confirm_of(&run, &choice).await);
        assert_eq!(unreadable.confirm.text().plain(), preview_of_last(&path));
        assert_eq!(token_of(unreadable.confirm), token_of(readable.confirm));
        let consent = remove_consent(&run, &choice).await;
        let done = remove_core_of(&run, choice, consent).await.unwrap();

        assert_eq!(
            done.outcome.text.plain(),
            format!(
                "Wrote the change to {}; the old file is config.bak.",
                path.display()
            )
        );
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: A"), "{written}");
        assert!(written.contains("discover_interfaces = No"), "{written}");
        assert!(dir.path.join("config.bak").exists());
    }

    #[tokio::test]
    #[serial]
    async fn the_remove_core_forgets_the_discovery_keys_it_deletes() {
        let dir = found_a();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("A", Some(true));
        let consent = remove_consent(&run, &choice).await;

        remove_core_of(&run, choice, consent).await.unwrap();

        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        assert!(recorded(&dir).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_remove_made_by_hand_returns_the_steps_and_the_restart_line() {
        let dir = found_a();
        let path = config_path(&dir);
        let before = fs::read_to_string(&path).unwrap();
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("A", Some(true));
        let consent = remove_consent(&run, &choice).await;

        let done = remove_core_of(&run, choice, consent).await.unwrap();

        let text = done.outcome.text.plain();
        assert!(
            text.starts_with(&format!("Coyote cannot write {}", path.display())),
            "{text}"
        );
        assert!(text.contains("[[Coyote: A]]"), "{text}");
        assert!(matches!(
            done.restart.unwrap(),
            RestartCheck::Said(line)
                if line == super::super::service_restart::manual_restart_text(Some(&agent(&dir.path)))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert_eq!(recorded(&dir).len(), 2);
    }

    #[tokio::test]
    #[serial]
    async fn a_removal_written_keeps_its_outcome_when_the_restart_check_fails() {
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let path = config_path(&dir);
        let by_hand = fs::read_to_string(&path)
            .unwrap()
            .replace("[[Coyote: B]]", "[[Coyote: B,2]]");
        fs::write(&path, by_hand).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = mac_removal(&dir, &tools, &probe);
        let choice = removing("B,2", None);
        let consent = remove_consent(&run, &choice).await;

        let done = remove_core_of(&run, choice, consent).await.unwrap();

        assert_eq!(
            done.outcome.text.plain(),
            format!(
                "Wrote the change to {}; the old file is config.bak.",
                path.display()
            )
        );
        assert!(done.restart.is_err());
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: B"), "{written}");
        assert!(written.contains("[[Coyote: A]]"), "{written}");
    }

    #[tokio::test]
    #[serial]
    async fn remove_prints_the_written_line_before_a_failed_restart_check_errors() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[]);
        let dir = config_with(&[("A", "a.alpha.org", false), ("B", "b.beta.net", false)]);
        let path = config_path(&dir);
        let by_hand = fs::read_to_string(&path)
            .unwrap()
            .replace("[[Coyote: B]]", "[[Coyote: B,2]]");
        fs::write(&path, by_hand).unwrap();
        let tools = agent_in(&dir.path);
        let probe = Probe::new(None);
        let run = Removal {
            dir: &dir,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
        };

        let err = remove(run, Some("B,2"), true).await.unwrap_err();

        assert!(format!("{err:#}").contains("`B,2`"), "{err:#}");
        assert_eq!(
            capture::stdout_lines().last().unwrap(),
            &format!(
                "Wrote the change to {}; the old file is config.bak.",
                path.display()
            )
        );
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("Coyote: B"), "{written}");
        assert!(dir.path.join("config.bak").exists());
    }

    /// The add writes a block only under a name the restart check also accepts, so unlike
    /// a removal a find never reaches the restart check with a name it refuses.
    #[tokio::test]
    #[serial]
    async fn a_find_pick_the_restart_check_would_refuse_is_refused_before_the_write() {
        let dir = config_dir();
        let tools = Tools::new(|_| panic!("nothing is detected for a refused pick"));
        let probe = Probe::new(None);
        let choice = FindChoice {
            picks: vec![candidate("B,2", "b.beta.net")],
            keep: false,
        };

        let err = core_of(&mac(&dir, "", &tools, &probe), choice, Consent::Yes)
            .await
            .err()
            .unwrap();

        assert!(format!("{err:#}").contains("`B,2`"), "{err:#}");
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        assert!(!dir.path.join("config.bak").exists());
    }

    #[tokio::test]
    #[serial]
    async fn find_of_a_pick_the_restart_check_would_refuse_errors_before_the_write() {
        let _capture = capture::install();
        let _script = prompt_script::install_picks(&[selected(PICK_FOR_ME)]);
        let dir = config_dir();
        let url = directory(vec![tcp("B,2", "b.beta.net")]).await;
        let tools = Tools::new(|_| panic!("nothing is detected for a refused pick"));
        let probe = Probe::new(None);
        let run = Run {
            dir: &dir,
            url: &url,
            platform: Platform::MacOs,
            tools: &tools,
            probe: &probe,
            resolver: &NO_NAMES,
        };

        let err = find(run, false, true).await.unwrap_err();

        assert!(format!("{err:#}").contains("`B,2`"), "{err:#}");
        assert_eq!(capture::stdout_lines().last().unwrap(), PRIVACY_NOTICE);
        assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), TEMPLATE);
        assert!(!dir.path.join("config.bak").exists());
    }

    #[test]
    #[serial]
    fn a_peer_notice_prints_the_same_bytes_as_the_path_sink() {
        use crate::config::{CommandPrefix, LivePrefix, live_prefix_override};
        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        let home = dirs::home_dir().expect("a home directory");
        let path = home.join(".vault").join("config");
        let backup = home.join(".vault").join("config.bak");
        let other = TempDir::new("network-other");
        let lines = [
            other_config_refusal(&agent(&other.path), &path),
            written_text(&path, &backup),
            manual_remove_text(
                &path,
                "permission denied",
                &[ManualStep::RemoveBlock {
                    name: "Coyote: A".to_string(),
                }],
                &[],
            ),
            manual_text(
                &path,
                "permission denied",
                &[ManualStep::AddBlock {
                    text: "[[Coyote: A]]\n  type = TCPClientInterface".to_string(),
                }],
                &[],
            ),
        ];

        for line in lines {
            let _capture = capture::install();
            out_path_text(&line);
            MeshOutput.say(NoticeText::default().peer(line.clone()));
            assert_eq!(capture::stdout_lines(), [line.clone(), line]);
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_list_and_remove_screen_entry_points_need_the_mesh_service_config_first() {
        let _capture = capture::install();
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let prompter = crate::prompt::ScriptedPrompter::refusing();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        };
        let expected = rns_block::locate(&RnsdLocator::default(), &MeshRnsd::default())
            .err()
            .unwrap();

        let errors = [
            network_list_core(&cx).await.err(),
            network_remove_confirm(&cx, &removing("A", None))
                .await
                .err(),
            network_remove_core(&cx, removing("A", None), Consent::Yes)
                .await
                .err(),
        ];

        for err in errors {
            assert_eq!(format!("{:#}", err.unwrap()), format!("{expected:#}"));
        }
        assert!(capture::stdout_lines().is_empty());
    }
}
