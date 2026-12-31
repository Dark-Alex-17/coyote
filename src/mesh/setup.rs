//! The plan behind `.mesh setup`: the user's answers merged into the `mesh:` block of
//! config.yaml, the settings that change, and the steps left to the user. Asks nothing,
//! prints nothing and writes nothing; `config::mesh_block::write` writes the block.

use crate::config::mesh_config::{MeshBrief, MeshConfig, MeshRnsd};
use crate::mesh::limits::PeerLimitConfig;
use crate::mesh::platform::Platform;
use crate::mesh::service_install::{self, Relay, served_by_relay};
use crate::mesh::{DialAdvice, DialFailure, InterfaceState, LocalEndpoint};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpStream;

/// Installs the mesh service on Linux and macOS and keeps it running, as the README
/// gives it.
pub(crate) const INSTALL_COMMAND_UNIX: &str = "curl -fsSL https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.sh | bash";
/// The Windows twin of [`INSTALL_COMMAND_UNIX`].
pub(crate) const INSTALL_COMMAND_WINDOWS: &str = "powershell -NoProfile -ExecutionPolicy Bypass -Command \"iwr -useb https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.ps1 | iex\"";

pub(crate) const DEFAULT_SERVICE: &str = "The default one";
pub(crate) const APPLY_WITH_OFF_ON: &str =
    "The mesh is on: run `.mesh off`, then `.mesh on`, to apply connection changes.";
pub(crate) const REACH_WIDER_NETWORK: &str = "To reach sessions beyond this network, run:";
pub(crate) const FIND_WIDER_NETWORK_COMMAND: &str = ".mesh network find";

/// How long `probe_service` waits for the mesh service to answer before it cannot tell.
const PROBE_BUDGET: Duration = Duration::from_secs(2);

/// What the user answered. A blank name is no name.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetupAnswers {
    /// `mesh.display_name`.
    pub display_name: Option<String>,
    /// `mesh.person_name`.
    pub person_name: Option<String>,
    /// Which mesh service on this machine to use: `mesh.rnsd`. The default joins the
    /// `default` instance.
    pub rnsd: MeshRnsd,
    /// A mailbox server address for `mesh.propagation_nodes`; `None` leaves the list as
    /// it is.
    pub mailbox_server: Option<String>,
    /// `mesh.enabled`: join the mesh when Coyote starts.
    pub join_at_startup: bool,
    /// `mesh.brief`: what the envoy serves trusted people who ask about this session.
    pub brief: MeshBrief,
    /// Whether the user wants to reach sessions beyond this network next.
    pub reach_wider_network: bool,
}

/// What is known of the mesh service on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceSeen {
    Running,
    /// Nothing answered where it listens.
    NotRunning,
    /// Not checked, or the check could not tell.
    Unknown,
}

impl ServiceSeen {
    /// Read from the joined node's mesh service row, as `.mesh on` reads it.
    pub(crate) fn of(state: &InterfaceState) -> Self {
        match state {
            InterfaceState::Connected => Self::Running,
            InterfaceState::Connecting {
                dial_failure:
                    Some(DialFailure {
                        advice: DialAdvice::StartRnsd,
                        ..
                    }),
            } => Self::NotRunning,
            InterfaceState::Connecting { .. } | InterfaceState::Disconnected { .. } => {
                Self::Unknown
            }
        }
    }
}

/// Dials where the node would reach the mesh service `rnsd` names, and hangs up.
pub(crate) async fn probe_service(rnsd: &MeshRnsd) -> ServiceSeen {
    let dialed = match rnsd.endpoint() {
        LocalEndpoint::Tcp(addr) => tokio::time::timeout(PROBE_BUDGET, TcpStream::connect(addr))
            .await
            .ok()
            .map(|result| result.map(drop)),
        LocalEndpoint::Abstract(name) => dial_abstract(name).await,
    };
    dialed.map_or(ServiceSeen::Unknown, |result| seen_after_dial(&result))
}

/// `None` when the dial ran out of time.
#[cfg(any(target_os = "linux", target_os = "android"))]
async fn dial_abstract(name: String) -> Option<io::Result<()>> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream};

    let dial = tokio::task::spawn_blocking(move || {
        let name = name.strip_prefix('@').unwrap_or(&name);
        let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
        UnixStream::connect_addr(&addr).map(drop)
    });
    match tokio::time::timeout(PROBE_BUDGET, dial).await {
        Ok(Ok(result)) => Some(result),
        Ok(Err(join)) => Some(Err(io::Error::other(join))),
        Err(_) => None,
    }
}

/// Only Linux and Android have abstract sockets, so `LocalEndpoint::of` never yields one
/// elsewhere.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
async fn dial_abstract(_name: String) -> Option<io::Result<()>> {
    None
}

/// The split `DialFailure::of` makes: a refused or missing endpoint is a service that is
/// not running, any other failure says nothing.
fn seen_after_dial(result: &io::Result<()>) -> ServiceSeen {
    match result {
        Ok(()) => ServiceSeen::Running,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            ServiceSeen::NotRunning
        }
        Err(_) => ServiceSeen::Unknown,
    }
}

/// One setting whose effective value the plan changes; `None` is unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingChange {
    pub key: &'static str,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What is left once the block is written. Only an `Install::Offer` acts, and only once
/// the user agrees; every other step is printed for the user to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NextStep {
    /// The mesh service is missing.
    InstallService(Install),
    /// The mesh is on and the running node keeps its old connection until it rejoins.
    ApplyWithOffOn,
    /// The user wants sessions beyond this network: the command that adds public entries.
    FindWiderNetwork,
}

