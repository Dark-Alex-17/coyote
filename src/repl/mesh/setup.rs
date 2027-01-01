use super::*;
use crate::config::mesh_block;
use crate::config::mesh_config::{MeshRnsd, is_mailbox_server_address};
use crate::mesh::platform::Platform;
use crate::mesh::service_install::{
    CHECKING, DECLINED, INSTALL_QUESTION, INSTALLING, JOIN_WITH_MESH_ON, Relay, ScriptRunner,
    SystemRunner, check_installed, declined_steps, failed_text, installed_text, offer_text,
    run_relay,
};
use crate::mesh::service_restart::{ConfigProbe, InterfaceProbe, ServiceTools, SystemTools};
use crate::mesh::setup::{
    self as mesh_setup, DEFAULT_SERVICE, Install, KeyEffect, NextStep, ServiceSeen, SettingChange,
    SettingsAnswers, SetupAnswers, apply_note, key_effect, service_text,
};
use crate::mesh::{MeshSlot, RnsdLocator};
use crate::prompt::PromptCancelled;
use crate::sandbox::SANDBOX_ENV_FLAG;

const SANDBOX_REFUSAL: &str = "Setting up the mesh is not supported inside a sandbox; \
     set it up on the host, then re-create the sandbox";

const DISPLAY_NAME_QUESTION: &str = "What name should other sessions see for this installation?";
const PERSON_NAME_QUESTION: &str = "Your own name, shown with it (optional):";
const TYPE_A_NEW_NAME: &str = "Type a new one";
const NO_NAME: &str = "None";

const SERVICE_QUESTION: &str = "Which mesh service on this machine should Coyote use?";
const NAMED_SERVICE: &str = "One with its own name";
const TCP_SERVICE: &str = "One listening on a local TCP port";
const INSTANCE_QUESTION: &str = "The name the mesh service runs under:";
const BLANK_INSTANCE: &str = "The name cannot be blank.";
const PORT_QUESTION: &str = "The local TCP port the mesh service listens on:";
const BAD_PORT: &str = "That is not a port; use 1-65535.";

const JOIN_QUESTION: &str = "Join the mesh whenever Coyote starts?";

const BRIEF_QUESTION: &str =
    "What should your envoy tell trusted people who ask about this session?";
const BRIEF_OPTIONS: [(MeshBrief, &str); 3] = [
    (
        MeshBrief::Auto,
        "auto: your envoy answers from the session digest, your note and the todo list",
    ),
    (
        MeshBrief::Manual,
        "manual: only your note and the todo list",
    ),
    (MeshBrief::Off, "off: nothing about this session"),
];

const MAILBOX_QUESTION: &str = "Add a mailbox server, where messages wait while you are away?";
const ADD_MAILBOX: &str = "Add one by its address";
const MAILBOX_ADDRESS_QUESTION: &str = "The mailbox server's address:";
const BAD_MAILBOX_ADDRESS: &str =
    "That is not a mailbox server address; use the 32 hex characters of the server's full address.";

const WIDER_NETWORK_QUESTION: &str = "Reach sessions beyond this network?";
const ONLY_THIS_NETWORK: &str = "No, only this network";
const THROUGH_A_PUBLIC_ENTRY: &str = "Yes, through a public entry";

const CONFIRM_QUESTION: &str = "Write these settings to config.yaml?";
const WROTE: &str = "Wrote the mesh settings to config.yaml; the old file is config.yaml.bak.";
const ALREADY_MATCH: &str = "The mesh settings already match; config.yaml was not changed.";
const NOT_SET: &str = "not set";
const SETTINGS_CHANGED: &str =
    "config.yaml changed while the settings were open; nothing was written. Open them again.";

const FIRST_RUN_HELP: &str =
    "The mesh lets your sessions talk to your other sessions and to people you trust.";
const FIRST_RUN_QUESTION: &str = "Set up the mesh now?";
const SET_UP_LATER: &str = "You can set up the mesh any time with `.mesh setup`.";
const SETUP_DID_NOT_FINISH: &str = "The mesh setup did not finish";

/// `.mesh setup`: asks for the mesh settings, shows what changes, and writes the `mesh:`
/// block of config.yaml once the human agrees.
pub(super) async fn setup(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "", "setup")?;
    let path = paths::config_file();
    refuse_unless_settable(&path)?;
    let live = SessionMesh {
        slot: Arc::clone(&ctx.app.mesh),
        rnsd: ctx.app.config.mesh.rnsd.clone(),
    };
    let prompter = Arc::clone(&ctx.prompter);
    run_setup(
        prompter.as_ref(),
        Some(live),
        &path,
        |path, original, block| mesh_block::apply(ctx, path, original, block),
    )
    .await
}

/// The refusals `.mesh setup` makes before it reads `path`.
fn refuse_unless_settable(path: &Path) -> Result<()> {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!(SANDBOX_REFUSAL);
    }
    if !path.exists() {
        bail!(
            "There is no config file at {}; run `coyote` once to create one",
            path.display()
        );
    }
    Ok(())
}

/// The end of the first-run config wizard: offers to run `.mesh setup` on the config file
/// just written. Only an interrupt fails it, so a mesh problem never undoes a first run
/// whose config is already on disk.
pub(crate) async fn first_run_offer(prompter: &dyn Prompter, config_path: &Path) -> Result<()> {
    out_text(FIRST_RUN_HELP);
    if crate::prompt::confirm_or_cancel(prompter, FIRST_RUN_QUESTION, true)? != Some(true) {
        out_text(SET_UP_LATER);
        return Ok(());
    }
    // The wizard's caller loads config.yaml again, so the written settings are not kept.
    let written = run_setup(prompter, None, config_path, |path, original, block| {
        mesh_block::write(path, original, block).map(drop)
    });
    match written.await {
        Err(err) if !PromptCancelled::interrupted(&err) => {
            err_text(&format!("{SETUP_DID_NOT_FINISH}: {err:#}"));
            out_text(SET_UP_LATER);
            Ok(())
        }
        result => result,
    }
}

/// The running session's mesh slot, read once the answers are in since the node can join
/// while the questions stand, and the mesh service the session joins through.
struct SessionMesh {
    slot: Arc<MeshSlot>,
    rnsd: MeshRnsd,
}

/// Asks for the mesh settings, shows what changes, and once the human agrees writes the
/// `mesh:` block of the config file at `path` through `write`, which gets the path, the
/// file as read and the new block.
async fn run_setup(
    prompter: &dyn Prompter,
    live: Option<SessionMesh>,
    path: &Path,
    write: impl FnOnce(&Path, &str, &serde_json::Value) -> Result<()>,
) -> Result<()> {
    let original =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let current = mesh_block::current(&original)?;
    mesh_block::check_editable(&original)?;
    let now = mesh_setup::effective(&current)?;

    let answers = match ask_answers(prompter, &now)? {
        Asked::Answered(answers) => answers,
        // The first question has printed the usage instead.
        Asked::NoTerminal => return Ok(()),
        Asked::Cancelled => {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
    };
    let service = service_seen(live.as_ref(), &answers.rnsd).await;
    let mesh_on = live.is_some_and(|live| live.slot.get().is_some());
    let plan = mesh_setup::plan(&current, &answers, mesh_on, service, Platform::current())?;
    let locator = RnsdLocator::default();
    let probe = ConfigProbe::new(locator.clone(), &answers.rnsd);
    let deps = InstallDeps {
        runner: &SystemRunner,
        tools: &SystemTools,
        probe: &probe,
        locator,
    };
    if plan.changes.is_empty() {
        out_text(ALREADY_MATCH);
        print_next_steps(prompter, &deps, &plan.next_steps, mesh_on).await;
        return Ok(());
    }
    // Printed byte for byte: the rows hold config keys and the user's own names, which a
    // hint rewrite could take for commands.
    let preview = render_changes(&plan.changes);
    out_path_text(&preview);
    if !confirm_preview(prompter, &preview, CONFIRM_QUESTION)? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    write(path, &original, &plan.block)?;
    out_text(WROTE);
    print_next_steps(prompter, &deps, &plan.next_steps, mesh_on).await;
    Ok(())
}

/// What installing the mesh service runs and reads, so a test can stand in for the relay
/// script, the service manager and the mesh service.
struct InstallDeps<'a> {
    runner: &'a dyn ScriptRunner,
    tools: &'a dyn ServiceTools,
    probe: &'a dyn InterfaceProbe,
    locator: RnsdLocator,
}

enum Asked {
    Answered(SetupAnswers),
    NoTerminal,
    Cancelled,
}

