//! The plan behind `.mesh setup`: the user's answers merged into the `mesh:` block of
//! config.yaml, the settings that change, and the steps left to the user. Asks nothing,
//! prints nothing and writes nothing; `config::mesh_block::apply` writes the block.

use crate::config::mesh_config::{MeshBrief, MeshConfig, MeshRnsd};
use crate::mesh::{DialAdvice, DialFailure, InterfaceState};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

/// Installs the mesh service on Linux and macOS and keeps it running, as the README
/// gives it.
pub(crate) const INSTALL_COMMAND_UNIX: &str = "curl -fsSL https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.sh | bash";
/// The Windows twin of [`INSTALL_COMMAND_UNIX`].
pub(crate) const INSTALL_COMMAND_WINDOWS: &str = "powershell -NoProfile -ExecutionPolicy Bypass -Command \"iwr -useb https://raw.githubusercontent.com/Dark-Alex-17/coyote/refs/heads/main/scripts/mesh-relay.ps1 | iex\"";

pub(crate) const SERVICE_NOT_RUNNING: &str = "The mesh service (`rnsd`) is not running on this machine. This one command installs it and keeps it running:";
pub(crate) const APPLY_WITH_OFF_ON: &str =
    "The mesh is on: run `.mesh off`, then `.mesh on`, to apply connection changes.";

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

/// One setting whose effective value the plan changes; `None` is unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingChange {
    pub key: &'static str,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What is left to the user once the block is written. Never run for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NextStep {
    /// The mesh service is missing: the one command that installs it.
    InstallService { command: &'static str },
    /// The mesh is on and the running node keeps its old connection until it rejoins.
    ApplyWithOffOn,
    /// Continues in the public-node flow, which the caller runs or words; it has no text
    /// here.
    FindWiderNetwork,
}

impl NextStep {
    /// The step as one message, `None` when the step carries no wording of its own.
    pub(crate) fn text(&self) -> Option<String> {
        match self {
            Self::InstallService { command } => Some(format!("{SERVICE_NOT_RUNNING}\n  {command}")),
            Self::ApplyWithOffOn => Some(APPLY_WITH_OFF_ON.to_string()),
            Self::FindWiderNetwork => None,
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
/// has joined; `windows` picks the install command.
pub(crate) fn plan(
    current: &Value,
    answers: &SetupAnswers,
    mesh_on: bool,
    service: ServiceSeen,
    windows: bool,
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
        next_steps.push(NextStep::InstallService {
            command: install_command(windows),
        });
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

pub(crate) fn install_command(windows: bool) -> &'static str {
    if windows {
        INSTALL_COMMAND_WINDOWS
    } else {
        INSTALL_COMMAND_UNIX
    }
}

/// The settings `block` loads as; a block that is not a mapping loads as the defaults,
/// as the rewrite replaces it whole.
fn effective(block: &Value) -> Result<MeshConfig> {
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
    rows.into_iter()
        .filter_map(|(key, read)| {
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
        plan(current, answers, false, ServiceSeen::Running, false).unwrap()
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
        let plan = plan(&current, &answers(), true, ServiceSeen::Running, false).unwrap();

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
        let err = plan(&Value::Null, &answers, false, ServiceSeen::Running, false).unwrap_err();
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
        let err = plan(&Value::Null, &answers, false, ServiceSeen::Running, false).unwrap_err();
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
    fn a_missing_mesh_service_yields_the_install_command_for_the_platform() {
        for (windows, command) in [
            (false, INSTALL_COMMAND_UNIX),
            (true, INSTALL_COMMAND_WINDOWS),
        ] {
            let plan = plan(
                &Value::Null,
                &answers(),
                false,
                ServiceSeen::NotRunning,
                windows,
            )
            .unwrap();
            assert_eq!(plan.next_steps, [NextStep::InstallService { command }]);
            assert_eq!(
                plan.next_steps[0].text(),
                Some(format!("{SERVICE_NOT_RUNNING}\n  {command}"))
            );
        }
        for service in [ServiceSeen::Running, ServiceSeen::Unknown] {
            let plan = plan(&Value::Null, &answers(), false, service, false).unwrap();
            assert!(plan.next_steps.is_empty(), "{service:?}");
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
        let plan = plan(&Value::Null, &answers(), true, ServiceSeen::Running, false).unwrap();
        assert_eq!(plan.next_steps, [NextStep::ApplyWithOffOn]);
        assert_eq!(
            plan.next_steps[0].text().as_deref(),
            Some(APPLY_WITH_OFF_ON)
        );
    }

    #[test]
    fn reaching_the_wider_network_is_a_step_without_text() {
        let answers = SetupAnswers {
            reach_wider_network: true,
            ..answers()
        };
        let plan = plan(&Value::Null, &answers, true, ServiceSeen::NotRunning, false).unwrap();
        assert_eq!(
            plan.next_steps,
            [
                NextStep::InstallService {
                    command: INSTALL_COMMAND_UNIX
                },
                NextStep::ApplyWithOffOn,
                NextStep::FindWiderNetwork,
            ]
        );
        assert_eq!(plan.next_steps[2].text(), None);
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
            false,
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
            NextStep::InstallService {
                command: INSTALL_COMMAND_UNIX,
            },
            NextStep::ApplyWithOffOn,
        ];
        for text in steps.iter().filter_map(NextStep::text) {
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }
}