/// How a missing mesh service gets installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Install {
    /// The bundled relay script can install it, once the user agrees.
    Offer(Relay),
    /// The relay script does not run on this platform: the steps by hand.
    OtherPlatform,
    /// The configured mesh service is not the one the relay script sets up.
    OtherService { rnsd: MeshRnsd, platform: Platform },
}

impl Install {
    fn for_service(rnsd: &MeshRnsd, platform: Platform) -> Self {
        if !served_by_relay(rnsd) {
            return Self::OtherService {
                rnsd: rnsd.clone(),
                platform,
            };
        }
        Relay::for_platform(platform).map_or(Self::OtherPlatform, Self::Offer)
    }
}

impl NextStep {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::InstallService(Install::Offer(relay)) => service_install::offer_text(*relay),
            Self::InstallService(Install::OtherPlatform) => service_install::other_platform_text(),
            Self::InstallService(Install::OtherService { rnsd, platform }) => {
                service_install::other_service_text(&service_text(rnsd), *platform)
            }
            Self::ApplyWithOffOn => APPLY_WITH_OFF_ON.to_string(),
            Self::FindWiderNetwork => {
                format!("{REACH_WIDER_NETWORK}\n  {FIND_WIDER_NETWORK_COMMAND}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetupPlan {
    /// The new `mesh:` block for `config::mesh_block`.
    pub block: Value,
    /// The preview, in question order; empty when nothing changes.
    pub changes: Vec<SettingChange>,
    pub next_steps: Vec<NextStep>,
}

/// The plan for `answers` over `current`, the `mesh:` block as written
/// (`config::mesh_block::current`). Every key the answers do not cover is kept, and a key
/// that would only spell out its default is not added. `mesh_on` is whether this session
/// has joined; `platform` decides whether a missing mesh service can be installed here.
pub(crate) fn plan(
    current: &Value,
    answers: &SetupAnswers,
    mesh_on: bool,
    service: ServiceSeen,
    platform: Platform,
) -> Result<SetupPlan> {
    let before = effective(current)?;
    let mut block = current.as_object().cloned().unwrap_or_default();

    set_optional(&mut block, "display_name", name(&answers.display_name));
    set_optional(&mut block, "person_name", name(&answers.person_name));
    set_rnsd(&mut block, &answers.rnsd);
    if let Some(server) = &answers.mailbox_server {
        add_mailbox_server(&mut block, server);
    }
    let defaults = MeshConfig::default();
    set_unless_default(
        &mut block,
        "enabled",
        json!(answers.join_at_startup),
        json!(defaults.enabled),
    );
    set_unless_default(
        &mut block,
        "brief",
        json!(answers.brief),
        json!(defaults.brief),
    );

    let block = Value::Object(block);
    let after = effective(&block)?;
    let mut joined = after.clone();
    joined.enabled = true;
    joined.validate(true)?;

    let changes = changes(&before, &after);
    let mut next_steps = Vec::new();
    if service == ServiceSeen::NotRunning {
        next_steps.push(NextStep::InstallService(Install::for_service(
            &answers.rnsd,
            platform,
        )));
    }
    if mesh_on && !changes.is_empty() {
        next_steps.push(NextStep::ApplyWithOffOn);
    }
    if answers.reach_wider_network {
        next_steps.push(NextStep::FindWiderNetwork);
    }
    Ok(SetupPlan {
        block,
        changes,
        next_steps,
    })
}

/// What the settings form answered: the setup answers less the wider-network question,
/// plus the peer limits and where fetched files are staged.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SettingsAnswers {
    pub display_name: Option<String>,
    pub person_name: Option<String>,
    pub rnsd: MeshRnsd,
    /// A mailbox server address to add to `mesh.propagation_nodes`; `None` leaves the
    /// list as it is.
    pub mailbox_server: Option<String>,
    pub join_at_startup: bool,
    pub brief: MeshBrief,
    /// The four `mesh.peer_max_*` ceilings.
    pub limits: PeerLimitConfig,
    /// `mesh.fetch.inbox_dir`, where fetched files are staged.
    pub inbox_dir: Option<PathBuf>,
}

impl SettingsAnswers {
    /// The answers that keep `mesh` as it is.
    pub(crate) fn of(mesh: &MeshConfig) -> Self {
        Self {
            display_name: mesh.display_name.clone(),
            person_name: mesh.person_name.clone(),
            rnsd: mesh.rnsd.clone(),
            mailbox_server: None,
            join_at_startup: mesh.enabled,
            brief: mesh.brief,
            limits: PeerLimitConfig::from(mesh),
            inbox_dir: mesh.fetch.inbox_dir.clone(),
        }
    }
}

/// The new `mesh:` block the settings form writes and the settings that change.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SettingsEdit {
    pub block: Value,
    /// The setup rows in question order, then the limits and `mesh.fetch.inbox_dir`.
    pub changes: Vec<SettingChange>,
}

