use super::*;
use crate::mesh::idle::plural;
use crate::mesh::overview::{Joined, NextStep, Overview, overview};
use crate::mesh::public_nodes::WiderNetwork;
use crate::mesh::quoted_names;

pub(crate) const OVERVIEW_SUMMARY: &str =
    "Show where this session stands on the mesh and what to do next";

const HELP_LINE: &str = "`.mesh help` lists the mesh commands.";

pub(super) async fn show_overview(ctx: &RequestContext) {
    let wider = match ctx.app.mesh.get() {
        Some(_) => Some(network::wider_network_now(&ctx.app.config.mesh.rnsd).await),
        None => None,
    };
    for line in render_overview(&overview(&ctx.app.mesh, wider).await) {
        out_text(&ctx.render_hints(&line));
    }
}

fn render_overview(overview: &Overview) -> Vec<String> {
    let mut lines = Vec::new();
    match overview.joined {
        Joined::Off => {
            lines.push("Mesh: off for this session.".to_string());
            lines.push(format!("unread messages: {}", overview.unread));
        }
        Joined::On => {
            lines.push("Mesh: on".to_string());
            if let Some(you) = &overview.you {
                lines.push(format!("user ID: {}", you.user_id));
                lines.push(format!("session address: {}", you.session_address));
                if let Some(name) = &you.display_name {
                    lines.push(format!("name: {name}"));
                }
            }
            if let Some(connection) = &overview.connection {
                lines.push(if connection.label.contains(&connection.endpoint) {
                    format!("connection: {} {}", connection.label, connection.state)
                } else {
                    format!(
                        "connection: {} ({}) {}",
                        connection.label, connection.endpoint, connection.state
                    )
                });
            }
            let lan_sessions = overview
                .connection
                .as_ref()
                .and_then(|connection| connection.lan_sessions);
            let pending = overview.pending_requests;
            lines.push(format!(
                "other machines on this network: {}",
                count_text(lan_sessions)
            ));
            if let Some(wider) = &overview.wider {
                lines.push(format!("wider network: {}", wider_text(wider)));
            }
            lines.push(format!(
                "trusted sessions seen online: {}",
                count_text(overview.trusted_online)
            ));
            lines.push(format!("unread messages: {}", overview.unread));
            lines.push(format!(
                "requests to be trusted: {}",
                count_text(pending.and_then(|pending| pending.trust))
            ));
            lines.push(format!(
                "file requests: {}",
                count_text(pending.and_then(|pending| pending.files))
            ));
            lines.push(format!(
                "questions escalated to you: {}",
                count_text(overview.escalations)
            ));
        }
    }
    lines.push(next_line(overview.next));
    lines.push(HELP_LINE.to_string());
    lines
}

fn count_text(count: Option<impl std::fmt::Display>) -> String {
    count.map_or_else(|| "not known".to_string(), |count| count.to_string())
}

fn wider_text(wider: &WiderNetwork) -> String {
    match wider {
        WiderNetwork::Connected(names) => format!("connected through {}", quoted_names(names)),
        WiderNetwork::NoneConnected { added } => format!(
            "not connected ({} added)",
            plural(*added, "public entry", "public entries")
        ),
        WiderNetwork::OnlyThis => "only this network".to_string(),
        WiderNetwork::NotKnown => "not known".to_string(),
    }
}