/// Why a question gave no answer: with no terminal the first one prints the usage and
/// asks nothing, otherwise the human closed it with Esc.
fn unanswered() -> Asked {
    if can_ask() {
        Asked::Cancelled
    } else {
        Asked::NoTerminal
    }
}

/// The answers in question order, until a question goes unanswered.
fn ask_answers(prompter: &dyn Prompter, now: &MeshConfig) -> Result<Asked> {
    let Some(display_name) =
        ask_name(prompter, DISPLAY_NAME_QUESTION, now.display_name.as_deref())?
    else {
        return Ok(unanswered());
    };
    let Some(person_name) = ask_name(prompter, PERSON_NAME_QUESTION, now.person_name.as_deref())?
    else {
        return Ok(unanswered());
    };
    let Some(rnsd) = ask_service(prompter, &now.rnsd)? else {
        return Ok(unanswered());
    };
    let Some(join_at_startup) = ask_join(prompter, now.enabled)? else {
        return Ok(unanswered());
    };
    let Some(brief) = ask_brief(prompter, now.brief)? else {
        return Ok(unanswered());
    };
    let Some(mailbox_server) = ask_mailbox(prompter, &now.propagation_nodes)? else {
        return Ok(unanswered());
    };
    let Some(reach_wider_network) = ask_wider_network(prompter)? else {
        return Ok(unanswered());
    };
    Ok(Asked::Answered(SetupAnswers {
        display_name,
        person_name,
        rnsd,
        mailbox_server,
        join_at_startup,
        brief,
        reach_wider_network,
    }))
}

/// The position of the option picked from `options`, `None` on Esc.
fn pick_position(
    prompter: &dyn Prompter,
    question: &str,
    options: Vec<String>,
    now: Option<&str>,
) -> Result<Option<usize>> {
    let pick = Pick {
        group: "",
        verb: "setup",
        question,
        options: options.clone(),
        help: now.map(now_help),
    };
    Ok(pick_one(prompter, pick)?.and_then(|choice| options.iter().position(|o| *o == choice)))
}

/// The text typed for `question`, trimmed, `None` on Esc.
fn type_trimmed(prompter: &dyn Prompter, question: &str, now: &str) -> Result<Option<String>> {
    let typed = Typed {
        group: "",
        verb: "setup",
        question,
        help: Some(now_help(now)),
    };
    Ok(type_one(prompter, typed)?.map(|text| text.trim().to_string()))
}

fn now_help(now: &str) -> String {
    format!("Now: {now}")
}

/// A name kept, replaced or removed: the outer `None` is Esc, the inner one no name.
fn ask_name(
    prompter: &dyn Prompter,
    question: &str,
    now: Option<&str>,
) -> Result<Option<Option<String>>> {
    let Some(value) = now else {
        return Ok(type_trimmed(prompter, question, NOT_SET)?.map(non_blank));
    };
    let options = vec![
        format!("Keep \"{value}\""),
        TYPE_A_NEW_NAME.to_string(),
        NO_NAME.to_string(),
    ];
    Ok(
        match pick_position(prompter, question, options, Some(value))? {
            None => None,
            Some(0) => Some(Some(value.to_string())),
            Some(1) => type_trimmed(prompter, question, value)?.map(non_blank),
            Some(_) => Some(None),
        },
    )
}

fn non_blank(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

#[derive(Clone, Copy)]
enum ServiceChoice {
    Keep,
    Default,
    Named,
    Tcp,
}

fn ask_service(prompter: &dyn Prompter, now: &MeshRnsd) -> Result<Option<MeshRnsd>> {
    let configured = *now != MeshRnsd::default();
    let shown = service_text(now);
    let mut choices = Vec::new();
    if configured {
        choices.push((ServiceChoice::Keep, format!("Keep \"{shown}\"")));
    }
    choices.extend(
        [
            (ServiceChoice::Default, DEFAULT_SERVICE),
            (ServiceChoice::Named, NAMED_SERVICE),
            (ServiceChoice::Tcp, TCP_SERVICE),
        ]
        .map(|(choice, text)| (choice, text.to_string())),
    );
    let options = choices.iter().map(|(_, text)| text.clone()).collect();
    let Some(position) = pick_position(prompter, SERVICE_QUESTION, options, Some(&shown))? else {
        return Ok(None);
    };
    match choices[position].0 {
        ServiceChoice::Keep => Ok(Some(now.clone())),
        ServiceChoice::Default => Ok(Some(MeshRnsd::default())),
        ServiceChoice::Named => ask_instance(prompter, &shown),
        ServiceChoice::Tcp => ask_port(prompter, &shown),
    }
}

fn ask_instance(prompter: &dyn Prompter, now: &str) -> Result<Option<MeshRnsd>> {
    let mut question = INSTANCE_QUESTION.to_string();
    loop {
        let Some(name) = type_trimmed(prompter, &question, now)? else {
            return Ok(None);
        };
        if !name.is_empty() {
            return Ok(Some(MeshRnsd {
                instance: Some(name),
                port: None,
            }));
        }
        question = crate::prompt::reask(BLANK_INSTANCE, INSTANCE_QUESTION);
    }
}

fn ask_port(prompter: &dyn Prompter, now: &str) -> Result<Option<MeshRnsd>> {
    let mut question = PORT_QUESTION.to_string();
    loop {
        let Some(text) = type_trimmed(prompter, &question, now)? else {
            return Ok(None);
        };
        if let Some(port) = text.parse::<u16>().ok().filter(|port| *port != 0) {
            return Ok(Some(MeshRnsd {
                instance: None,
                port: Some(port),
            }));
        }
        question = crate::prompt::reask(BAD_PORT, PORT_QUESTION);
    }
}

fn ask_join(prompter: &dyn Prompter, now: bool) -> Result<Option<bool>> {
    let choices = [now, !now];
    let options = choices.map(|yes| if yes { "Yes" } else { "No" }.to_string());
    let shown = options[0].to_ascii_lowercase();
    Ok(
        pick_position(prompter, JOIN_QUESTION, options.to_vec(), Some(&shown))?
            .map(|position| choices[position]),
    )
}

fn ask_brief(prompter: &dyn Prompter, now: MeshBrief) -> Result<Option<MeshBrief>> {
    let mut choices = BRIEF_OPTIONS;
    choices.sort_by_key(|(brief, _)| *brief != now);
    let options = choices.iter().map(|(_, text)| text.to_string()).collect();
    Ok(
        pick_position(prompter, BRIEF_QUESTION, options, Some(&now.to_string()))?
            .map(|position| choices[position].0),
    )
}

/// The mailbox server to add: the outer `None` is Esc, the inner one keeps the list.
fn ask_mailbox(prompter: &dyn Prompter, now: &[String]) -> Result<Option<Option<String>>> {
    let shown = if now.is_empty() {
        "none".to_string()
    } else {
        now.join(", ")
    };
    let options = vec![
        format!("Keep the list as it is ({})", now.len()),
        ADD_MAILBOX.to_string(),
    ];
    match pick_position(prompter, MAILBOX_QUESTION, options, Some(&shown))? {
        None => return Ok(None),
        Some(0) => return Ok(Some(None)),
        Some(_) => {}
    }
    let mut question = MAILBOX_ADDRESS_QUESTION.to_string();
    loop {
        let Some(address) = type_trimmed(prompter, &question, &shown)? else {
            return Ok(None);
        };
        if is_mailbox_server_address(&address) {
            return Ok(Some(Some(address)));
        }
        question = crate::prompt::reask(BAD_MAILBOX_ADDRESS, MAILBOX_ADDRESS_QUESTION);
    }
}

/// Whether to point the user at the public entries once the settings are written. Nothing
/// in config.yaml holds the answer, so the question shows no current value.
fn ask_wider_network(prompter: &dyn Prompter) -> Result<Option<bool>> {
    let options = vec![
        ONLY_THIS_NETWORK.to_string(),
        THROUGH_A_PUBLIC_ENTRY.to_string(),
    ];
    Ok(
        pick_position(prompter, WIDER_NETWORK_QUESTION, options, None)?
            .map(|position| position == 1),
    )
}

/// The running node's mesh service row when the answer keeps the service it joined
/// through, else a fresh dial.
async fn service_seen(live: Option<&SessionMesh>, rnsd: &MeshRnsd) -> ServiceSeen {
    match live.and_then(|live| Some((live.slot.get()?, &live.rnsd))) {
        Some((runtime, joined_through)) if rnsd == joined_through => runtime
            .interface_states()
            .first()
            .map_or(ServiceSeen::Unknown, |status| {
                ServiceSeen::of(&status.state)
            }),
        _ => mesh_setup::probe_service(rnsd).await,
    }
}

fn render_changes(changes: &[SettingChange]) -> String {
    let mut table = mesh_table(&["setting", "now", "after"]);
    table.add_rows(changes.iter().map(|change| {
        [
            change.key,
            change.before.as_deref().unwrap_or(NOT_SET),
            change.after.as_deref().unwrap_or(NOT_SET),
        ]
    }));
    table.to_string()
}

/// Says what is left to do. The one step that acts, installing the mesh service, asks
/// first; its failure is printed and never fails the verb.
async fn print_next_steps(
    prompter: &dyn Prompter,
    deps: &InstallDeps<'_>,
    steps: &[NextStep],
    mesh_on: bool,
) {
    for step in steps {
        match step {
            NextStep::InstallService(Install::Offer(relay)) => {
                install_service(prompter, deps, *relay, mesh_on).await;
            }
            // Printed byte for byte: a hint rewrite must not touch the commands and URLs.
            NextStep::InstallService(_) => out_path_text(&step.text()),
            NextStep::FindWiderNetwork => {
                out_text(mesh_setup::REACH_WIDER_NETWORK);
                out_path_text(&format!("  {}", mesh_setup::FIND_WIDER_NETWORK_COMMAND));
            }
            step => out_text(&step.text()),
        }
    }
}

/// Offers to run the bundled relay script, runs it once the user agrees, and checks that
/// the mesh service it set up answers. Declined or failed, the user gets the steps by hand.
async fn install_service(
    prompter: &dyn Prompter,
    deps: &InstallDeps<'_>,
    relay: Relay,
    mesh_on: bool,
) {
    let offer = offer_text(relay);
    out_path_text(&offer);
    // A question that cannot be asked installs nothing.
    if !confirm_preview(prompter, &offer, INSTALL_QUESTION).unwrap_or(false) {
        out_text(DECLINED);
        out_path_text(&declined_steps(relay));
        return;
    }
    out_text(INSTALLING);
    if let Err(failed) = run_relay(deps.runner, relay).await {
        out_path_text(&failed_text(&failed, relay));
        return;
    }
    out_text(CHECKING);
    match check_installed(deps.tools, deps.probe, relay, &deps.locator).await {
        Ok(service) => {
            out_path_text(&installed_text(&service));
            if !mesh_on {
                out_text(JOIN_WITH_MESH_ON);
            }
        }
        Err(failed) => out_path_text(&failed_text(&failed, relay)),
    }
}

/// The questions and options the settings form asks, worded as `.mesh setup` words them.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) struct SettingsQuestions {
    pub(crate) display_name: &'static str,
    pub(crate) person_name: &'static str,
    pub(crate) service: &'static str,
    /// The default service, one with its own name, one on a TCP port.
    pub(crate) service_options: [&'static str; 3],
    pub(crate) instance: &'static str,
    pub(crate) port: &'static str,
    pub(crate) join: &'static str,
    pub(crate) brief: &'static str,
    pub(crate) brief_options: [(MeshBrief, &'static str); 3],
    pub(crate) mailbox: &'static str,
    pub(crate) add_mailbox: &'static str,
    pub(crate) mailbox_address: &'static str,
}

const SETTINGS_QUESTIONS: SettingsQuestions = SettingsQuestions {
    display_name: DISPLAY_NAME_QUESTION,
    person_name: PERSON_NAME_QUESTION,
    service: SERVICE_QUESTION,
    service_options: [DEFAULT_SERVICE, NAMED_SERVICE, TCP_SERVICE],
    instance: INSTANCE_QUESTION,
    port: PORT_QUESTION,
    join: JOIN_QUESTION,
    brief: BRIEF_QUESTION,
    brief_options: BRIEF_OPTIONS,
    mailbox: MAILBOX_QUESTION,
    add_mailbox: ADD_MAILBOX,
    mailbox_address: MAILBOX_ADDRESS_QUESTION,
};

/// The `mesh:` settings as config.yaml holds them, with the questions that edit them.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) struct SettingsForm {
    /// Answers that change nothing.
    pub(crate) now: SettingsAnswers,
    /// `mesh.propagation_nodes`, which `now.mailbox_server` can only add to.
    pub(crate) mailbox_servers: Vec<String>,
    pub(crate) questions: SettingsQuestions,
}

/// What saving the settings form would write, read from `original`.
pub(crate) struct SettingsPlan {
    original: String,
    block: serde_json::Value,
    changes: Vec<SettingChange>,
}

/// What saving the settings form did.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) struct SettingsSaved {
    pub(crate) outcome: CoreOutcome,
    /// The settings written, for the session to take up; `None` when nothing was written.
    pub(crate) mesh: Option<MeshConfig>,
    pub(crate) changes: Vec<(SettingChange, KeyEffect)>,
}

/// The settings form's current values and questions, refused where `.mesh setup` refuses
/// before it asks.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) fn settings_form(_app: &AppState) -> Result<SettingsForm> {
    let (_, current) = read_settings()?;
    let now = mesh_setup::effective(&current)?;
    Ok(SettingsForm {
        now: SettingsAnswers::of(&now),
        mailbox_servers: now.propagation_nodes,
        questions: SETTINGS_QUESTIONS,
    })
}

