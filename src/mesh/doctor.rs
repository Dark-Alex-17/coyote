//! The local half of a mesh health check: what this session can tell about its own mesh
//! from the state it already holds. Nothing here makes a call or sends anything to anyone;
//! `local_facts` copies the runtime's cached state and `diagnose` judges it, so every rule
//! is tested from literal facts.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "the doctor verb is the first caller")
)]

use std::time::SystemTime;

use crate::mesh::idle::plural;
use crate::mesh::lan_count::{LanReading, RnsdReading};
use crate::mesh::node::{DialAdvice, DialFailure, InterfaceState, InterfaceStatus, MeshRuntime};

/// How one check came out. A renderer picks its mark from this, so it is a closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckStatus {
    /// Nothing to do.
    Ok,
    /// Worth a look, but the mesh may still work: it can be a moment from fixing itself,
    /// or a normal state such as working alone.
    Warn,
    /// The mesh cannot work this way until the user acts.
    Fail,
}

/// One finding. `next_step` is `None` on every `Ok` and `Some` on every `Fail`, so a
/// failure always says what to do; a `Warn` carries one when there is something to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub status: CheckStatus,
    pub what: &'static str,
    pub detail: String,
    pub next_step: Option<&'static str>,
}

/// The checks in the order they ran. When the mesh is not running, the first is the only
/// one: nothing after it can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DoctorReport {
    pub checks: Vec<Check>,
}

/// Everything `diagnose` judges, copied out of the session so the rules never touch a
/// runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalFacts {
    /// `mesh.enabled`, which tells "off" apart from "meant to start but did not".
    pub enabled_in_config: bool,
    /// `None` when this session has no mesh runtime.
    pub node: Option<NodeFacts>,
}

/// What a running node holds about its own connections and what it has seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeFacts {
    pub interfaces: Vec<InterfaceStatus>,
    /// The latest reading that reached the local rnsd; `None` before any has.
    pub service_reading: Option<RnsdReading>,
    /// Other sessions in the peer table, this session's own row left out.
    pub sessions_seen: usize,
    pub mailbox: MailboxFacts,
}

/// The mailbox servers the owner chose in `mesh.propagation_nodes` and the ones seen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MailboxFacts {
    pub configured: usize,
    /// The chosen ones the table does not hold, or holds only aged out.
    pub configured_missing: usize,
    /// Every one on file that has not aged out, chosen or not.
    pub seen_current: usize,
}

/// The facts `diagnose` reads, taken now from `runtime`'s cached state. It makes no call:
/// the rnsd reading is the last one a read already made.
pub(crate) fn local_facts(runtime: Option<&MeshRuntime>, enabled_in_config: bool) -> LocalFacts {
    let now = SystemTime::now();
    LocalFacts {
        enabled_in_config,
        node: runtime.map(|runtime| node_facts(runtime, now)),
    }
}

fn node_facts(runtime: &MeshRuntime, now: SystemTime) -> NodeFacts {
    let table = runtime.propagation_nodes();
    let configured = runtime.configured_propagation_nodes();
    NodeFacts {
        interfaces: runtime.interface_states(),
        service_reading: runtime.rnsd_reading_seen(),
        sessions_seen: runtime.listed_peers().len(),
        mailbox: MailboxFacts {
            configured: configured.hashes().len(),
            configured_missing: configured.missing(&table, now).len(),
            seen_current: table
                .snapshot()
                .iter()
                .filter(|record| !record.is_expired(now))
                .count(),
        },
    }
}

pub(crate) fn diagnose(facts: &LocalFacts) -> DoctorReport {
    let Some(node) = &facts.node else {
        return DoctorReport {
            checks: vec![mesh_off(facts.enabled_in_config)],
        };
    };
    DoctorReport {
        checks: vec![
            ok("mesh on", "the mesh is on in this session".to_string()),
            connection(&node.interfaces),
            service_report(node.service_reading),
            sessions_seen(node.sessions_seen),
            mailbox(node.mailbox),
        ],
    }
}

