//! What bare `.mesh` shows: whether this session is on the mesh, who it is, how it is
//! connected, what waits on the user and the one command to run next. Typed data only;
//! the REPL and the TUI render it.

use crate::mesh::peers::PeerRecord;
use crate::mesh::pending::InboundKind;
use crate::mesh::public_nodes::WiderNetwork;
use crate::mesh::trust::{Decision, TrustStore};
use crate::mesh::{
    DialAdvice, DialFailure, InterfaceState, InterfaceStatus, MeshSlot, ReadEffort, redact_hashes,
};

use log::warn;
use std::time::SystemTime;

/// A count of `None` is not known (the mesh is off, or its store could not be read),
/// unlike `Some(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overview {
    pub(crate) joined: Joined,
    pub(crate) you: Option<You>,
    pub(crate) connection: Option<Connection>,
    pub(crate) trusted_online: Option<usize>,
    pub(crate) unread: usize,
    pub(crate) pending_requests: Option<PendingRequests>,
    pub(crate) escalations: Option<usize>,
    pub(crate) next: Option<NextStep>,
    /// `None` when the mesh is off.
    pub(crate) wider: Option<WiderNetwork>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Joined {
    Off,
    On,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct You {
    pub(crate) user_id: String,
    pub(crate) session_address: String,
    pub(crate) display_name: Option<String>,
}

/// The first interface, as `.mesh status` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Connection {
    pub(crate) label: String,
    pub(crate) endpoint: String,
    pub(crate) state: InterfaceState,
    /// The sessions on this network; `None` when the mesh service gave no count.
    pub(crate) lan_sessions: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingRequests {
    pub(crate) trust: Option<usize>,
    pub(crate) files: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NextStep {
    JoinMesh,
    StartMeshService,
    AnswerQuestions,
    ReviewTrustRequests,
    ReviewFileRequests,
    ReadInbox,
}

impl NextStep {
    #[cfg(test)]
    const ALL: [NextStep; 6] = [
        NextStep::JoinMesh,
        NextStep::StartMeshService,
        NextStep::AnswerQuestions,
        NextStep::ReviewTrustRequests,
        NextStep::ReviewFileRequests,
        NextStep::ReadInbox,
    ];

    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::JoinMesh => ".mesh on",
            Self::StartMeshService => ".mesh status",
            Self::AnswerQuestions => ".mesh envoy questions",
            Self::ReviewTrustRequests => ".mesh access requests",
            Self::ReviewFileRequests => ".mesh files requests",
            Self::ReadInbox => ".mesh messaging inbox",
        }
    }
}

/// What `build` reads, gathered from the slot and its running node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gathered {
    pub(crate) live: Option<Live>,
    pub(crate) unread: usize,
    pub(crate) questions: Option<usize>,
    pub(crate) file_requests: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Live {
    pub(crate) you: You,
    pub(crate) interface: Option<InterfaceStatus>,
    pub(crate) lan_sessions: Option<u64>,
    pub(crate) trust_requests: Option<usize>,
    pub(crate) trusted_online: usize,
    pub(crate) wider: Option<WiderNetwork>,
}

/// `wider` is read by the caller, which skips the read when the mesh is off.
pub(crate) async fn overview(slot: &MeshSlot, wider: Option<WiderNetwork>) -> Overview {
    build(gather(slot, SystemTime::now(), wider).await)
}

/// Reads only; nothing is swept or written. With the mesh off no store is opened. A store
/// that cannot be read leaves its counts unknown, with a warning, and the rest stands.
pub(crate) async fn gather(
    slot: &MeshSlot,
    now: SystemTime,
    wider: Option<WiderNetwork>,
) -> Gathered {
    let unread = slot.peer_inbox().human_view().unseen;
    let Some(runtime) = slot.get() else {
        return Gathered {
            live: None,
            unread,
            questions: None,
            file_requests: None,
        };
    };
    let inbound = match slot.inbound_store() {
        Some(store) => store
            .list(now)
            .inspect_err(|err| unreadable("inbound store", err))
            .ok(),
        None => Some(Vec::new()),
    };
    let of_kind = |kind| {
        inbound
            .as_ref()
            .map(|records| records.iter().filter(|record| record.kind == kind).count())
    };
    let questions = of_kind(InboundKind::Question);
    let file_requests = of_kind(InboundKind::Access);
    let you = You {
        user_id: runtime.fingerprint().to_string(),
        session_address: runtime.current_destination_hash(),
        display_name: runtime.display_name().map(str::to_string),
    };
    let trust_requests = runtime
        .pending_knocks(now)
        .inspect_err(|err| unreadable("cache of requests to be trusted", err))
        .ok()
        .map(|requests| requests.len());
    let trusted_online = trusted_online(&runtime.listed_peers(), &runtime.trust(), now);
    let interface = runtime.interface_states().into_iter().next();
    let lan_sessions = runtime.lan_reading(ReadEffort::Quick).await.hosts();
    Gathered {
        live: Some(Live {
            you,
            interface,
            lan_sessions,
            trust_requests,
            trusted_online,
            wider,
        }),
        unread,
        questions,
        file_requests,
    }
}