/// What saving `answers` would change, refusing an answer `.mesh setup` would ask again.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) fn settings_plan(_app: &AppState, answers: SettingsAnswers) -> Result<SettingsPlan> {
    refuse_settings_answers(&answers)?;
    let (original, current) = read_settings()?;
    let edit = mesh_setup::settings_edit(&current, &answers)?;
    Ok(SettingsPlan {
        original,
        block: edit.block,
        changes: edit.changes,
    })
}

/// The table of what changes and the question, with a token naming config.yaml as the
/// plan read it.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) fn settings_confirm(plan: &SettingsPlan) -> Confirm {
    Confirm::Preview {
        token: config_token(&plan.original),
        text: NoticeText::default()
            .peer(render_changes(&plan.changes))
            .frame(format!("\n{CONFIRM_QUESTION}")),
    }
}

/// Writes the plan's `mesh:` block when config.yaml is still the text the plan read and
/// `consent` carries its token; otherwise writes nothing. `.mesh off` then `.mesh on` is
/// named only when the mesh is on and a written key waits for it.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1951: settings form"))]
pub(crate) async fn settings_core(
    cx: &CoreCx<'_>,
    plan: SettingsPlan,
    consent: Consent,
) -> Result<SettingsSaved> {
    let path = paths::config_file();
    refuse_unless_settable(&path)?;
    let now =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let token_matches = matches!(&consent, Consent::Token(given) if *given == config_token(&now));
    if !token_matches || now != plan.original {
        bail!(SETTINGS_CHANGED);
    }
    if plan.changes.is_empty() {
        return Ok(SettingsSaved {
            outcome: CoreOutcome {
                text: ALREADY_MATCH.into(),
                warnings: Vec::new(),
            },
            mesh: None,
            changes: Vec::new(),
        });
    }
    let mesh = mesh_block::write(&path, &plan.original, &plan.block)?;
    let changes: Vec<_> = plan
        .changes
        .into_iter()
        .map(|change| {
            let effect = key_effect(change.key);
            (change, effect)
        })
        .collect();
    let warnings = apply_note(cx.app.mesh.get().is_some(), &changes)
        .map(NoticeText::from)
        .into_iter()
        .collect();
    Ok(SettingsSaved {
        outcome: CoreOutcome {
            text: WROTE.into(),
            warnings,
        },
        mesh: Some(mesh),
        changes,
    })
}

/// config.yaml as it is now and its `mesh:` block, refused as `.mesh setup` refuses.
fn read_settings() -> Result<(String, serde_json::Value)> {
    let path = paths::config_file();
    refuse_unless_settable(&path)?;
    let original =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let current = mesh_block::current(&original)?;
    mesh_block::check_editable(&original)?;
    Ok((original, current))
}

/// The checks `ask_instance`, `ask_port` and `ask_mailbox` ask again on.
fn refuse_settings_answers(answers: &SettingsAnswers) -> Result<()> {
    let rnsd = &answers.rnsd;
    if rnsd
        .instance
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        bail!(BLANK_INSTANCE);
    }
    if rnsd.port == Some(0) {
        bail!(BAD_PORT);
    }
    if answers
        .mailbox_server
        .as_deref()
        .is_some_and(|address| !is_mailbox_server_address(address.trim()))
    {
        bail!(BAD_MAILBOX_ADDRESS);
    }
    Ok(())
}