fn ok(what: &'static str, detail: String) -> Check {
    Check {
        status: CheckStatus::Ok,
        what,
        detail,
        next_step: None,
    }
}

fn mesh_off(enabled_in_config: bool) -> Check {
    let (detail, next_step) = if enabled_in_config {
        (
            "the mesh is set to start but is not running in this session",
            "run `.mesh on`",
        )
    } else {
        (
            "the mesh is off",
            "join with `.mesh on`, or set `mesh.enabled`",
        )
    };
    Check {
        status: CheckStatus::Fail,
        what: "mesh on",
        detail: detail.to_string(),
        next_step: Some(next_step),
    }
}

const CONNECTION: &str = "connection to the mesh service";

fn connection(interfaces: &[InterfaceStatus]) -> Check {
    if interfaces
        .iter()
        .any(|status| status.state == InterfaceState::Connected)
    {
        return ok(CONNECTION, "connected to the mesh service".to_string());
    }
    let not_running = |status: &InterfaceStatus| {
        matches!(
            status.state,
            InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    advice: DialAdvice::StartRnsd,
                    ..
                })
            }
        )
    };
    let (status, detail, next_step) = if interfaces.is_empty() {
        (
            CheckStatus::Fail,
            "this session has no connection to the mesh service",
            "turn the mesh off and on again with `.mesh off` and `.mesh on`",
        )
    } else if interfaces.iter().any(not_running) {
        (
            CheckStatus::Fail,
            "the mesh service isn't running on this machine",
            "start the mesh service",
        )
    } else {
        (
            CheckStatus::Warn,
            "reconnecting to the mesh service",
            "wait a moment and check again",
        )
    };
    Check {
        status,
        what: CONNECTION,
        detail: detail.to_string(),
        next_step: Some(next_step),
    }
}

const SERVICE_REPORT: &str = "what the mesh service last reported";

fn service_report(reading: Option<RnsdReading>) -> Check {
    let Some(reading) = reading else {
        return Check {
            status: CheckStatus::Warn,
            what: SERVICE_REPORT,
            detail: "the mesh service has not reported yet".to_string(),
            next_step: None,
        };
    };
    if reading.lan == Some(LanReading::Unknown) && !reading.relay_online {
        return Check {
            status: CheckStatus::Warn,
            what: SERVICE_REPORT,
            detail: "the mesh service could not count the machines on this network, and no relay is connected"
                .to_string(),
            next_step: None,
        };
    }
    let network = match reading.lan {
        Some(LanReading::Count(hosts)) => format!(
            "{hosts} other {} on this network",
            if hosts == 1 { "machine" } else { "machines" }
        ),
        Some(LanReading::Unknown) => {
            "the machines on this network could not be counted".to_string()
        }
        None => "not looking for machines on this network".to_string(),
    };
    let relay = if reading.relay_online {
        ", and a relay is connected"
    } else {
        ""
    };
    ok(SERVICE_REPORT, format!("{network}{relay}"))
}

const SESSIONS: &str = "sessions seen";

fn sessions_seen(count: usize) -> Check {
    if count > 0 {
        return ok(
            SESSIONS,
            format!("{} seen", plural(count, "session", "sessions")),
        );
    }
    Check {
        status: CheckStatus::Warn,
        what: SESSIONS,
        detail: "no other session seen yet; working alone is fine".to_string(),
        next_step: Some("check that the other session is on the same network and has the mesh on"),
    }
}

const MAILBOX: &str = "mailbox server";