/// The settings form's edit of `current`: [`plan`] as it runs with the mesh off and the
/// service unchecked, so it adds no next steps, then the limits and `mesh.fetch.inbox_dir`
/// in the same block. A limit or folder left at what the block loads as now is not
/// touched, so its spelling in config.yaml stays as written.
pub(crate) fn settings_edit(current: &Value, answers: &SettingsAnswers) -> Result<SettingsEdit> {
    let setup = SetupAnswers {
        display_name: answers.display_name.clone(),
        person_name: answers.person_name.clone(),
        rnsd: answers.rnsd.clone(),
        mailbox_server: answers.mailbox_server.clone(),
        join_at_startup: answers.join_at_startup,
        brief: answers.brief,
        reach_wider_network: false,
    };
    let SetupPlan {
        block, mut changes, ..
    } = plan(
        current,
        &setup,
        false,
        ServiceSeen::Unknown,
        Platform::current(),
    )?;
    let before = effective(&block)?;
    let limits = answers.limits;
    // Checked before the block holds them: a cost that is not a number has no JSON form.
    let mut joined = before.clone();
    joined.enabled = true;
    joined.peer_max_messages_per_hour = limits.messages_per_hour;
    joined.peer_max_concurrent = limits.concurrency;
    joined.peer_max_tokens_per_hour = limits.tokens_per_hour;
    joined.peer_max_cost_usd_per_hour = limits.cost_usd_per_hour;
    joined.fetch.inbox_dir = answers.inbox_dir.clone();
    joined.validate(true)?;

    let mut block = block.as_object().cloned().unwrap_or_default();
    let defaults = MeshConfig::default();
    for (key, value, now, default) in [
        (
            "peer_max_messages_per_hour",
            json!(limits.messages_per_hour),
            json!(before.peer_max_messages_per_hour),
            json!(defaults.peer_max_messages_per_hour),
        ),
        (
            "peer_max_concurrent",
            json!(limits.concurrency),
            json!(before.peer_max_concurrent),
            json!(defaults.peer_max_concurrent),
        ),
        (
            "peer_max_tokens_per_hour",
            json!(limits.tokens_per_hour),
            json!(before.peer_max_tokens_per_hour),
            json!(defaults.peer_max_tokens_per_hour),
        ),
        (
            "peer_max_cost_usd_per_hour",
            json!(limits.cost_usd_per_hour),
            json!(before.peer_max_cost_usd_per_hour),
            json!(defaults.peer_max_cost_usd_per_hour),
        ),
    ] {
        if value != now {
            set_unless_default(&mut block, key, value, default);
        }
    }
    if answers.inbox_dir != before.fetch.inbox_dir {
        set_inbox_dir(&mut block, answers.inbox_dir.as_deref())?;
    }

    let block = Value::Object(block);
    let after = effective(&block)?;
    changes.extend(limit_changes(&before, &after));
    Ok(SettingsEdit { block, changes })
}

/// Whether a changed setting needs `.mesh off`, then `.mesh on`, to take effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyEffect {
    /// Needs no `.mesh off` and `.mesh on`.
    Live,
    /// `.mesh off`, then `.mesh on`, applies it.
    Rejoin,
}

/// The effect of changing the setting `key`, a preview row's key. Neither `mesh.brief`,
/// read from the session's settings each time it is served, nor `mesh.enabled`, which
/// only matters when Coyote starts, needs a rejoin; the node copies every other key
/// when it joins.
pub(crate) fn key_effect(key: &str) -> KeyEffect {
    match key {
        "mesh.brief" | "mesh.enabled" => KeyEffect::Live,
        _ => KeyEffect::Rejoin,
    }
}

/// [`APPLY_WITH_OFF_ON`] when the mesh is on and a change waits for it to join again.
pub(crate) fn apply_note(
    mesh_on: bool,
    changes: &[(SettingChange, KeyEffect)],
) -> Option<&'static str> {
    let rejoin = changes
        .iter()
        .any(|(_, effect)| *effect == KeyEffect::Rejoin);
    (mesh_on && rejoin).then_some(APPLY_WITH_OFF_ON)
}

pub(crate) fn install_command(windows: bool) -> &'static str {
    if windows {
        INSTALL_COMMAND_WINDOWS
    } else {
        INSTALL_COMMAND_UNIX
    }
}

/// The mesh service `rnsd` names, as the wizard shows it.
pub(crate) fn service_text(rnsd: &MeshRnsd) -> String {
    let name = rnsd
        .instance
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match (name, rnsd.port) {
        (Some(name), Some(port)) => format!("{name} on port {port}"),
        (None, Some(port)) => format!("port {port}"),
        (Some(name), None) => name.to_string(),
        (None, None) => DEFAULT_SERVICE.to_string(),
    }
}

/// The settings `block` loads as; a block that is not a mapping loads as the defaults,
/// as the rewrite replaces it whole.
pub(crate) fn effective(block: &Value) -> Result<MeshConfig> {
    if !block.is_object() {
        return Ok(MeshConfig::default());
    }
    serde_json::from_value(block.clone()).context("the `mesh:` block in config.yaml is not valid")
}