fn next_line(next: Option<NextStep>) -> String {
    let Some(step) = next else {
        return "Nothing is waiting on you.".to_string();
    };
    let command = step.command();
    match step {
        NextStep::JoinMesh => format!("Next: `{command}` joins the mesh for this session."),
        NextStep::StartMeshService => format!(
            "Next: the mesh service is not running on this machine. Start it; `{command}` shows when this session connects to it."
        ),
        NextStep::AnswerQuestions => {
            format!("Next: `{command}` lists the questions escalated to you.")
        }
        NextStep::ReviewTrustRequests => {
            format!("Next: `{command}` lists the requests to be trusted.")
        }
        NextStep::ReviewFileRequests => {
            format!("Next: `{command}` lists the requests for your files.")
        }
        NextStep::ReadInbox => format!("Next: `{command}` shows your unread messages."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::overview::{Connection, PendingRequests, You};

    fn on() -> Overview {
        Overview {
            joined: Joined::On,
            you: Some(You {
                user_id: "ab".repeat(16),
                session_address: "cd".repeat(16),
                display_name: Some("Ada".to_string()),
            }),
            connection: Some(Connection {
                label: "local".to_string(),
                endpoint: "127.0.0.1:37428".to_string(),
                state: InterfaceState::Connected,
                lan_sessions: Some(3),
            }),
            trusted_online: Some(2),
            unread: 4,
            pending_requests: Some(PendingRequests {
                trust: Some(1),
                files: Some(0),
            }),
            escalations: Some(5),
            next: Some(NextStep::AnswerQuestions),
            wider: Some(WiderNetwork::Connected(vec!["A".to_string()])),
        }
    }

    #[test]
    fn a_session_on_the_mesh_shows_who_it_is_what_waits_and_what_to_do_next() {
        assert_eq!(
            render_overview(&on()),
            [
                "Mesh: on",
                "user ID: abababababababababababababababab",
                "session address: cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                "name: Ada",
                "connection: local (127.0.0.1:37428) connected",
                "other machines on this network: 3",
                "wider network: connected through 'A'",
                "trusted sessions seen online: 2",
                "unread messages: 4",
                "requests to be trusted: 1",
                "file requests: 0",
                "questions escalated to you: 5",
                "Next: `.mesh envoy questions` lists the questions escalated to you.",
                "`.mesh help` lists the mesh commands.",
            ]
        );
    }

    #[test]
    fn an_unknown_count_reads_not_known_and_a_missing_name_or_interface_leaves_no_line() {
        let mut overview = on();
        overview.you = Some(You {
            display_name: None,
            ..overview.you.unwrap()
        });
        overview.connection = Some(Connection {
            state: InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    reason: "nothing answered".to_string(),
                    advice: DialAdvice::StartRnsd,
                }),
            },
            lan_sessions: None,
            ..overview.connection.unwrap()
        });
        overview.pending_requests = Some(PendingRequests {
            trust: None,
            files: None,
        });
        overview.escalations = None;
        overview.next = Some(NextStep::StartMeshService);
        overview.wider = Some(WiderNetwork::NotKnown);
        assert_eq!(
            render_overview(&overview),
            [
                "Mesh: on",
                "user ID: abababababababababababababababab",
                "session address: cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                "connection: local (127.0.0.1:37428) not running, retrying: nothing answered",
                "other machines on this network: not known",
                "wider network: not known",
                "trusted sessions seen online: 2",
                "unread messages: 4",
                "requests to be trusted: not known",
                "file requests: not known",
                "questions escalated to you: not known",
                "Next: the mesh service is not running on this machine. Start it; `.mesh status` shows when this session connects to it.",
                "`.mesh help` lists the mesh commands.",
            ]
        );

        overview.connection = None;
        overview.next = None;
        let lines = render_overview(&overview);
        assert!(
            !lines.iter().any(|line| line.starts_with("connection: ")),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"other machines on this network: not known".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Nothing is waiting on you.".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn a_connection_whose_label_names_its_endpoint_names_it_once() {
        let mut overview = on();
        overview.connection = Some(Connection {
            label: "mesh service at 127.0.0.1:37428".to_string(),
            ..overview.connection.unwrap()
        });
        let lines = render_overview(&overview);
        assert!(
            lines.contains(&"connection: mesh service at 127.0.0.1:37428 connected".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn the_wider_network_line_names_the_connected_entries_or_how_many_were_added() {
        let line = |wider| {
            render_overview(&Overview {
                wider: Some(wider),
                ..on()
            })
            .into_iter()
            .find(|line| line.starts_with("wider network: "))
        };
        for (wider, shown) in [
            (
                WiderNetwork::Connected(vec!["A".to_string(), "B".to_string()]),
                "wider network: connected through 'A' and 'B'",
            ),
            (
                WiderNetwork::NoneConnected { added: 2 },
                "wider network: not connected (2 public entries added)",
            ),
            (
                WiderNetwork::NoneConnected { added: 1 },
                "wider network: not connected (1 public entry added)",
            ),
            (WiderNetwork::OnlyThis, "wider network: only this network"),
            (WiderNetwork::NotKnown, "wider network: not known"),
        ] {
            assert_eq!(line(wider).as_deref(), Some(shown));
        }
    }

    #[test]
    fn a_session_off_the_mesh_shows_its_unread_and_how_to_join() {
        let off = crate::mesh::overview::build(crate::mesh::overview::Gathered {
            live: None,
            unread: 2,
            questions: None,
            file_requests: None,
        });
        assert_eq!(
            render_overview(&off),
            [
                "Mesh: off for this session.",
                "unread messages: 2",
                "Next: `.mesh on` joins the mesh for this session.",
                "`.mesh help` lists the mesh commands.",
            ]
        );
    }

    #[test]
    fn every_next_step_has_its_own_line_naming_its_command() {
        let steps = [
            (
                NextStep::JoinMesh,
                "Next: `.mesh on` joins the mesh for this session.",
            ),
            (
                NextStep::StartMeshService,
                "Next: the mesh service is not running on this machine. Start it; `.mesh status` shows when this session connects to it.",
            ),
            (
                NextStep::AnswerQuestions,
                "Next: `.mesh envoy questions` lists the questions escalated to you.",
            ),
            (
                NextStep::ReviewTrustRequests,
                "Next: `.mesh access requests` lists the requests to be trusted.",
            ),
            (
                NextStep::ReviewFileRequests,
                "Next: `.mesh files requests` lists the requests for your files.",
            ),
            (
                NextStep::ReadInbox,
                "Next: `.mesh messaging inbox` shows your unread messages.",
            ),
        ];
        for (step, line) in steps {
            assert_eq!(next_line(Some(step)), line, "{step:?}");
        }
    }
}