fn unreadable(store: &str, err: &anyhow::Error) {
    warn!(
        "Mesh overview could not read the {store}, so its counts are not known: {}",
        redact_hashes(&format!("{err:#}"))
    );
}

pub(crate) fn build(gathered: Gathered) -> Overview {
    let Gathered {
        live,
        unread,
        questions,
        file_requests,
    } = gathered;
    let Some(live) = live else {
        return Overview {
            joined: Joined::Off,
            you: None,
            connection: None,
            trusted_online: None,
            unread,
            pending_requests: None,
            escalations: None,
            next: Some(NextStep::JoinMesh),
            wider: None,
        };
    };
    let service_down = live.interface.as_ref().is_some_and(|status| {
        matches!(
            status.state,
            InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    advice: DialAdvice::StartRnsd,
                    ..
                })
            }
        )
    });
    let waiting = |count: Option<usize>| count.is_some_and(|count| count > 0);
    let next = if service_down {
        Some(NextStep::StartMeshService)
    } else if waiting(questions) {
        Some(NextStep::AnswerQuestions)
    } else if waiting(live.trust_requests) {
        Some(NextStep::ReviewTrustRequests)
    } else if waiting(file_requests) {
        Some(NextStep::ReviewFileRequests)
    } else if unread > 0 {
        Some(NextStep::ReadInbox)
    } else {
        None
    };
    let lan_sessions = live.lan_sessions;
    Overview {
        joined: Joined::On,
        you: Some(live.you),
        connection: live.interface.map(|status| Connection {
            label: status.label,
            endpoint: status.endpoint,
            state: status.state,
            lan_sessions,
        }),
        trusted_online: Some(live.trusted_online),
        unread,
        pending_requests: Some(PendingRequests {
            trust: live.trust_requests,
            files: file_requests,
        }),
        escalations: questions,
        next,
        wider: live.wider,
    }
}