fn name(answer: &Option<String>) -> Option<String> {
    answer
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn set_optional(block: &mut Map<String, Value>, key: &str, value: Option<String>) {
    match value {
        Some(value) => {
            block.insert(key.to_string(), Value::String(value));
        }
        None => {
            block.remove(key);
        }
    }
}

fn set_unless_default(block: &mut Map<String, Value>, key: &str, value: Value, default: Value) {
    if block.contains_key(key) || value != default {
        block.insert(key.to_string(), value);
    }
}

/// `mesh.rnsd` holding only what the answer sets, without the key when it sets nothing.
fn set_rnsd(block: &mut Map<String, Value>, rnsd: &MeshRnsd) {
    let mut entry = block
        .get("rnsd")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let instance = name(&rnsd.instance);
    set_optional(&mut entry, "instance", instance);
    match rnsd.port {
        Some(port) => {
            entry.insert("port".to_string(), json!(port));
        }
        None => {
            entry.remove("port");
        }
    }
    if entry.is_empty() {
        block.remove("rnsd");
    } else {
        block.insert("rnsd".to_string(), Value::Object(entry));
    }
}

/// `server` first in `mesh.propagation_nodes`, unless the list already holds it in any
/// case.
fn add_mailbox_server(block: &mut Map<String, Value>, server: &str) {
    let server = server.trim().to_ascii_lowercase();
    let mut list = match block.get("propagation_nodes") {
        Some(Value::Array(list)) => list.clone(),
        _ => Vec::new(),
    };
    let listed = list.iter().any(|entry| {
        entry
            .as_str()
            .is_some_and(|e| e.eq_ignore_ascii_case(&server))
    });
    if !listed {
        list.insert(0, Value::String(server));
    }
    block.insert("propagation_nodes".to_string(), Value::Array(list));
}

/// `mesh.fetch.inbox_dir` set to `dir`, or removed without touching the other `fetch`
/// keys; a `fetch` left with no keys is removed rather than written as `{}`.
fn set_inbox_dir(block: &mut Map<String, Value>, dir: Option<&Path>) -> Result<()> {
    let mut fetch = block.get("fetch").and_then(Value::as_object).cloned();
    match dir {
        Some(dir) => {
            let dir = serde_json::to_value(dir).context("mesh.fetch.inbox_dir is not UTF-8")?;
            fetch
                .get_or_insert_default()
                .insert("inbox_dir".to_string(), dir);
        }
        None => {
            if let Some(keys) = &mut fetch {
                keys.remove("inbox_dir");
                if keys.is_empty() {
                    block.remove("fetch");
                    return Ok(());
                }
            }
        }
    }
    if let Some(fetch) = fetch {
        block.insert("fetch".to_string(), Value::Object(fetch));
    }
    Ok(())
}

/// A previewed setting: its key and how to read it.
type PreviewRow = (&'static str, fn(&MeshConfig) -> Option<String>);

fn changes(before: &MeshConfig, after: &MeshConfig) -> Vec<SettingChange> {
    let rows: [PreviewRow; 7] = [
        ("mesh.display_name", |mesh| mesh.display_name.clone()),
        ("mesh.person_name", |mesh| mesh.person_name.clone()),
        ("mesh.rnsd.instance", |mesh| mesh.rnsd.instance.clone()),
        ("mesh.rnsd.port", |mesh| {
            mesh.rnsd.port.map(|p| p.to_string())
        }),
        ("mesh.propagation_nodes", |mesh| {
            (!mesh.propagation_nodes.is_empty()).then(|| mesh.propagation_nodes.join(", "))
        }),
        ("mesh.enabled", |mesh| Some(mesh.enabled.to_string())),
        ("mesh.brief", |mesh| Some(mesh.brief.to_string())),
    ];
    changed_rows(&rows, before, after)
}

fn limit_changes(before: &MeshConfig, after: &MeshConfig) -> Vec<SettingChange> {
    let rows: [PreviewRow; 5] = [
        ("mesh.peer_max_messages_per_hour", |mesh| {
            Some(mesh.peer_max_messages_per_hour.to_string())
        }),
        ("mesh.peer_max_concurrent", |mesh| {
            Some(mesh.peer_max_concurrent.to_string())
        }),
        ("mesh.peer_max_tokens_per_hour", |mesh| {
            Some(mesh.peer_max_tokens_per_hour.to_string())
        }),
        ("mesh.peer_max_cost_usd_per_hour", |mesh| {
            Some(mesh.peer_max_cost_usd_per_hour.to_string())
        }),
        ("mesh.fetch.inbox_dir", |mesh| {
            mesh.fetch
                .inbox_dir
                .as_ref()
                .map(|dir| dir.display().to_string())
        }),
    ];
    changed_rows(&rows, before, after)
}

fn changed_rows(
    rows: &[PreviewRow],
    before: &MeshConfig,
    after: &MeshConfig,
) -> Vec<SettingChange> {
    rows.iter()
        .filter_map(|&(key, read)| {
            let (before, after) = (read(before), read(after));
            (before != after).then_some(SettingChange { key, before, after })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_block;

    const SERVER: &str = "0123456789abcdef0123456789abcdef";

    fn answers() -> SetupAnswers {
        SetupAnswers {
            display_name: Some("Ada's laptop".to_string()),
            person_name: Some("Ada".to_string()),
            rnsd: MeshRnsd::default(),
            mailbox_server: None,
            join_at_startup: true,
            brief: MeshBrief::Auto,
            reach_wider_network: false,
        }
    }

    fn plan_for(current: &Value, answers: &SetupAnswers) -> SetupPlan {
        plan(
            current,
            answers,
            false,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap()
    }

    fn change(key: &'static str, before: Option<&str>, after: Option<&str>) -> SettingChange {
        SettingChange {
            key,
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        }
    }

    #[test]
    fn a_fresh_config_gets_only_the_answered_settings() {
        let plan = plan_for(&Value::Null, &answers());

        assert_eq!(
            plan.block,
            json!({ "display_name": "Ada's laptop", "person_name": "Ada", "enabled": true })
        );
        assert_eq!(
            plan.changes,
            [
                change("mesh.display_name", None, Some("Ada's laptop")),
                change("mesh.person_name", None, Some("Ada")),
                change("mesh.enabled", Some("false"), Some("true")),
            ]
        );
        assert!(plan.next_steps.is_empty());
    }

    #[test]
    fn keys_the_answers_do_not_cover_are_kept_in_place() {
        let current = json!({
            "announce": false,
            "display_name": "old",
            "fetch": { "max_bytes": 1024 },
            "brief": "manual",
        });
        let plan = plan_for(&current, &answers());

        assert_eq!(
            plan.block,
            json!({
                "announce": false,
                "display_name": "Ada's laptop",
                "fetch": { "max_bytes": 1024 },
                "brief": "auto",
                "person_name": "Ada",
                "enabled": true,
            })
        );
        let keys: Vec<_> = plan.block.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "announce",
                "display_name",
                "fetch",
                "brief",
                "person_name",
                "enabled"
            ]
        );
    }

    #[test]
    fn answers_matching_the_current_settings_change_nothing() {
        let current = json!({
            "display_name": "Ada's laptop",
            "person_name": "Ada",
            "enabled": true,
        });
        let plan = plan(
            &current,
            &answers(),
            true,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap();

        assert_eq!(plan.block, current);
        assert!(plan.changes.is_empty());
        assert!(plan.next_steps.is_empty(), "{:?}", plan.next_steps);
    }

    #[test]
    fn blank_names_are_removed() {
        let current = json!({ "display_name": "old", "person_name": "Old" });
        let answers = SetupAnswers {
            display_name: Some("   ".to_string()),
            person_name: None,
            ..answers()
        };
        let plan = plan_for(&current, &answers);

        assert_eq!(plan.block, json!({ "enabled": true }));
        assert_eq!(
            plan.changes[..2],
            [
                change("mesh.display_name", Some("old"), None),
                change("mesh.person_name", Some("Old"), None),
            ]
        );
    }

    #[test]
    fn names_are_trimmed() {
        let answers = SetupAnswers {
            display_name: Some("  Ada  ".to_string()),
            ..answers()
        };
        assert_eq!(
            plan_for(&Value::Null, &answers).block["display_name"],
            "Ada"
        );
    }

    #[test]
    fn the_mesh_service_answer_maps_to_mesh_rnsd() {
        let answers = SetupAnswers {
            rnsd: MeshRnsd {
                instance: Some(" lab ".to_string()),
                port: Some(37500),
            },
            ..answers()
        };
        let plan = plan_for(&json!({ "rnsd": { "port": 4242 } }), &answers);

        assert_eq!(
            plan.block["rnsd"],
            json!({ "port": 37500, "instance": "lab" })
        );
        assert!(
            plan.changes
                .contains(&change("mesh.rnsd.instance", None, Some("lab")))
        );
        assert!(
            plan.changes
                .contains(&change("mesh.rnsd.port", Some("4242"), Some("37500")))
        );
    }

    #[test]
    fn the_default_mesh_service_drops_mesh_rnsd() {
        let plan = plan_for(
            &json!({ "rnsd": { "instance": "lab", "port": 4242 } }),
            &answers(),
        );
        assert!(plan.block.get("rnsd").is_none(), "{}", plan.block);
    }

    #[test]
    fn a_mailbox_server_is_added_first_and_once() {
        let other = "fedcba9876543210fedcba9876543210";
        let answers = SetupAnswers {
            mailbox_server: Some(format!(" {} ", SERVER.to_ascii_uppercase())),
            ..answers()
        };

        let added = plan_for(&json!({ "propagation_nodes": [other] }), &answers);
        assert_eq!(added.block["propagation_nodes"], json!([SERVER, other]));
        assert!(added.changes.contains(&change(
            "mesh.propagation_nodes",
            Some(other),
            Some(&format!("{SERVER}, {other}"))
        )));

        let listed = json!({ "propagation_nodes": [other, SERVER.to_ascii_uppercase()] });
        let kept = plan_for(&listed, &answers);
        assert_eq!(kept.block["propagation_nodes"], listed["propagation_nodes"]);
    }

    #[test]
    fn no_mailbox_answer_leaves_the_list_alone() {
        let current = json!({ "propagation_nodes": [SERVER] });
        let plan = plan_for(&current, &answers());
        assert_eq!(plan.block["propagation_nodes"], json!([SERVER]));
    }

    #[test]
    fn a_mailbox_server_that_is_not_an_address_is_refused() {
        let answers = SetupAnswers {
            mailbox_server: Some("not-hex".to_string()),
            ..answers()
        };
        let err = plan(
            &Value::Null,
            &answers,
            false,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("not a mailbox server address"),
            "{err}"
        );
    }

    #[test]
    fn a_plan_a_later_join_would_refuse_is_refused_even_with_join_at_startup_off() {
        let answers = SetupAnswers {
            rnsd: MeshRnsd {
                instance: None,
                port: Some(0),
            },
            join_at_startup: false,
            ..answers()
        };
        let err = plan(
            &Value::Null,
            &answers,
            false,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), crate::config::mesh_config::RNSD_PORT_ZERO);
    }

    #[test]
    fn join_at_startup_and_the_brief_mode_are_written_when_they_differ() {
        let answers = SetupAnswers {
            join_at_startup: false,
            brief: MeshBrief::Off,
            ..answers()
        };
        let plan = plan_for(&json!({ "enabled": true }), &answers);

        assert_eq!(plan.block["enabled"], json!(false));
        assert_eq!(plan.block["brief"], json!("off"));
        assert!(
            plan.changes
                .contains(&change("mesh.enabled", Some("true"), Some("false")))
        );
        assert!(
            plan.changes
                .contains(&change("mesh.brief", Some("auto"), Some("off")))
        );
    }

    #[test]
    fn a_missing_mesh_service_is_offered_only_where_the_relay_script_sets_it_up() {
        let named = MeshRnsd {
            instance: Some("work".to_string()),
            port: None,
        };
        let on_port = MeshRnsd {
            instance: None,
            port: Some(4242),
        };
        let platforms = [
            Platform::Linux,
            Platform::MacOs,
            Platform::Windows,
            Platform::Other,
        ];
        for platform in platforms {
            let install_for = |rnsd: &MeshRnsd| {
                let answers = SetupAnswers {
                    rnsd: rnsd.clone(),
                    ..answers()
                };
                let plan = plan(
                    &Value::Null,
                    &answers,
                    false,
                    ServiceSeen::NotRunning,
                    platform,
                )
                .unwrap();
                let [NextStep::InstallService(install)] = plan.next_steps.as_slice() else {
                    panic!("{:?}", plan.next_steps);
                };
                install.clone()
            };
            let default = match platform {
                Platform::Linux => Install::Offer(Relay::Linux),
                Platform::MacOs => Install::Offer(Relay::MacOs),
                Platform::Windows => Install::Offer(Relay::Windows),
                Platform::Other => Install::OtherPlatform,
            };
            assert_eq!(install_for(&MeshRnsd::default()), default, "{platform:?}");
            for rnsd in [&named, &on_port] {
                assert_eq!(
                    install_for(rnsd),
                    Install::OtherService {
                        rnsd: rnsd.clone(),
                        platform
                    },
                    "{platform:?}"
                );
            }
        }
        for service in [ServiceSeen::Running, ServiceSeen::Unknown] {
            let plan = plan(&Value::Null, &answers(), false, service, Platform::Linux).unwrap();
            assert!(plan.next_steps.is_empty(), "{service:?}");
        }
    }

    #[test]
    fn each_install_kind_prints_its_own_text() {
        let work = MeshRnsd {
            instance: Some("work".to_string()),
            port: None,
        };
        for (install, text) in [
            (
                Install::Offer(Relay::MacOs),
                service_install::offer_text(Relay::MacOs),
            ),
            (
                Install::OtherPlatform,
                service_install::other_platform_text(),
            ),
            (
                Install::OtherService {
                    rnsd: work,
                    platform: Platform::Windows,
                },
                service_install::other_service_text("work", Platform::Windows),
            ),
        ] {
            assert_eq!(NextStep::InstallService(install).text(), text);
        }
    }

    #[test]
    fn the_mesh_service_is_named_by_its_name_and_port() {
        let rnsd = |instance: Option<&str>, port: Option<u16>| MeshRnsd {
            instance: instance.map(str::to_string),
            port,
        };
        for (instance, port, shown) in [
            (None, Some(4242), "port 4242"),
            (Some("work"), Some(4242), "work on port 4242"),
            (Some("work"), None, "work"),
            (None, None, DEFAULT_SERVICE),
            (Some(" "), None, DEFAULT_SERVICE),
        ] {
            let text = service_text(&rnsd(instance, port));
            assert_eq!(text, shown);
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }

    #[test]
    fn the_install_commands_are_the_readme_one_liners() {
        let readme = include_str!("../../README.md");
        for command in [INSTALL_COMMAND_UNIX, INSTALL_COMMAND_WINDOWS] {
            assert!(readme.contains(&format!("`{command}`")), "{command}");
        }
    }

    #[test]
    fn a_change_while_the_mesh_is_on_says_how_to_apply_it() {
        let plan = plan(
            &Value::Null,
            &answers(),
            true,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap();
        assert_eq!(plan.next_steps, [NextStep::ApplyWithOffOn]);
        assert_eq!(plan.next_steps[0].text(), APPLY_WITH_OFF_ON);
    }

    #[test]
    fn reaching_the_wider_network_names_the_command_that_finds_public_entries() {
        let answers = SetupAnswers {
            reach_wider_network: true,
            ..answers()
        };
        let plan = plan(
            &Value::Null,
            &answers,
            true,
            ServiceSeen::NotRunning,
            Platform::Linux,
        )
        .unwrap();
        assert_eq!(
            plan.next_steps,
            [
                NextStep::InstallService(Install::Offer(Relay::Linux)),
                NextStep::ApplyWithOffOn,
                NextStep::FindWiderNetwork,
            ]
        );
        assert_eq!(
            plan.next_steps[2].text(),
            "To reach sessions beyond this network, run:\n  .mesh network find"
        );
    }

    #[test]
    fn the_service_is_read_from_the_mesh_service_row() {
        let failure = |advice| InterfaceState::Connecting {
            dial_failure: Some(DialFailure {
                reason: "nothing is listening at 127.0.0.1:37428".to_string(),
                advice,
            }),
        };
        assert_eq!(
            ServiceSeen::of(&InterfaceState::Connected),
            ServiceSeen::Running
        );
        assert_eq!(
            ServiceSeen::of(&failure(DialAdvice::StartRnsd)),
            ServiceSeen::NotRunning
        );
        assert_eq!(
            ServiceSeen::of(&failure(DialAdvice::Redialing)),
            ServiceSeen::Unknown
        );
        assert_eq!(
            ServiceSeen::of(&InterfaceState::Connecting { dial_failure: None }),
            ServiceSeen::Unknown
        );
        assert_eq!(
            ServiceSeen::of(&InterfaceState::Disconnected {
                reason: "x".to_string()
            }),
            ServiceSeen::Unknown
        );
    }

    #[test]
    fn a_block_that_is_not_a_mapping_is_replaced_by_the_answers() {
        let plan = plan_for(&json!(false), &answers());
        assert_eq!(
            plan.block,
            json!({ "display_name": "Ada's laptop", "person_name": "Ada", "enabled": true })
        );
    }

    #[test]
    fn a_current_block_that_does_not_load_is_refused() {
        let err = plan(
            &json!({ "enabled": "maybe" }),
            &answers(),
            false,
            ServiceSeen::Running,
            Platform::Linux,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the `mesh:` block in config.yaml is not valid"
        );
    }

    #[test]
    fn the_plan_block_writes_back_through_mesh_block() {
        let src =
            "save: true\nmesh:\n  # keep me\n  announce: false\n  display_name: old\nmodel: a\n";
        let current = mesh_block::current(src).unwrap();
        let plan = plan_for(&current, &answers());

        let edited = mesh_block::rewrite(src, &plan.block).unwrap();

        assert_eq!(
            edited,
            "save: true\nmesh:\n  # keep me\n  announce: false\n  display_name: Ada's laptop\n  person_name: Ada\n  enabled: true\nmodel: a\n"
        );
    }

    #[test]
    fn every_user_facing_string_uses_the_glossary() {
        let steps = [
            NextStep::InstallService(Install::Offer(Relay::Linux)),
            NextStep::ApplyWithOffOn,
            NextStep::FindWiderNetwork,
        ];
        for text in steps.iter().map(NextStep::text) {
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }

    fn settings() -> SettingsAnswers {
        SettingsAnswers {
            display_name: Some("Ada's laptop".to_string()),
            person_name: Some("Ada".to_string()),
            join_at_startup: true,
            ..SettingsAnswers::of(&MeshConfig::default())
        }
    }

    #[test]
    fn the_settings_edit_writes_the_limits_and_inbox_dir_after_the_setup_rows() {
        let current = json!({ "display_name": "old", "fetch": { "max_bytes": 1024 } });
        let answers = SettingsAnswers {
            limits: PeerLimitConfig {
                messages_per_hour: 7,
                concurrency: 3,
                tokens_per_hour: 9000,
                cost_usd_per_hour: 2.5,
            },
            inbox_dir: Some(PathBuf::from("/srv/inbox")),
            ..settings()
        };
        let defaults = MeshConfig::default();

        let edit = settings_edit(&current, &answers).unwrap();

        assert_eq!(
            edit.block,
            json!({
                "display_name": "Ada's laptop",
                "fetch": { "max_bytes": 1024, "inbox_dir": "/srv/inbox" },
                "person_name": "Ada",
                "enabled": true,
                "peer_max_messages_per_hour": 7,
                "peer_max_concurrent": 3,
                "peer_max_tokens_per_hour": 9000,
                "peer_max_cost_usd_per_hour": 2.5,
            })
        );
        let messages = defaults.peer_max_messages_per_hour.to_string();
        let concurrent = defaults.peer_max_concurrent.to_string();
        let tokens = defaults.peer_max_tokens_per_hour.to_string();
        let cost = defaults.peer_max_cost_usd_per_hour.to_string();
        assert_eq!(
            edit.changes,
            [
                change("mesh.display_name", Some("old"), Some("Ada's laptop")),
                change("mesh.person_name", None, Some("Ada")),
                change("mesh.enabled", Some("false"), Some("true")),
                change(
                    "mesh.peer_max_messages_per_hour",
                    Some(&messages),
                    Some("7")
                ),
                change("mesh.peer_max_concurrent", Some(&concurrent), Some("3")),
                change("mesh.peer_max_tokens_per_hour", Some(&tokens), Some("9000")),
                change("mesh.peer_max_cost_usd_per_hour", Some(&cost), Some("2.5")),
                change("mesh.fetch.inbox_dir", None, Some("/srv/inbox")),
            ]
        );
    }

    #[test]
    fn limits_left_as_they_are_add_no_keys_and_a_written_default_stays() {
        let edit = settings_edit(&Value::Null, &settings()).unwrap();
        assert_eq!(
            edit.block,
            json!({ "display_name": "Ada's laptop", "person_name": "Ada", "enabled": true })
        );

        let defaults = MeshConfig::default();
        let current = json!({ "peer_max_concurrent": 9 });
        let answers = SettingsAnswers {
            limits: PeerLimitConfig::from(&defaults),
            ..settings()
        };
        let edit = settings_edit(&current, &answers).unwrap();
        assert_eq!(
            edit.block["peer_max_concurrent"],
            json!(defaults.peer_max_concurrent)
        );
        assert!(edit.block.get("peer_max_messages_per_hour").is_none());
    }

    #[test]
    fn an_unset_inbox_dir_removes_only_that_key() {
        let current = json!({ "fetch": { "max_bytes": 1024, "inbox_dir": "/srv/inbox" } });
        let edit = settings_edit(&current, &settings()).unwrap();
        assert_eq!(edit.block["fetch"], json!({ "max_bytes": 1024 }));
        assert!(
            edit.changes
                .contains(&change("mesh.fetch.inbox_dir", Some("/srv/inbox"), None))
        );
    }

    #[test]
    fn unsetting_the_only_fetch_key_removes_fetch_and_other_fetch_keys_stay() {
        let current = json!({ "display_name": "old", "fetch": { "inbox_dir": "/srv/inbox" } });
        let edit = settings_edit(&current, &settings()).unwrap();
        assert!(edit.block.get("fetch").is_none(), "{}", edit.block);
        assert!(
            edit.changes
                .contains(&change("mesh.fetch.inbox_dir", Some("/srv/inbox"), None))
        );

        let current = json!({ "fetch": { "inbox_dir": "/srv/inbox", "max_bytes": 1024 } });
        let edit = settings_edit(&current, &settings()).unwrap();
        assert_eq!(edit.block["fetch"], json!({ "max_bytes": 1024 }));
    }

    #[test]
    fn a_cost_out_of_range_or_a_relative_inbox_dir_is_refused() {
        for (cost, shown) in [(-1.0, "-1"), (f64::NAN, "NaN")] {
            let mut answers = settings();
            answers.limits.cost_usd_per_hour = cost;
            let err = settings_edit(&Value::Null, &answers).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "mesh.peer_max_cost_usd_per_hour is {shown}, which is out of range; use 0 (no ceiling) or a positive amount"
                )
            );
        }
        let answers = SettingsAnswers {
            inbox_dir: Some(PathBuf::from("inbox")),
            ..settings()
        };
        let err = settings_edit(&Value::Null, &answers).unwrap_err();
        assert_eq!(
            err.to_string(),
            "mesh.fetch.inbox_dir is 'inbox', which is not absolute; use an absolute path"
        );
    }

    #[test]
    fn every_previewed_key_has_a_chosen_effect() {
        let expected = [
            ("mesh.display_name", KeyEffect::Rejoin),
            ("mesh.person_name", KeyEffect::Rejoin),
            ("mesh.rnsd.instance", KeyEffect::Rejoin),
            ("mesh.rnsd.port", KeyEffect::Rejoin),
            ("mesh.propagation_nodes", KeyEffect::Rejoin),
            ("mesh.enabled", KeyEffect::Live),
            ("mesh.brief", KeyEffect::Live),
            ("mesh.peer_max_messages_per_hour", KeyEffect::Rejoin),
            ("mesh.peer_max_concurrent", KeyEffect::Rejoin),
            ("mesh.peer_max_tokens_per_hour", KeyEffect::Rejoin),
            ("mesh.peer_max_cost_usd_per_hour", KeyEffect::Rejoin),
            ("mesh.fetch.inbox_dir", KeyEffect::Rejoin),
        ];
        let before = MeshConfig::default();
        let mut after = before.clone();
        after.display_name = Some("node".to_string());
        after.person_name = Some("Ada".to_string());
        after.rnsd.instance = Some("other".to_string());
        after.rnsd.port = Some(4243);
        after.propagation_nodes = vec![SERVER.to_string()];
        after.enabled = !before.enabled;
        after.brief = MeshBrief::Off;
        after.peer_max_messages_per_hour = before.peer_max_messages_per_hour + 1;
        after.peer_max_concurrent = before.peer_max_concurrent + 1;
        after.peer_max_tokens_per_hour = before.peer_max_tokens_per_hour + 1;
        after.peer_max_cost_usd_per_hour = before.peer_max_cost_usd_per_hour + 1.0;
        after.fetch.inbox_dir = Some(PathBuf::from("/srv/inbox"));

        let produced: Vec<&str> = changes(&before, &after)
            .into_iter()
            .chain(limit_changes(&before, &after))
            .map(|change| change.key)
            .collect();

        assert_eq!(produced.len(), 12, "{produced:?}");
        let produced: std::collections::BTreeSet<&str> = produced.into_iter().collect();
        let listed: std::collections::BTreeSet<&str> =
            expected.iter().map(|(key, _)| *key).collect();
        assert_eq!(produced, listed);
        for (key, effect) in expected {
            assert_eq!(key_effect(key), effect, "{key}");
        }
    }

    #[test]
    fn the_apply_note_is_for_a_change_that_waits_while_the_mesh_is_on() {
        let live = (
            change("mesh.brief", Some("auto"), Some("off")),
            KeyEffect::Live,
        );
        let rejoin = (
            change("mesh.display_name", None, Some("Ada")),
            KeyEffect::Rejoin,
        );
        assert_eq!(
            apply_note(true, &[live.clone(), rejoin.clone()]),
            Some(APPLY_WITH_OFF_ON)
        );
        assert_eq!(apply_note(true, &[live]), None);
        assert_eq!(apply_note(false, &[rejoin]), None);
        assert_eq!(apply_note(true, &[]), None);
    }

    fn on_port(port: u16) -> MeshRnsd {
        MeshRnsd {
            instance: None,
            port: Some(port),
        }
    }

    #[tokio::test]
    async fn a_listening_port_is_a_running_service() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(probe_service(&on_port(port)).await, ServiceSeen::Running);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_port_is_a_service_that_is_not_running() {
        let port = crate::mesh::test_support::closed_port().await;
        assert_eq!(probe_service(&on_port(port)).await, ServiceSeen::NotRunning);
    }

    #[test]
    fn a_dial_reads_as_the_node_reads_its_dial_failure() {
        use io::ErrorKind;
        assert_eq!(seen_after_dial(&Ok(())), ServiceSeen::Running);
        for (kind, seen) in [
            (ErrorKind::ConnectionRefused, ServiceSeen::NotRunning),
            (ErrorKind::NotFound, ServiceSeen::NotRunning),
            (ErrorKind::TimedOut, ServiceSeen::Unknown),
            (ErrorKind::PermissionDenied, ServiceSeen::Unknown),
            (ErrorKind::ConnectionReset, ServiceSeen::Unknown),
        ] {
            assert_eq!(
                seen_after_dial(&Err(io::Error::from(kind))),
                seen,
                "{kind:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_named_instance_is_dialed_at_its_abstract_socket() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        let instance = format!("coyote-setup-probe-{}", std::process::id());
        let rnsd = MeshRnsd {
            instance: Some(instance.clone()),
            port: None,
        };
        let addr = SocketAddr::from_abstract_name(format!("rns/{instance}").as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();

        assert_eq!(probe_service(&rnsd).await, ServiceSeen::Running);
        drop(listener);
        assert_eq!(probe_service(&rnsd).await, ServiceSeen::NotRunning);
    }
}