fn config_token(text: &str) -> String {
    hex_lower(&Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::mesh::service_install::fakes::{Outcome, Runner};
    use crate::mesh::service_install::{self, InstallFailed};
    use crate::mesh::service_restart::{Service, ServiceKind};
    use crate::mesh::setup::APPLY_WITH_OFF_ON;
    use crate::repl::mesh::service_restart::fakes::{
        LAUNCHCTL_PRINT, Probe, Tools, agent_missing, running_agent,
    };
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use serde_json::json;
    use serial_test::serial;
    use std::net::TcpListener;

    const BEFORE_MESH: &str = "\
# coyote settings
model: openai:gpt-4o # the default

save: true
mesh:
";

    const AFTER_MESH: &str = "\
# between
clients:
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# trailing
";

    const SERVER: &str = "0123456789abcdef0123456789abcdef";

    /// A config.yaml with `mesh_body` as its `mesh:` block, the prompt script and an
    /// output capture, for one run of the wizard.
    struct Wizard {
        _capture: capture::CaptureGuard,
        _script: prompt_script::ScriptGuard,
        _sandbox: EnvVarGuard,
        _config: TestConfigDirGuard,
        original: String,
    }

    impl Wizard {
        fn new(mesh_body: &str, script: prompt_script::ScriptGuard) -> Self {
            let config = TestConfigDirGuard::new("mesh-setup");
            let original = format!("{BEFORE_MESH}{mesh_body}{AFTER_MESH}");
            fs::write(paths::config_file(), &original).unwrap();
            Self {
                _capture: capture::install(),
                _script: script,
                _sandbox: EnvVarGuard::unset(SANDBOX_ENV_FLAG),
                _config: config,
                original,
            }
        }

        fn written(&self) -> String {
            fs::read_to_string(paths::config_file()).unwrap()
        }

        fn backup(&self) -> PathBuf {
            paths::config_file().with_file_name("config.yaml.bak")
        }

        fn assert_untouched(&self) {
            assert_eq!(self.written(), self.original);
            assert!(!self.backup().exists());
        }
    }

    fn ctx() -> RequestContext {
        let app = AppState::test_with(|config| config.function_calling_support = true);
        RequestContext::new(app, WorkingMode::Repl)
    }

    fn selected(text: &str) -> PromptAnswer {
        PromptAnswer::Selected(text.to_string())
    }

    fn keep(value: &str) -> PromptAnswer {
        selected(&format!("Keep \"{value}\""))
    }

    fn keep_list(len: usize) -> PromptAnswer {
        selected(&format!("Keep the list as it is ({len})"))
    }

    fn listening() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn change(key: &'static str, before: Option<&str>, after: Option<&str>) -> SettingChange {
        SettingChange {
            key,
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        }
    }

    fn assert_glossary(text: &str) {
        assert!(
            crate::mesh::vocabulary::retired_terms(text).is_empty(),
            "{text}"
        );
    }

    fn assert_every_request_uses_the_glossary() {
        for req in prompt_script::requests() {
            assert_glossary(&req.question);
            req.options
                .iter()
                .for_each(|option| assert_glossary(option));
            req.help.iter().for_each(|help| assert_glossary(help));
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_answers_are_previewed_and_written_keeping_everything_else() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  # mesh comment\n  display_name: old\n  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[true],
                &[Some(" Ada's laptop "), Some("Ada")],
                &[
                    selected(TYPE_A_NEW_NAME),
                    keep(&format!("port {port}")),
                    selected("Yes"),
                    selected(BRIEF_OPTIONS[1].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();

        setup(&mut ctx, None).await.unwrap();

        let block = json!({
            "display_name": "Ada's laptop",
            "rnsd": { "port": port },
            "person_name": "Ada",
            "enabled": true,
            "brief": "manual",
        });
        let written = wizard.written();
        assert_eq!(
            written,
            mesh_block::rewrite(&wizard.original, &block).unwrap()
        );
        assert!(
            written.starts_with(&format!("{BEFORE_MESH}  # mesh comment\n")),
            "{written}"
        );
        assert!(written.ends_with(AFTER_MESH), "{written}");
        assert_eq!(
            fs::read_to_string(wizard.backup()).unwrap(),
            wizard.original
        );
        let mesh = &ctx.app.config.mesh;
        assert_eq!(mesh.display_name.as_deref(), Some("Ada's laptop"));
        assert_eq!(mesh.person_name.as_deref(), Some("Ada"));
        assert!(mesh.enabled);
        assert_eq!(mesh.brief, MeshBrief::Manual);

        let preview = render_changes(&[
            change("mesh.display_name", Some("old"), Some("Ada's laptop")),
            change("mesh.person_name", None, Some("Ada")),
            change("mesh.enabled", Some("false"), Some("true")),
            change("mesh.brief", Some("auto"), Some("manual")),
        ]);
        assert!(preview.contains(NOT_SET), "{preview}");
        assert_eq!(capture::stdout_lines(), [preview, WROTE.to_string()]);

        let requests = prompt_script::requests();
        let questions: Vec<_> = requests.iter().map(|req| req.question.as_str()).collect();
        assert_eq!(
            questions,
            [
                DISPLAY_NAME_QUESTION,
                DISPLAY_NAME_QUESTION,
                PERSON_NAME_QUESTION,
                SERVICE_QUESTION,
                JOIN_QUESTION,
                BRIEF_QUESTION,
                MAILBOX_QUESTION,
                WIDER_NETWORK_QUESTION,
                CONFIRM_QUESTION,
            ]
        );
        assert_eq!(
            requests[0].options,
            ["Keep \"old\"", TYPE_A_NEW_NAME, NO_NAME]
        );
        assert_eq!(requests[0].help.as_deref(), Some("Now: old"));
        assert_eq!(
            requests[3].options,
            [
                format!("Keep \"port {port}\""),
                DEFAULT_SERVICE.to_string(),
                NAMED_SERVICE.to_string(),
                TCP_SERVICE.to_string(),
            ]
        );
        assert_eq!(requests[3].help, Some(format!("Now: port {port}")));
        assert_eq!(requests[4].options, ["No", "Yes"]);
        assert_eq!(requests[5].options[0], BRIEF_OPTIONS[0].1);
        assert_eq!(
            requests[7].options,
            [ONLY_THIS_NETWORK, THROUGH_A_PUBLIC_ENTRY]
        );
        assert_eq!(requests[7].help, None);
        let confirm = requests.last().unwrap();
        assert_eq!(confirm.action, PromptAction::Confirm);
        assert_eq!(confirm.default, Some(json!(false)));
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn esc_at_any_question_changes_nothing() {
        let body = "  display_name: old\n  person_name: Old\n";
        const ANSWERS_BEFORE_THE_MAILBOX_LIST: usize = 5;
        let answered = [
            keep("old"),
            keep("Old"),
            selected(DEFAULT_SERVICE),
            selected("No"),
            selected(BRIEF_OPTIONS[0].1),
            keep_list(0),
        ];
        let mut cases: Vec<(Vec<Option<&str>>, Vec<PromptAnswer>)> = (0..=answered.len())
            .map(|asked| {
                let mut picks = answered[..asked].to_vec();
                picks.push(PromptAnswer::Cancelled);
                (Vec::new(), picks)
            })
            .collect();
        cases.push((vec![None], vec![selected(TYPE_A_NEW_NAME)]));
        cases.push((
            vec![Some("4242x"), None],
            vec![keep("old"), keep("Old"), selected(TCP_SERVICE)],
        ));
        cases.push((
            vec![None],
            vec![keep("old"), keep("Old"), selected(NAMED_SERVICE)],
        ));
        let mut adding = answered[..ANSWERS_BEFORE_THE_MAILBOX_LIST].to_vec();
        adding.push(selected(ADD_MAILBOX));
        cases.push((vec![None], adding));

        for (texts, picks) in cases {
            let wizard = Wizard::new(body, prompt_script::install_answers(&[], &texts, &picks));
            setup(&mut ctx(), None).await.unwrap();
            wizard.assert_untouched();
            assert_eq!(
                capture::stdout_lines(),
                [NOTHING_CHANGED],
                "{texts:?} {picks:?}"
            );
            assert_eq!(prompt_script::prompts_asked(), texts.len() + picks.len());
        }
    }

    #[tokio::test]
    #[serial]
    async fn esc_at_a_first_typed_name_changes_nothing() {
        let wizard = Wizard::new("", prompt_script::install_answers(&[], &[None], &[]));
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), [NOTHING_CHANGED]);
        let [req] = prompt_script::requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, DISPLAY_NAME_QUESTION);
    }

    #[tokio::test]
    #[serial]
    async fn no_at_the_confirm_changes_nothing() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[false],
                &[Some("Ada"), Some("")],
                &[
                    keep(&format!("port {port}")),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();
        wizard.assert_untouched();
        let preview = render_changes(&[change("mesh.display_name", None, Some("Ada"))]);
        assert_eq!(
            capture::stdout_lines(),
            [preview, NOTHING_CHANGED.to_string()]
        );
        assert_eq!(ctx.app.config.mesh.display_name, None);
    }

    #[tokio::test]
    #[serial]
    async fn without_a_terminal_only_the_usage_is_printed() {
        let usage = {
            let _capture = capture::install();
            MeshOutput.usage("", "setup");
            capture::stdout_lines()
        };
        assert!(!usage.is_empty());
        for body in ["", "  display_name: old\n"] {
            let wizard = Wizard::new(body, prompt_script::install_non_interactive());
            setup(&mut ctx(), None).await.unwrap();
            wizard.assert_untouched();
            assert_eq!(capture::stdout_lines(), usage, "{body:?}");
            assert_eq!(prompt_script::prompts_asked(), 0);
        }
    }

    #[tokio::test]
    #[serial]
    async fn answers_matching_the_file_ask_no_confirm() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!(
                "  display_name: old\n  enabled: true\n  propagation_nodes: [{SERVER}]\n  rnsd:\n    port: {port}\n"
            ),
            prompt_script::install_answers(
                &[],
                &[Some("  ")],
                &[
                    keep("old"),
                    keep(&format!("port {port}")),
                    selected("Yes"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(1),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), [ALREADY_MATCH]);
        assert!(
            prompt_script::requests()
                .iter()
                .all(|req| req.action != PromptAction::Confirm)
        );
    }

    #[tokio::test]
    #[serial]
    async fn reaching_beyond_this_network_ends_with_the_command_that_finds_public_entries() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  display_name: old\n  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[],
                &[Some("")],
                &[
                    keep("old"),
                    keep(&format!("port {port}")),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(THROUGH_A_PUBLIC_ENTRY),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(
            capture::stdout_lines(),
            [
                ALREADY_MATCH,
                "To reach sessions beyond this network, run:",
                "  .mesh network find",
            ]
        );
        assert!(COMMANDS.iter().any(|spec| {
            format!(".mesh {} {}", spec.group, spec.verb) == mesh_setup::FIND_WIDER_NETWORK_COMMAND
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_configured_mesh_service_that_is_not_running_gets_the_steps_without_an_offer() {
        let port = crate::mesh::test_support::closed_port().await.to_string();
        let wizard = Wizard::new(
            "  display_name: old\n",
            prompt_script::install_answers(
                &[true],
                &[Some(""), Some(&port)],
                &[
                    keep("old"),
                    selected(TCP_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        let preview = render_changes(&[change("mesh.rnsd.port", None, Some(&port))]);
        assert_eq!(
            capture::stdout_lines(),
            [
                preview,
                WROTE.to_string(),
                service_install::other_service_text(&format!("port {port}"), Platform::current()),
            ]
        );
        assert_ne!(wizard.written(), wizard.original);
        let confirms = prompt_script::requests()
            .into_iter()
            .filter(|req| req.action == PromptAction::Confirm)
            .count();
        assert_eq!(confirms, 1);
    }

    #[tokio::test]
    #[serial]
    async fn a_bad_port_and_a_bad_mailbox_address_are_asked_again() {
        let (_listener, port) = listening();
        let port_text = port.to_string();
        let upper = SERVER.to_ascii_uppercase();
        let wizard = Wizard::new(
            "",
            prompt_script::install_answers(
                &[true],
                &[
                    Some("Ada"),
                    Some(""),
                    Some("0"),
                    Some("port"),
                    Some("65536"),
                    Some(&port_text),
                    Some("not-hex"),
                    Some(&upper),
                ],
                &[
                    selected(TCP_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    selected(ADD_MAILBOX),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();

        let mesh = &ctx.app.config.mesh;
        assert_eq!(mesh.rnsd.port, Some(port));
        assert_eq!(mesh.propagation_nodes, [SERVER]);
        assert_ne!(wizard.written(), wizard.original);
        let bad_port = crate::prompt::reask(BAD_PORT, PORT_QUESTION);
        let bad_address = crate::prompt::reask(BAD_MAILBOX_ADDRESS, MAILBOX_ADDRESS_QUESTION);
        let typed: Vec<_> = prompt_script::requests()
            .into_iter()
            .filter(|req| req.action == PromptAction::Input)
            .map(|req| req.question)
            .collect();
        assert_eq!(
            typed,
            [
                DISPLAY_NAME_QUESTION,
                PERSON_NAME_QUESTION,
                PORT_QUESTION,
                bad_port.as_str(),
                bad_port.as_str(),
                bad_port.as_str(),
                MAILBOX_ADDRESS_QUESTION,
                bad_address.as_str(),
            ]
        );
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn a_named_instance_is_asked_again_when_blank() {
        let wizard = Wizard::new(
            "  display_name: old\n",
            prompt_script::install_answers(
                &[true],
                &[Some(""), Some(" "), Some(" lab ")],
                &[
                    keep("old"),
                    selected(NAMED_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();

        assert_eq!(ctx.app.config.mesh.rnsd.instance.as_deref(), Some("lab"));
        assert_ne!(wizard.written(), wizard.original);
        let questions: Vec<_> = prompt_script::requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(questions[3], INSTANCE_QUESTION);
        assert_eq!(
            questions[4],
            crate::prompt::reask(BLANK_INSTANCE, INSTANCE_QUESTION)
        );
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn the_wizard_refuses_in_a_sandbox_and_without_a_config_file() {
        let _script = prompt_script::install_answers(&[], &[], &[]);
        let _config = TestConfigDirGuard::new("mesh-setup-missing");
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let err = setup(&mut ctx(), None).await.unwrap_err().to_string();
        assert!(err.starts_with("There is no config file at "), "{err}");

        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let err = setup(&mut ctx(), None).await.unwrap_err().to_string();
        assert_eq!(err, SANDBOX_REFUSAL);
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_refused_write_leaves_the_session_settings_alone() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  {{display_name: old, rnsd: {{port: {port}}}}}\n"),
            prompt_script::install_answers(&[], &[], &[]),
        );
        let mut ctx = ctx();
        let before = ctx.app.config.mesh.clone();

        let err = setup(&mut ctx, None).await.unwrap_err().to_string();

        assert!(err.contains("flow mapping"), "{err}");
        assert_eq!(prompt_script::prompts_asked(), 0);
        wizard.assert_untouched();
        assert_eq!(ctx.app.config.mesh, before);
    }

    fn first_run_lines(then: &[&str]) -> Vec<String> {
        std::iter::once(FIRST_RUN_HELP)
            .chain(then.iter().copied())
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    #[serial]
    async fn yes_at_the_first_run_offer_runs_the_setup_and_writes_the_mesh_block() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[true, true],
                &[Some("Ada"), Some("")],
                &[
                    keep(&format!("port {port}")),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );

        first_run_offer(&prompt_script::Scripted, &paths::config_file())
            .await
            .unwrap();

        let written = wizard.written();
        assert_eq!(
            mesh_block::current(&written).unwrap()["display_name"],
            json!("Ada")
        );
        assert_eq!(
            fs::read_to_string(wizard.backup()).unwrap(),
            wizard.original
        );
        let preview = render_changes(&[change("mesh.display_name", None, Some("Ada"))]);
        assert_eq!(capture::stdout_lines(), first_run_lines(&[&preview, WROTE]));
        let requests = prompt_script::requests();
        assert_eq!(requests[0].question, FIRST_RUN_QUESTION);
        assert_eq!(requests[0].action, PromptAction::Confirm);
        assert_eq!(requests[0].default, Some(json!(true)));
        assert_eq!(requests[1].question, DISPLAY_NAME_QUESTION);
        assert_eq!(requests.last().unwrap().question, CONFIRM_QUESTION);
    }

    #[tokio::test]
    #[serial]
    async fn no_or_esc_at_the_first_run_offer_prints_the_pointer_and_asks_nothing_else() {
        for answer in [PromptAnswer::Confirmed(false), PromptAnswer::Cancelled] {
            let wizard = Wizard::new("", prompt_script::install(&[]));
            let prompter = crate::prompt::ScriptedPrompter::new(vec![answer.clone()]);

            first_run_offer(&prompter, &paths::config_file())
                .await
                .unwrap();

            wizard.assert_untouched();
            assert_eq!(
                capture::stdout_lines(),
                first_run_lines(&[SET_UP_LATER]),
                "{answer:?}"
            );
            let [req] = prompter.requests().try_into().unwrap();
            assert_eq!(req.question, FIRST_RUN_QUESTION);
            assert_eq!(req.default, Some(json!(true)));
            assert_eq!(prompt_script::prompts_asked(), 0);
        }
    }

    #[tokio::test]
    #[serial]
    async fn esc_inside_the_first_run_setup_changes_nothing_and_succeeds() {
        let wizard = Wizard::new("", prompt_script::install_answers(&[true], &[None], &[]));

        first_run_offer(&prompt_script::Scripted, &paths::config_file())
            .await
            .unwrap();

        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), first_run_lines(&[NOTHING_CHANGED]));
    }

    #[tokio::test]
    #[serial]
    async fn ctrl_c_at_the_first_run_offer_or_inside_its_setup_is_an_error() {
        let wizard = Wizard::new("  display_name: old\n", prompt_script::install(&[]));
        let prompter = crate::prompt::ScriptedPrompter::new(vec![PromptAnswer::Interrupted]);
        let err = first_run_offer(&prompter, &paths::config_file())
            .await
            .unwrap_err();
        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), first_run_lines(&[]));

        let wizard = Wizard::new(
            "  display_name: old\n",
            prompt_script::install_answers(&[true], &[], &[PromptAnswer::Interrupted]),
        );
        let err = first_run_offer(&prompt_script::Scripted, &paths::config_file())
            .await
            .unwrap_err();
        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), first_run_lines(&[]));
    }

    #[tokio::test]
    #[serial]
    async fn a_setup_error_after_yes_prints_why_and_the_pointer_and_still_succeeds() {
        let wizard = Wizard::new("  enabled: [true\n", prompt_script::install(&[true]));
        let why = mesh_block::current(&wizard.original).unwrap_err();

        first_run_offer(&prompt_script::Scripted, &paths::config_file())
            .await
            .unwrap();

        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), first_run_lines(&[SET_UP_LATER]));
        assert_eq!(
            capture::stderr_lines(),
            [format!("{SETUP_DID_NOT_FINISH}: {why:#}")]
        );
        assert_eq!(prompt_script::prompts_asked(), 1);
    }

    const RNSD_DIR: &str = "/Users/ada/.reticulum";

    fn agent_running(call: &str) -> (i32, String) {
        match call {
            "id -u" => (0, "501\n".to_string()),
            LAUNCHCTL_PRINT => (0, running_agent(RNSD_DIR)),
            _ => (0, String::new()),
        }
    }

    fn agent() -> Service {
        Service {
            kind: ServiceKind::LaunchdAgent {
                domain: "gui/501".to_string(),
            },
            config_dir: PathBuf::from(RNSD_DIR),
        }
    }

    /// Prints `steps` with the relay script, the service manager and the mesh service
    /// standing in, on macOS.
    async fn print_with(
        steps: &[NextStep],
        runner: &Runner,
        tools: &Tools,
        probe: &Probe,
        mesh_on: bool,
    ) {
        let deps = InstallDeps {
            runner,
            tools,
            probe,
            locator: RnsdLocator {
                dir_override: Some(PathBuf::from(RNSD_DIR)),
            },
        };
        print_next_steps(&prompt_script::Scripted, &deps, steps, mesh_on).await;
    }

    async fn offer_with(runner: &Runner, tools: &Tools, probe: &Probe, mesh_on: bool) {
        let offer = [NextStep::InstallService(Install::Offer(Relay::MacOs))];
        print_with(&offer, runner, tools, probe, mesh_on).await;
    }

    #[tokio::test]
    #[serial]
    async fn each_next_step_prints_its_own_lines() {
        let runner = Runner::new(Outcome::Exits(Some(0)));
        let tools = Tools::new(agent_running);
        let probe = Probe::new(Some(Vec::new()));
        let _capture = capture::install();
        let steps = [NextStep::ApplyWithOffOn, NextStep::FindWiderNetwork];
        print_with(&steps, &runner, &tools, &probe, true).await;
        assert_eq!(
            capture::stdout_lines(),
            [
                APPLY_WITH_OFF_ON,
                mesh_setup::REACH_WIDER_NETWORK,
                "  .mesh network find"
            ]
        );

        for install in [
            Install::OtherPlatform,
            Install::OtherService {
                rnsd: MeshRnsd {
                    instance: Some("work".to_string()),
                    port: None,
                },
                platform: Platform::Windows,
            },
        ] {
            let _capture = capture::install();
            let step = NextStep::InstallService(install);
            print_with(std::slice::from_ref(&step), &runner, &tools, &probe, false).await;
            assert_eq!(capture::stdout_lines(), [step.text()]);
        }
        assert!(runner.runs().is_empty());
        assert!(tools.calls().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn declining_the_install_runs_nothing_and_prints_the_steps() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[false]);
        let runner = Runner::new(Outcome::Exits(Some(0)));
        let tools = Tools::new(agent_running);
        let probe = Probe::new(Some(Vec::new()));

        offer_with(&runner, &tools, &probe, false).await;

        assert!(runner.runs().is_empty());
        assert!(tools.calls().is_empty());
        assert_eq!(probe.polls(), 0);
        assert_eq!(
            capture::stdout_lines(),
            [
                service_install::offer_text(Relay::MacOs),
                DECLINED.to_string(),
                declined_steps(Relay::MacOs),
            ]
        );
        let [req] = prompt_script::requests().try_into().unwrap();
        assert_eq!(req.question, INSTALL_QUESTION);
        assert_eq!(req.default, Some(json!(false)));
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn an_install_question_that_cannot_be_asked_counts_as_declined() {
        let _capture = capture::install();
        let _script = prompt_script::install_non_interactive();
        let runner = Runner::new(Outcome::Exits(Some(0)));
        let tools = Tools::new(agent_running);
        let probe = Probe::new(Some(Vec::new()));

        offer_with(&runner, &tools, &probe, false).await;

        assert!(runner.runs().is_empty());
        assert_eq!(
            capture::stdout_lines(),
            [
                service_install::offer_text(Relay::MacOs),
                DECLINED.to_string(),
                declined_steps(Relay::MacOs),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn yes_runs_the_relay_script_and_checks_the_service_answers() {
        for mesh_on in [false, true] {
            let _capture = capture::install();
            let _script = prompt_script::install(&[true]);
            let runner = Runner::new(Outcome::Exits(Some(0)));
            let tools = Tools::new(agent_running);
            let probe = Probe::new(Some(Vec::new()));

            offer_with(&runner, &tools, &probe, mesh_on).await;

            assert_eq!(runner.runs(), [Relay::MacOs]);
            assert_eq!(tools.calls(), ["id -u", LAUNCHCTL_PRINT]);
            assert_eq!(probe.polls(), 1);
            let mut want = vec![
                service_install::offer_text(Relay::MacOs),
                INSTALLING.to_string(),
                CHECKING.to_string(),
                installed_text(&agent()),
            ];
            if !mesh_on {
                want.push(JOIN_WITH_MESH_ON.to_string());
            }
            assert_eq!(capture::stdout_lines(), want, "mesh on: {mesh_on}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_script_that_fails_or_sets_up_no_service_prints_why_and_the_steps() {
        let offer = service_install::offer_text(Relay::MacOs);
        let exited = InstallFailed::Exited { code: Some(3) };
        for (outcome, answer, want) in [
            (
                Outcome::Exits(Some(3)),
                agent_running as fn(&str) -> (i32, String),
                vec![
                    offer.clone(),
                    INSTALLING.to_string(),
                    failed_text(&exited, Relay::MacOs),
                ],
            ),
            (
                Outcome::Exits(Some(0)),
                agent_missing,
                vec![
                    offer.clone(),
                    INSTALLING.to_string(),
                    CHECKING.to_string(),
                    failed_text(&InstallFailed::NoService, Relay::MacOs),
                ],
            ),
        ] {
            let _capture = capture::install();
            let _script = prompt_script::install(&[true]);
            let runner = Runner::new(outcome);
            let tools = Tools::new(answer);
            let probe = Probe::new(Some(Vec::new()));

            offer_with(&runner, &tools, &probe, false).await;

            assert_eq!(runner.runs(), [Relay::MacOs]);
            assert_eq!(probe.polls(), 0);
            assert_eq!(capture::stdout_lines(), want, "{outcome:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn a_service_that_never_answers_names_its_status_command() {
        let _capture = capture::install();
        let _script = prompt_script::install(&[true]);
        let runner = Runner::new(Outcome::Exits(Some(0)));
        let tools = Tools::new(agent_running);
        let probe = Probe::new(None);

        offer_with(&runner, &tools, &probe, false).await;

        assert!(probe.polls() > 1);
        assert_eq!(
            capture::stdout_lines(),
            [
                service_install::offer_text(Relay::MacOs),
                INSTALLING.to_string(),
                CHECKING.to_string(),
                failed_text(&InstallFailed::NoAnswer(agent()), Relay::MacOs),
            ]
        );
    }

    #[test]
    fn every_wizard_string_uses_the_glossary() {
        let texts = [
            SANDBOX_REFUSAL,
            DISPLAY_NAME_QUESTION,
            PERSON_NAME_QUESTION,
            TYPE_A_NEW_NAME,
            NO_NAME,
            SERVICE_QUESTION,
            DEFAULT_SERVICE,
            NAMED_SERVICE,
            TCP_SERVICE,
            INSTANCE_QUESTION,
            BLANK_INSTANCE,
            PORT_QUESTION,
            BAD_PORT,
            JOIN_QUESTION,
            BRIEF_QUESTION,
            MAILBOX_QUESTION,
            ADD_MAILBOX,
            MAILBOX_ADDRESS_QUESTION,
            BAD_MAILBOX_ADDRESS,
            WIDER_NETWORK_QUESTION,
            ONLY_THIS_NETWORK,
            THROUGH_A_PUBLIC_ENTRY,
            CONFIRM_QUESTION,
            WROTE,
            ALREADY_MATCH,
            NOT_SET,
            FIRST_RUN_HELP,
            FIRST_RUN_QUESTION,
            SET_UP_LATER,
            SETUP_DID_NOT_FINISH,
        ];
        for text in texts.into_iter().chain(BRIEF_OPTIONS.map(|(_, text)| text)) {
            assert_glossary(text);
        }
    }

    const SETTINGS_BODY: &str = "  # mesh comment
  announce: false
  display_name: old
  steering:
    enabled: true
  fetch:
    max_bytes: 1024
";

    fn settings_wizard(body: &str) -> Wizard {
        Wizard::new(body, prompt_script::install_answers(&[], &[], &[]))
    }

    fn settings_now(app: &AppState) -> SettingsAnswers {
        settings_form(app).unwrap().now
    }

    fn consent_for(confirm: &Confirm) -> Consent {
        let Confirm::Preview { token, .. } = confirm else {
            panic!("not a preview");
        };
        Consent::Token(token.clone())
    }

    async fn save(
        ctx: &RequestContext,
        plan: SettingsPlan,
        consent: Consent,
    ) -> Result<SettingsSaved> {
        let abort = crate::utils::create_abort_signal();
        let cx = CoreCx {
            app: &ctx.app,
            abort: &abort,
            prompter: ctx.prompter.as_ref(),
        };
        settings_core(&cx, plan, consent).await
    }

    #[tokio::test]
    #[serial]
    async fn the_settings_form_holds_the_current_values_and_the_setup_questions() {
        let _wizard = settings_wizard(&format!(
            "  display_name: old\n  enabled: true\n  brief: manual\n  rnsd:\n    port: 4242\n  propagation_nodes: [{SERVER}]\n  peer_max_concurrent: 3\n  peer_max_cost_usd_per_hour: 2.5\n  fetch:\n    inbox_dir: /srv/inbox\n"
        ));

        let form = settings_form(&ctx().app).unwrap();

        let defaults = MeshConfig::default();
        assert_eq!(
            form.now,
            SettingsAnswers {
                display_name: Some("old".to_string()),
                person_name: None,
                rnsd: MeshRnsd {
                    instance: None,
                    port: Some(4242),
                },
                mailbox_server: None,
                join_at_startup: true,
                brief: MeshBrief::Manual,
                limits: crate::mesh::limits::PeerLimitConfig {
                    messages_per_hour: defaults.peer_max_messages_per_hour,
                    concurrency: 3,
                    tokens_per_hour: defaults.peer_max_tokens_per_hour,
                    cost_usd_per_hour: 2.5,
                },
                inbox_dir: Some(PathBuf::from("/srv/inbox")),
            }
        );
        assert_eq!(form.mailbox_servers, [SERVER]);
        let q = &form.questions;
        let questions = [
            q.display_name,
            q.person_name,
            q.service,
            q.instance,
            q.port,
            q.join,
            q.brief,
            q.mailbox,
            q.add_mailbox,
            q.mailbox_address,
        ];
        assert_eq!(
            questions,
            [
                DISPLAY_NAME_QUESTION,
                PERSON_NAME_QUESTION,
                SERVICE_QUESTION,
                INSTANCE_QUESTION,
                PORT_QUESTION,
                JOIN_QUESTION,
                BRIEF_QUESTION,
                MAILBOX_QUESTION,
                ADD_MAILBOX,
                MAILBOX_ADDRESS_QUESTION,
            ]
        );
        assert_eq!(
            q.service_options,
            [DEFAULT_SERVICE, NAMED_SERVICE, TCP_SERVICE]
        );
        assert_eq!(q.brief_options, BRIEF_OPTIONS);
        let offered = questions
            .into_iter()
            .chain(q.service_options)
            .chain(q.brief_options.map(|(_, text)| text));
        for text in offered {
            assert_glossary(text);
            for left_out in [
                WIDER_NETWORK_QUESTION,
                ONLY_THIS_NETWORK,
                THROUGH_A_PUBLIC_ENTRY,
                INSTALL_QUESTION,
            ] {
                assert_ne!(text, left_out);
            }
        }
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert!(capture::stdout_lines().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn the_settings_form_refuses_where_the_wizard_refuses() {
        let _script = prompt_script::install_answers(&[], &[], &[]);
        let _config = TestConfigDirGuard::new("mesh-settings-missing");
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let app = ctx().app;
        let err = settings_form(&app).err().unwrap().to_string();
        assert!(err.starts_with("There is no config file at "), "{err}");

        {
            let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
            let err = settings_form(&app).err().unwrap().to_string();
            assert_eq!(err, SANDBOX_REFUSAL);
        }

        let wizard = settings_wizard("  {display_name: old}\n");
        let err = settings_form(&app).err().unwrap().to_string();
        assert!(err.contains("flow mapping"), "{err}");
        wizard.assert_untouched();
    }

    #[tokio::test]
    #[serial]
    async fn the_settings_plan_lists_the_setup_rows_then_the_limits_and_inbox_dir() {
        let _wizard = settings_wizard(SETTINGS_BODY);
        let app = ctx().app;
        let mut answers = settings_now(&app);
        answers.person_name = Some("Ada".to_string());
        answers.brief = MeshBrief::Off;
        answers.limits.concurrency = 3;
        answers.limits.cost_usd_per_hour = 2.5;
        answers.inbox_dir = Some(PathBuf::from("/srv/inbox"));

        let plan = settings_plan(&app, answers).unwrap();

        let defaults = MeshConfig::default();
        let concurrent = defaults.peer_max_concurrent.to_string();
        let cost = defaults.peer_max_cost_usd_per_hour.to_string();
        assert_eq!(
            plan.changes,
            [
                change("mesh.person_name", None, Some("Ada")),
                change("mesh.brief", Some("auto"), Some("off")),
                change("mesh.peer_max_concurrent", Some(&concurrent), Some("3")),
                change("mesh.peer_max_cost_usd_per_hour", Some(&cost), Some("2.5")),
                change("mesh.fetch.inbox_dir", None, Some("/srv/inbox")),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn the_settings_plan_refuses_what_the_wizard_asks_again_and_what_validation_refuses() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let app = ctx().app;
        let now = settings_now(&app);
        let rnsd = |instance: Option<&str>, port: Option<u16>| SettingsAnswers {
            rnsd: MeshRnsd {
                instance: instance.map(str::to_string),
                port,
            },
            ..now.clone()
        };
        let cost = |value: f64| {
            let mut answers = now.clone();
            answers.limits.cost_usd_per_hour = value;
            answers
        };
        let cases = [
            (rnsd(Some(" "), None), BLANK_INSTANCE.to_string()),
            (rnsd(None, Some(0)), BAD_PORT.to_string()),
            (
                SettingsAnswers {
                    mailbox_server: Some("not-hex".to_string()),
                    ..now.clone()
                },
                BAD_MAILBOX_ADDRESS.to_string(),
            ),
            (
                cost(-1.0),
                "mesh.peer_max_cost_usd_per_hour is -1, which is out of range; use 0 (no ceiling) or a positive amount".to_string(),
            ),
            (
                cost(f64::NAN),
                "mesh.peer_max_cost_usd_per_hour is NaN, which is out of range; use 0 (no ceiling) or a positive amount".to_string(),
            ),
            (
                SettingsAnswers {
                    inbox_dir: Some(PathBuf::from("inbox")),
                    ..now.clone()
                },
                "mesh.fetch.inbox_dir is 'inbox', which is not absolute; use an absolute path"
                    .to_string(),
            ),
        ];
        for (answers, refusal) in cases {
            let err = settings_plan(&app, answers).err().unwrap();
            assert_eq!(err.to_string(), refusal);
        }
        wizard.assert_untouched();
    }

    #[tokio::test]
    #[serial]
    async fn the_settings_confirm_shows_the_table_and_asks_to_write() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let app = ctx().app;
        let mut answers = settings_now(&app);
        answers.person_name = Some("Ada".to_string());
        let plan = settings_plan(&app, answers).unwrap();

        let confirm = settings_confirm(&plan);

        let Confirm::Preview { token, text } = &confirm else {
            panic!("not a preview");
        };
        assert_eq!(*token, config_token(&wizard.original));
        let table = render_changes(&[change("mesh.person_name", None, Some("Ada"))]);
        assert!(table.contains("setting"), "{table}");
        assert_eq!(text.plain(), format!("{table}\n{CONFIRM_QUESTION}"));
        let header = table.lines().find(|line| line.contains("setting")).unwrap();
        let words: Vec<&str> = header
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        assert_eq!(words, ["setting", "now", "after"], "{table}");
    }

    #[tokio::test]
    #[serial]
    async fn saving_the_settings_writes_the_block_keeping_the_rest_of_the_file() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let mut answers = settings_now(&ctx.app);
        answers.brief = MeshBrief::Off;
        answers.limits.concurrency = 3;
        answers.inbox_dir = Some(PathBuf::from("/srv/inbox"));
        let plan = settings_plan(&ctx.app, answers).unwrap();
        let consent = consent_for(&settings_confirm(&plan));

        let saved = save(&ctx, plan, consent).await.unwrap();

        let written = wizard.written();
        assert_eq!(
            written,
            format!(
                "{BEFORE_MESH}  # mesh comment
  announce: false
  display_name: old
  steering:
    enabled: true
  fetch:
    max_bytes: 1024
    inbox_dir: /srv/inbox
  brief: off
  peer_max_concurrent: 3
{AFTER_MESH}"
            )
        );
        assert_eq!(
            fs::read_to_string(wizard.backup()).unwrap(),
            wizard.original
        );
        let on_disk = mesh_setup::effective(&mesh_block::current(&written).unwrap()).unwrap();
        assert_eq!(saved.mesh, Some(on_disk));
        assert_eq!(saved.outcome.text.plain(), WROTE);
        assert!(saved.outcome.warnings.is_empty());
        let effects: Vec<_> = saved
            .changes
            .iter()
            .map(|(change, effect)| (change.key, *effect))
            .collect();
        assert_eq!(
            effects,
            [
                ("mesh.brief", KeyEffect::Live),
                ("mesh.peer_max_concurrent", KeyEffect::Rejoin),
                ("mesh.fetch.inbox_dir", KeyEffect::Rejoin),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn settings_that_already_match_write_nothing() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let plan = settings_plan(&ctx.app, settings_now(&ctx.app)).unwrap();
        let consent = consent_for(&settings_confirm(&plan));

        let saved = save(&ctx, plan, consent).await.unwrap();

        assert_eq!(saved.outcome.text.plain(), ALREADY_MATCH);
        assert!(saved.outcome.warnings.is_empty());
        assert_eq!(saved.mesh, None);
        assert!(saved.changes.is_empty());
        wizard.assert_untouched();
    }

    #[tokio::test]
    #[serial]
    async fn a_config_changed_since_the_confirm_is_refused_and_left_alone() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let mut answers = settings_now(&ctx.app);
        answers.person_name = Some("Ada".to_string());
        let plan = settings_plan(&ctx.app, answers.clone()).unwrap();
        let consent = consent_for(&settings_confirm(&plan));
        let edited = format!("{}# edited\n", wizard.original);
        fs::write(paths::config_file(), &edited).unwrap();

        let err = save(&ctx, plan, consent).await.err().unwrap();

        assert_eq!(err.to_string(), SETTINGS_CHANGED);
        assert_eq!(wizard.written(), edited);
        assert!(!wizard.backup().exists());

        fs::write(paths::config_file(), &wizard.original).unwrap();
        let plan = settings_plan(&ctx.app, answers).unwrap();
        let err = save(&ctx, plan, Consent::Yes).await.err().unwrap();
        assert_eq!(err.to_string(), SETTINGS_CHANGED);
        wizard.assert_untouched();
        assert_glossary(SETTINGS_CHANGED);
    }

    #[tokio::test]
    #[serial]
    async fn a_stale_plan_with_the_token_of_a_fresh_plan_is_refused_and_left_alone() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let mut answers = settings_now(&ctx.app);
        answers.person_name = Some("Ada".to_string());
        let stale = settings_plan(&ctx.app, answers.clone()).unwrap();
        let edited = format!("{}# edited\n", wizard.original);
        fs::write(paths::config_file(), &edited).unwrap();
        let fresh = settings_plan(&ctx.app, answers).unwrap();
        let consent = consent_for(&settings_confirm(&fresh));

        let err = save(&ctx, stale, consent).await.err().unwrap();

        assert_eq!(err.to_string(), SETTINGS_CHANGED);
        assert_eq!(wizard.written(), edited);
        assert!(!wizard.backup().exists());
    }

    #[tokio::test]
    #[serial]
    async fn saving_the_settings_refuses_in_a_sandbox_or_without_a_config_file() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let mut answers = settings_now(&ctx.app);
        answers.person_name = Some("Ada".to_string());

        {
            let plan = settings_plan(&ctx.app, answers.clone()).unwrap();
            let consent = consent_for(&settings_confirm(&plan));
            let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
            let err = save(&ctx, plan, consent).await.err().unwrap();
            assert_eq!(err.to_string(), SANDBOX_REFUSAL);
        }
        wizard.assert_untouched();

        let plan = settings_plan(&ctx.app, answers).unwrap();
        let consent = consent_for(&settings_confirm(&plan));
        fs::remove_file(paths::config_file()).unwrap();
        let err = save(&ctx, plan, consent).await.err().unwrap().to_string();
        assert!(err.starts_with("There is no config file at "), "{err}");
        assert!(!paths::config_file().exists());
        assert!(!wizard.backup().exists());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_rejoin_change_saved_while_joined_names_off_then_on() {
        let wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let started = crate::mesh::test_support::started_runtime("settings-rejoin").await;
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let mut answers = settings_now(&ctx.app);
        answers.person_name = Some("Ada".to_string());
        answers.limits.concurrency = 3;
        let plan = settings_plan(&ctx.app, answers).unwrap();
        let consent = consent_for(&settings_confirm(&plan));

        let saved = save(&ctx, plan, consent).await.unwrap();

        assert_eq!(saved.outcome.text.plain(), WROTE);
        let warnings: Vec<_> = saved.outcome.warnings.iter().map(|w| w.plain()).collect();
        assert_eq!(warnings, [APPLY_WITH_OFF_ON]);
        let effects: Vec<_> = saved
            .changes
            .iter()
            .map(|(change, effect)| (change.key, *effect))
            .collect();
        assert_eq!(
            effects,
            [
                ("mesh.person_name", KeyEffect::Rejoin),
                ("mesh.peer_max_concurrent", KeyEffect::Rejoin),
            ]
        );
        let written = wizard.written();
        let on_disk = mesh_setup::effective(&mesh_block::current(&written).unwrap()).unwrap();
        assert_eq!(saved.mesh, Some(on_disk));

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_live_change_saved_while_joined_says_nothing_more() {
        let _wizard = settings_wizard(SETTINGS_BODY);
        let ctx = ctx();
        let started = crate::mesh::test_support::started_runtime("settings-live").await;
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let mut answers = settings_now(&ctx.app);
        answers.brief = MeshBrief::Off;
        let plan = settings_plan(&ctx.app, answers).unwrap();
        let consent = consent_for(&settings_confirm(&plan));

        let saved = save(&ctx, plan, consent).await.unwrap();

        assert_eq!(saved.outcome.text.plain(), WROTE);
        assert!(saved.outcome.warnings.is_empty());
        let effects: Vec<_> = saved
            .changes
            .iter()
            .map(|(change, effect)| (change.key, *effect))
            .collect();
        assert_eq!(effects, [("mesh.brief", KeyEffect::Live)]);

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    #[test]
    fn a_rejoin_change_while_the_mesh_is_on_names_off_then_on() {
        let rejoin = change("mesh.rnsd.port", None, Some("4242"));
        let effect = key_effect(rejoin.key);
        assert_eq!(
            apply_note(true, &[(rejoin.clone(), effect)]),
            Some(APPLY_WITH_OFF_ON)
        );
        assert_eq!(apply_note(false, &[(rejoin, effect)]), None);
    }
}