/// The sessions in `rows` trusted and seen online at `now` that have not left.
pub(crate) fn trusted_online(rows: &[PeerRecord], trust: &TrustStore, now: SystemTime) -> usize {
    rows.iter()
        .filter(|peer| {
            peer.left_at.is_none()
                && !peer.is_stale(now)
                && trust
                    .authorize(&peer.identity_hash, &peer.destination_hash)
                    .decision
                    == Decision::Allow
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::peers::{PEER_STALE_AFTER, PeerTable};
    use crate::mesh::test_support::{Announced, Compatibility, MeshOn, TempDir, announced};
    use crate::mesh::trust::TrustOptions;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::time::Duration;

    fn you() -> You {
        You {
            user_id: "ab".repeat(16),
            session_address: "cd".repeat(16),
            display_name: Some("Ada".to_string()),
        }
    }

    fn interface(state: InterfaceState) -> InterfaceStatus {
        InterfaceStatus {
            label: "local".to_string(),
            endpoint: "/tmp/mesh.sock".to_string(),
            state,
        }
    }

    fn live(state: InterfaceState) -> Live {
        Live {
            you: you(),
            interface: Some(interface(state)),
            lan_sessions: Some(3),
            trust_requests: Some(0),
            trusted_online: 0,
            wider: Some(WiderNetwork::OnlyThis),
        }
    }

    fn on(live: Live) -> Gathered {
        Gathered {
            live: Some(live),
            unread: 0,
            questions: Some(0),
            file_requests: Some(0),
        }
    }

    fn not_running() -> InterfaceState {
        InterfaceState::Connecting {
            dial_failure: Some(DialFailure {
                reason: "nothing answered".to_string(),
                advice: DialAdvice::StartRnsd,
            }),
        }
    }

    #[test]
    fn a_session_off_the_mesh_knows_only_its_unread_and_is_told_to_join() {
        let overview = build(Gathered {
            live: None,
            unread: 2,
            questions: None,
            file_requests: None,
        });
        assert_eq!(
            overview,
            Overview {
                joined: Joined::Off,
                you: None,
                connection: None,
                trusted_online: None,
                unread: 2,
                pending_requests: None,
                escalations: None,
                next: Some(NextStep::JoinMesh),
                wider: None,
            }
        );
    }

    #[test]
    fn a_quiet_session_on_the_mesh_has_zero_counts_and_no_next_step() {
        let overview = build(on(live(InterfaceState::Connected)));
        assert_eq!(
            overview,
            Overview {
                joined: Joined::On,
                you: Some(you()),
                connection: Some(Connection {
                    label: "local".to_string(),
                    endpoint: "/tmp/mesh.sock".to_string(),
                    state: InterfaceState::Connected,
                    lan_sessions: Some(3),
                }),
                trusted_online: Some(0),
                unread: 0,
                pending_requests: Some(PendingRequests {
                    trust: Some(0),
                    files: Some(0),
                }),
                escalations: Some(0),
                next: None,
                wider: Some(WiderNetwork::OnlyThis),
            }
        );
    }

    #[test]
    fn the_next_step_is_the_first_that_applies() {
        let busy = |state: InterfaceState| Gathered {
            live: Some(Live {
                trust_requests: Some(1),
                ..live(state)
            }),
            unread: 1,
            questions: Some(1),
            file_requests: Some(1),
        };
        assert_eq!(
            build(Gathered {
                live: None,
                ..busy(not_running())
            })
            .next,
            Some(NextStep::JoinMesh)
        );
        assert_eq!(
            build(busy(not_running())).next,
            Some(NextStep::StartMeshService)
        );
        assert_eq!(
            build(busy(InterfaceState::Connected)).next,
            Some(NextStep::AnswerQuestions)
        );
        assert_eq!(
            build(Gathered {
                questions: Some(0),
                ..busy(InterfaceState::Connected)
            })
            .next,
            Some(NextStep::ReviewTrustRequests)
        );
        let files_and_unread = Gathered {
            file_requests: Some(1),
            unread: 1,
            ..on(live(InterfaceState::Connected))
        };
        assert_eq!(
            build(files_and_unread.clone()).next,
            Some(NextStep::ReviewFileRequests)
        );
        assert_eq!(
            build(Gathered {
                file_requests: Some(0),
                ..files_and_unread
            })
            .next,
            Some(NextStep::ReadInbox)
        );
    }

    #[test]
    fn an_unknown_count_stays_unknown_and_is_passed_over_for_the_next_step() {
        let overview = build(Gathered {
            live: Some(Live {
                trust_requests: Some(1),
                ..live(InterfaceState::Connected)
            }),
            unread: 1,
            questions: None,
            file_requests: None,
        });
        assert_eq!(overview.escalations, None);
        assert_eq!(
            overview.pending_requests,
            Some(PendingRequests {
                trust: Some(1),
                files: None,
            })
        );
        assert_eq!(overview.next, Some(NextStep::ReviewTrustRequests));

        let overview = build(Gathered {
            live: Some(Live {
                trust_requests: None,
                ..live(InterfaceState::Connected)
            }),
            unread: 1,
            questions: Some(0),
            file_requests: Some(2),
        });
        assert_eq!(
            overview.pending_requests,
            Some(PendingRequests {
                trust: None,
                files: Some(2),
            })
        );
        assert_eq!(overview.next, Some(NextStep::ReviewFileRequests));

        let overview = build(Gathered {
            live: Some(Live {
                trust_requests: None,
                ..live(InterfaceState::Connected)
            }),
            unread: 1,
            questions: None,
            file_requests: None,
        });
        assert_eq!(overview.next, Some(NextStep::ReadInbox));
    }

    #[test]
    fn only_a_dial_nothing_answered_asks_to_start_the_mesh_service() {
        let redialing = InterfaceState::Connecting {
            dial_failure: Some(DialFailure {
                reason: "no answer in time".to_string(),
                advice: DialAdvice::Redialing,
            }),
        };
        let states = [
            redialing,
            InterfaceState::Connecting { dial_failure: None },
            InterfaceState::Disconnected {
                reason: "the socket closed".to_string(),
            },
        ];
        for state in states {
            assert_eq!(build(on(live(state.clone()))).next, None, "{state:?}");
        }
    }

    #[test]
    fn a_node_with_no_interface_has_no_connection() {
        let overview = build(on(Live {
            interface: None,
            ..live(InterfaceState::Connected)
        }));
        assert_eq!(overview.connection, None);
        assert_eq!(overview.joined, Joined::On);
        assert_eq!(overview.next, None);
    }

    #[test]
    fn every_next_step_names_a_mesh_command() {
        let table: Vec<(NextStep, &str)> = NextStep::ALL
            .into_iter()
            .map(|step| (step, step.command()))
            .collect();
        assert_eq!(
            table,
            [
                (NextStep::JoinMesh, ".mesh on"),
                (NextStep::StartMeshService, ".mesh status"),
                (NextStep::AnswerQuestions, ".mesh envoy questions"),
                (NextStep::ReviewTrustRequests, ".mesh access requests"),
                (NextStep::ReviewFileRequests, ".mesh files requests"),
                (NextStep::ReadInbox, ".mesh messaging inbox"),
            ]
        );
        let registered: Vec<String> = crate::repl::mesh::COMMANDS
            .iter()
            .map(|spec| match spec.group {
                "" => format!(".mesh {}", spec.verb),
                group => format!(".mesh {group} {}", spec.verb),
            })
            .collect();
        for (step, command) in table {
            assert!(
                registered.iter().any(|known| known == command),
                "{step:?}: {command}"
            );
        }
    }

    fn row(peer: &Announced, last_seen: SystemTime) -> PeerRecord {
        PeerRecord {
            destination_hash: peer.destination_hash.clone(),
            identity_hash: peer.identity_hash.clone(),
            name_hash: peer.name_hash.clone(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
            compatibility: Compatibility::Compatible,
            retired_hops: None,
            first_seen: last_seen,
            last_seen,
            left_at: None,
            served_instances: Default::default(),
        }
    }

    #[test]
    fn trusted_online_counts_trusted_sessions_seen_recently_that_have_not_left() {
        let now = SystemTime::now();
        let tmp = TempDir::new("overview-trusted-online");
        let trust = TrustStore::open(&tmp.path).unwrap();
        let peers = PeerTable::load(tmp.path.join("peers.json"), now).unwrap();
        let mesh = MeshOn(Arc::new(peers), Mutex::new(Vec::new()));
        let trusted = |aspect: &str| {
            let peer = announced(aspect);
            trust
                .trust_identity(&mesh, &peer.identity_hash, TrustOptions::default(), now)
                .unwrap();
            peer
        };
        let recent = row(&trusted("recent"), now - Duration::from_secs(5));
        let ahead = row(&trusted("ahead"), now + Duration::from_secs(60));
        let stale = row(&trusted("stale"), now - PEER_STALE_AFTER);
        let left = PeerRecord {
            left_at: Some(now),
            ..row(&trusted("left"), now)
        };
        let stranger = row(&announced("stranger"), now);
        assert_eq!(
            trusted_online(&[recent.clone(), ahead.clone()], &trust, now),
            2
        );
        assert_eq!(
            trusted_online(&[recent, ahead, stale, left, stranger], &trust, now),
            2
        );
    }

    #[tokio::test]
    async fn gathering_with_the_mesh_off_reads_nothing_live() {
        let slot = MeshSlot::default();
        let gathered = gather(&slot, SystemTime::now(), None).await;
        assert_eq!(
            gathered,
            Gathered {
                live: None,
                unread: 0,
                questions: None,
                file_requests: None,
            }
        );
        assert_eq!(build(gathered).next, Some(NextStep::JoinMesh));
    }

    #[cfg(unix)] // NodePair needs unix sockets
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_node_shows_its_own_user_id() {
        use crate::mesh::test_support::{NodePair, installed_slot};

        let pair = NodePair::start("overview-on").await;
        let (slot, _idle) = installed_slot(&pair);
        let wider = WiderNetwork::NoneConnected { added: 2 };
        let overview = overview(&slot, Some(wider.clone())).await;
        assert_eq!(overview.joined, Joined::On);
        assert_eq!(overview.wider, Some(wider));
        assert_eq!(
            overview.you.as_ref().map(|you| you.user_id.as_str()),
            Some(pair.node_a.fingerprint())
        );
        assert_eq!(
            overview.you.as_ref().map(|you| you.session_address.clone()),
            Some(pair.node_a.current_destination_hash())
        );
        assert_eq!(overview.escalations, Some(0));
        assert_eq!(
            overview.pending_requests,
            Some(PendingRequests {
                trust: Some(0),
                files: Some(0),
            })
        );
        pair.stop_node_a().await;
    }

    #[cfg(unix)] // NodePair needs unix sockets
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn questions_file_requests_and_trust_requests_are_counted_from_their_stores() {
        use crate::mesh::Rfc3339;
        use crate::mesh::knocks::{KNOCK_RECORD_VERSION, KnockRecord};
        use crate::mesh::pending::{INBOUND_RECORD_VERSION, InboundRecord};
        use crate::mesh::test_support::{NodePair, installed_slot};

        let pair = NodePair::start("overview-counts").await;
        let (slot, _idle) = installed_slot(&pair);
        let now = SystemTime::now();
        let asker = announced("asker");
        let question = |id: &str| InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: id.to_string(),
            peer_destination: asker.destination_hash.clone(),
            peer_identity: asker.identity_hash.clone(),
            thread: id.to_string(),
            question: "may I?".to_string(),
            envoy_question: String::new(),
            received_at: Rfc3339::at(now),
            kind: InboundKind::Question,
            paths: Vec::new(),
            reason: String::new(),
            session_thread: String::new(),
        };
        let inbound = slot.inbound_store().unwrap();
        for record in [
            question("q-1"),
            question("q-2"),
            InboundRecord {
                kind: InboundKind::Access,
                question: String::new(),
                paths: vec!["src/x.rs".to_string()],
                ..question("a-1")
            },
        ] {
            inbound.upsert(record, now).unwrap();
        }
        let knocks = pair.node_a.knock_gate();
        for aspect in ["bea", "cy", "dee"] {
            let knocker = announced(aspect);
            let record = KnockRecord {
                version: KNOCK_RECORD_VERSION,
                received_at: Rfc3339::at(now),
                identity_hash: knocker.identity_hash,
                destination_hash: knocker.destination_hash,
                name_hash: knocker.name_hash,
                display_name: Some(aspect.to_string()),
                intro: None,
                hops: 0,
            };
            knocks.cache().append(record, now).unwrap();
        }

        let overview = overview(&slot, None).await;
        assert_eq!(overview.escalations, Some(2));
        assert_eq!(
            overview.pending_requests,
            Some(PendingRequests {
                trust: Some(3),
                files: Some(1),
            })
        );
        assert_eq!(overview.next, Some(NextStep::AnswerQuestions));
        pair.stop_node_a().await;
    }

    #[cfg(unix)] // NodePair needs unix sockets
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_store_leaves_only_its_own_counts_unknown() {
        use crate::mesh::test_support::{NodePair, installed_slot};
        use crate::testing::{install_log_collector, warn_snapshot};

        install_log_collector();
        let pair = NodePair::start("overview-unreadable").await;
        let (slot, _idle) = installed_slot(&pair);
        let corrupt = |path: &std::path::Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "not a record\n").unwrap();
        };

        corrupt(slot.inbound_store().unwrap().path());
        let shown = overview(&slot, None).await;
        assert_eq!(shown.joined, Joined::On);
        assert_eq!(shown.escalations, None);
        assert_eq!(
            shown.pending_requests,
            Some(PendingRequests {
                trust: Some(0),
                files: None,
            })
        );

        corrupt(pair.node_a.knock_gate().cache().path());
        let shown = overview(&slot, None).await;
        assert_eq!(
            shown.pending_requests,
            Some(PendingRequests {
                trust: None,
                files: None,
            })
        );
        assert_eq!(shown.next, None);
        let warnings = warn_snapshot();
        for store in ["inbound store", "cache of requests to be trusted"] {
            let lead =
                format!("Mesh overview could not read the {store}, so its counts are not known: ");
            assert!(
                warnings.iter().any(|line| line.starts_with(&lead)),
                "{store}: {warnings:?}"
            );
        }
        pair.stop_node_a().await;
    }
}