fn mailbox(facts: MailboxFacts) -> Check {
    let MailboxFacts {
        configured,
        configured_missing: missing,
        seen_current,
    } = facts;
    if configured > 0 && missing == 0 {
        let detail = if configured == 1 {
            "the chosen mailbox server is seen".to_string()
        } else {
            format!("all {configured} chosen mailbox servers are seen")
        };
        return ok(MAILBOX, detail);
    }
    if configured > 0 {
        let detail = if configured == 1 {
            "the chosen mailbox server has not been seen yet".to_string()
        } else {
            format!("{missing} of {configured} chosen mailbox servers not seen yet")
        };
        return Check {
            status: CheckStatus::Warn,
            what: MAILBOX,
            detail,
            next_step: Some("check the addresses in `mesh.propagation_nodes`"),
        };
    }
    if seen_current > 0 {
        return ok(
            MAILBOX,
            format!(
                "{} seen",
                plural(seen_current, "mailbox server", "mailbox servers")
            ),
        );
    }
    Check {
        status: CheckStatus::Warn,
        what: MAILBOX,
        detail: "no mailbox server seen; messages to people who are offline can't be held for them"
            .to_string(),
        next_step: Some("add one to `mesh.propagation_nodes`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::vocabulary::retired_terms;

    fn interface(state: InterfaceState) -> InterfaceStatus {
        InterfaceStatus {
            label: "local".to_string(),
            endpoint: "127.0.0.1:37428".to_string(),
            state,
        }
    }

    fn connecting(advice: Option<DialAdvice>) -> InterfaceState {
        InterfaceState::Connecting {
            dial_failure: advice.map(|advice| DialFailure {
                reason: "nothing answered at 127.0.0.1:37428".to_string(),
                advice,
            }),
        }
    }

    fn lost() -> InterfaceState {
        InterfaceState::Disconnected {
            reason: "the connection closed".to_string(),
        }
    }

    fn reading(lan: Option<LanReading>, relay_online: bool) -> Option<RnsdReading> {
        Some(RnsdReading { lan, relay_online })
    }

    fn mailbox_facts(configured: usize, missing: usize, seen_current: usize) -> MailboxFacts {
        MailboxFacts {
            configured,
            configured_missing: missing,
            seen_current,
        }
    }

    fn healthy() -> NodeFacts {
        NodeFacts {
            interfaces: vec![interface(InterfaceState::Connected)],
            service_reading: reading(Some(LanReading::Count(2)), false),
            sessions_seen: 1,
            mailbox: mailbox_facts(1, 0, 1),
        }
    }

    fn running(node: NodeFacts) -> LocalFacts {
        LocalFacts {
            enabled_in_config: true,
            node: Some(node),
        }
    }

    fn check(node: NodeFacts, what: &str) -> Check {
        diagnose(&running(node))
            .checks
            .into_iter()
            .find(|check| check.what == what)
            .unwrap_or_else(|| panic!("no {what} check"))
    }

    fn connection_with(states: Vec<InterfaceState>) -> Check {
        check(
            NodeFacts {
                interfaces: states.into_iter().map(interface).collect(),
                ..healthy()
            },
            CONNECTION,
        )
    }

    fn report_with(service_reading: Option<RnsdReading>) -> Check {
        check(
            NodeFacts {
                service_reading,
                ..healthy()
            },
            SERVICE_REPORT,
        )
    }

    fn sessions_with(sessions_seen: usize) -> Check {
        check(
            NodeFacts {
                sessions_seen,
                ..healthy()
            },
            SESSIONS,
        )
    }

    fn mailbox_with(mailbox: MailboxFacts) -> Check {
        check(
            NodeFacts {
                mailbox,
                ..healthy()
            },
            MAILBOX,
        )
    }

    /// Every fact shape the rules tell apart, so the invariants and the glossary test see
    /// each sentence `diagnose` can build.
    fn every_shape() -> Vec<LocalFacts> {
        let mut facts = vec![
            LocalFacts {
                enabled_in_config: false,
                node: None,
            },
            LocalFacts {
                enabled_in_config: true,
                node: None,
            },
        ];
        let interfaces = [
            vec![],
            vec![InterfaceState::Connected],
            vec![connecting(Some(DialAdvice::StartRnsd))],
            vec![connecting(Some(DialAdvice::Redialing))],
            vec![connecting(None)],
            vec![lost()],
        ];
        let readings = [
            None,
            reading(None, false),
            reading(None, true),
            reading(Some(LanReading::Unknown), false),
            reading(Some(LanReading::Unknown), true),
            reading(Some(LanReading::Count(0)), false),
            reading(Some(LanReading::Count(1)), true),
            reading(Some(LanReading::Count(3)), false),
        ];
        let mailboxes = [
            mailbox_facts(0, 0, 0),
            mailbox_facts(0, 0, 1),
            mailbox_facts(0, 0, 2),
            mailbox_facts(1, 0, 1),
            mailbox_facts(1, 1, 0),
            mailbox_facts(2, 0, 2),
            mailbox_facts(2, 1, 1),
        ];
        for states in interfaces {
            facts.push(running(NodeFacts {
                interfaces: states.into_iter().map(interface).collect(),
                ..healthy()
            }));
        }
        for service_reading in readings {
            facts.push(running(NodeFacts {
                service_reading,
                ..healthy()
            }));
        }
        for sessions_seen in [0, 1, 4] {
            facts.push(running(NodeFacts {
                sessions_seen,
                ..healthy()
            }));
        }
        for mailbox in mailboxes {
            facts.push(running(NodeFacts {
                mailbox,
                ..healthy()
            }));
        }
        facts
    }

    #[test]
    fn a_mesh_that_is_off_stops_the_report_at_the_first_check() {
        for (enabled_in_config, detail, next_step) in [
            (
                false,
                "the mesh is off",
                "join with `.mesh on`, or set `mesh.enabled`",
            ),
            (
                true,
                "the mesh is set to start but is not running in this session",
                "run `.mesh on`",
            ),
        ] {
            let report = diagnose(&LocalFacts {
                enabled_in_config,
                node: None,
            });
            assert_eq!(
                report.checks,
                vec![Check {
                    status: CheckStatus::Fail,
                    what: "mesh on",
                    detail: detail.to_string(),
                    next_step: Some(next_step),
                }]
            );
        }
    }

    #[test]
    fn a_running_mesh_runs_every_check_in_order() {
        let report = diagnose(&running(healthy()));
        let whats: Vec<_> = report.checks.iter().map(|check| check.what).collect();
        assert_eq!(
            whats,
            ["mesh on", CONNECTION, SERVICE_REPORT, SESSIONS, MAILBOX]
        );
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.status == CheckStatus::Ok),
            "{report:?}"
        );
    }

    #[test]
    fn any_connected_interface_is_a_working_connection() {
        let check = connection_with(vec![
            connecting(Some(DialAdvice::StartRnsd)),
            InterfaceState::Connected,
        ]);
        assert_eq!(check.status, CheckStatus::Ok);
        assert_eq!(check.detail, "connected to the mesh service");
    }

    #[test]
    fn nothing_answering_the_dial_means_the_mesh_service_is_not_running() {
        let check = connection_with(vec![connecting(Some(DialAdvice::StartRnsd)), lost()]);
        assert_eq!(check.status, CheckStatus::Fail);
        assert_eq!(
            check.detail,
            "the mesh service isn't running on this machine"
        );
        assert_eq!(check.next_step, Some("start the mesh service"));
    }

    #[test]
    fn a_connection_being_redialed_is_a_warning() {
        for state in [
            connecting(Some(DialAdvice::Redialing)),
            connecting(None),
            lost(),
        ] {
            let check = connection_with(vec![state]);
            assert_eq!(check.status, CheckStatus::Warn);
            assert_eq!(check.detail, "reconnecting to the mesh service");
            assert!(check.next_step.is_some());
        }
    }

    #[test]
    fn no_connection_at_all_fails() {
        let check = connection_with(Vec::new());
        assert_eq!(check.status, CheckStatus::Fail);
    }

    #[test]
    fn a_mesh_service_that_has_not_reported_is_a_warning_with_nothing_to_do() {
        let check = report_with(None);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(check.detail, "the mesh service has not reported yet");
        assert_eq!(check.next_step, None);
    }

    #[test]
    fn a_report_counts_the_other_machines_on_this_network() {
        for (hosts, detail) in [
            (0, "0 other machines on this network"),
            (1, "1 other machine on this network"),
            (3, "3 other machines on this network"),
        ] {
            let check = report_with(reading(Some(LanReading::Count(hosts)), false));
            assert_eq!(check.status, CheckStatus::Ok);
            assert_eq!(check.detail, detail);
        }
        let check = report_with(reading(Some(LanReading::Count(2)), true));
        assert_eq!(
            check.detail,
            "2 other machines on this network, and a relay is connected"
        );
    }

    #[test]
    fn an_uncounted_network_warns_only_without_a_relay() {
        assert_eq!(
            report_with(reading(Some(LanReading::Unknown), false)).status,
            CheckStatus::Warn
        );
        let check = report_with(reading(Some(LanReading::Unknown), true));
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(check.detail.ends_with("a relay is connected"), "{check:?}");
        assert_eq!(
            report_with(reading(None, false)).status,
            CheckStatus::Ok,
            "a mesh service on relays alone looks for no machines nearby"
        );
    }

    #[test]
    fn sessions_seen_are_counted_and_none_is_only_a_warning() {
        assert_eq!(sessions_with(1).detail, "1 session seen");
        assert_eq!(sessions_with(4).detail, "4 sessions seen");
        assert_eq!(sessions_with(4).status, CheckStatus::Ok);
        let alone = sessions_with(0);
        assert_eq!(alone.status, CheckStatus::Warn);
        assert_eq!(
            alone.next_step,
            Some("check that the other session is on the same network and has the mesh on")
        );
    }

    #[test]
    fn every_chosen_mailbox_server_seen_is_ok() {
        let one = mailbox_with(mailbox_facts(1, 0, 1));
        assert_eq!(one.status, CheckStatus::Ok);
        assert_eq!(one.detail, "the chosen mailbox server is seen");
        assert_eq!(
            mailbox_with(mailbox_facts(2, 0, 2)).detail,
            "all 2 chosen mailbox servers are seen"
        );
    }

    #[test]
    fn a_chosen_mailbox_server_not_seen_points_at_the_config() {
        let check = mailbox_with(mailbox_facts(3, 1, 5));
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(check.detail, "1 of 3 chosen mailbox servers not seen yet");
        assert_eq!(
            check.next_step,
            Some("check the addresses in `mesh.propagation_nodes`")
        );
        assert_eq!(
            mailbox_with(mailbox_facts(1, 1, 0)).detail,
            "the chosen mailbox server has not been seen yet"
        );
    }

    #[test]
    fn mailbox_servers_seen_without_any_chosen_are_ok() {
        let check = mailbox_with(mailbox_facts(0, 0, 1));
        assert_eq!(check.status, CheckStatus::Ok);
        assert_eq!(check.detail, "1 mailbox server seen");
        assert_eq!(
            mailbox_with(mailbox_facts(0, 0, 2)).detail,
            "2 mailbox servers seen"
        );
    }

    #[test]
    fn no_mailbox_server_at_all_warns_and_says_how_to_add_one() {
        let check = mailbox_with(mailbox_facts(0, 0, 0));
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            check.detail,
            "no mailbox server seen; messages to people who are offline can't be held for them"
        );
        assert_eq!(check.next_step, Some("add one to `mesh.propagation_nodes`"));
    }

    #[test]
    fn every_failure_says_what_to_do_and_no_pass_does() {
        for facts in every_shape() {
            for check in diagnose(&facts).checks {
                match check.status {
                    CheckStatus::Ok => assert_eq!(check.next_step, None, "{check:?}"),
                    CheckStatus::Fail => assert!(check.next_step.is_some(), "{check:?}"),
                    CheckStatus::Warn => {}
                }
            }
        }
    }

    /// The source scan reads literals only, so the sentences built at run time are
    /// matched against the glossary here.
    #[test]
    fn every_built_sentence_keeps_to_the_glossary() {
        for facts in every_shape() {
            for check in diagnose(&facts).checks {
                for text in [
                    Some(check.what),
                    Some(check.detail.as_str()),
                    check.next_step,
                ]
                .into_iter()
                .flatten()
                {
                    assert_eq!(retired_terms(text), Vec::<&str>::new(), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_session_without_a_runtime_has_no_node_facts() {
        assert_eq!(
            local_facts(None, true),
            LocalFacts {
                enabled_in_config: true,
                node: None,
            }
        );
    }
}
