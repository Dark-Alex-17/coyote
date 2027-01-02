//! A mesh health check from what this session already holds: `local_facts` and `diagnose`
//! for its own mesh, `person_facts` and `diagnose_person` for one other session. Nothing
//! here sends anything to anyone; the facts are copied out of the runtime, with two
//! questions to the local mesh service (a quick read, and whether its RPC answers at all),
//! and the rules are tested from literal facts.

use std::path::Path;
use std::time::{Duration, SystemTime};

use rns_transport::hash::AddressHash;
use rns_transport::transport::shared_instance_rpc::RpcEndpoint;
use tokio::time::{sleep, timeout};

use crate::mesh::canonical_hash;
use crate::mesh::format::{elapsed_text, quoted_names, rfc3339_utc};
use crate::mesh::idle::plural;
use crate::mesh::lan_count::{LanReading, Probe, QUICK_RPC_BUDGET, ReadEffort, RnsdReading};
use crate::mesh::node::{
    DialAdvice, DialFailure, FailedContact, InterfaceState, InterfaceStatus, MeshRuntime,
};
use crate::mesh::platform::Platform;
use crate::mesh::protocol::{Compatibility, MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION};
use crate::mesh::public_nodes::{WiderNetwork, bundled_fetched_at};
use crate::mesh::rnsd_holder::{Holder, find_holder};
use crate::mesh::routes::PATH_READ_BUDGET;
use crate::mesh::service_restart::{Detection, ServiceTools, SystemTools, detect};
use crate::mesh::trust::{Decision, IdentityStanding, Rule, Verdict, decode_name_hash, parse_hash};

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

/// One finding. `next_step` is `Some` on every `Fail`, so a failure always says what to
/// do; a `Warn` carries one when there is something to do, and an `Ok` only when the
/// mesh works but reaches less than it could.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub status: CheckStatus,
    pub what: &'static str,
    pub detail: String,
    pub next_step: Option<&'static str>,
    /// Machine text the user pastes at a shell, shown under the next step. It stays out
    /// of the glossary because it must name programs exactly.
    pub command: Option<String>,
}

impl Check {
    pub(crate) fn new(
        status: CheckStatus,
        what: &'static str,
        detail: String,
        next_step: Option<&'static str>,
    ) -> Check {
        Check {
            status,
            what,
            detail,
            next_step,
            command: None,
        }
    }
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
    pub wider: WiderNetwork,
    /// When the list shipped with Coyote was fetched, and how many whole days ago.
    pub bundled_list: Option<(SystemTime, u64)>,
    pub answers: ServiceAnswer,
}

/// Whether the local mesh service's RPC answered a fresh question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServiceAnswer {
    /// Not connected, no reader, or no usable answer and no sign of silence.
    NotAsked,
    Answered,
    /// Silent twice in a row. `restart` is the restart line of a service found running
    /// this session's config, never text a process supplied.
    Silent {
        waited_secs: u64,
        holder: Option<Holder>,
        restart: Option<String>,
    },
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

/// The facts `diagnose` reads, taken now from `runtime`'s state. A quick read goes to the
/// local mesh service, the reading fresh when it answers, else the last one that did; an
/// answer probe runs beside it. `wider` is read by the caller, `None` counting as no entry
/// added.
pub(crate) async fn local_facts(
    runtime: Option<&MeshRuntime>,
    enabled_in_config: bool,
    wider: Option<WiderNetwork>,
) -> LocalFacts {
    let answers = match runtime {
        Some(runtime) => {
            let (_, answers) = tokio::join!(
                runtime.lan_reading(ReadEffort::Quick),
                service_answer(runtime)
            );
            answers
        }
        None => ServiceAnswer::NotAsked,
    };
    let now = SystemTime::now();
    let wider = wider.unwrap_or(WiderNetwork::OnlyThis);
    LocalFacts {
        enabled_in_config,
        node: runtime.map(|runtime| node_facts(runtime, now, wider, answers)),
    }
}

/// Between the two probes, so one reset under normal load is not reported as silence.
const RETRY_WAIT: Duration = Duration::from_millis(500);
/// `detect` bounds each tool run at 45 s; the doctor waits this long in all.
const DETECT_BUDGET: Duration = Duration::from_secs(3);

async fn service_answer(runtime: &MeshRuntime) -> ServiceAnswer {
    let connected = runtime
        .interface_states()
        .iter()
        .any(|status| status.state == InterfaceState::Connected);
    let Some(reader) = runtime.rnsd_reader().filter(|_| connected) else {
        return ServiceAnswer::NotAsked;
    };
    match probe_with_retry(|| reader.answer_probe()).await {
        Probe::Answered => ServiceAnswer::Answered,
        Probe::NotAsked => ServiceAnswer::NotAsked,
        Probe::Silent => {
            let endpoint = reader.rpc_target().await.map(|(endpoint, _)| endpoint);
            silent_service(
                &SystemTools,
                Platform::current(),
                endpoint.as_ref(),
                reader.config_dir().as_deref(),
            )
            .await
        }
    }
}

/// Only a second silence counts.
async fn probe_with_retry<F: Future<Output = Probe>>(mut probe: impl FnMut() -> F) -> Probe {
    match probe().await {
        Probe::Silent => {
            sleep(RETRY_WAIT).await;
            probe().await
        }
        answered_or_not_asked => answered_or_not_asked,
    }
}

/// Looks up who holds the silent service and how to restart it, both at once so the
/// doctor stays quick. Only a service found running `config_dir` gives a restart line.
async fn silent_service(
    tools: &dyn ServiceTools,
    platform: Platform,
    endpoint: Option<&RpcEndpoint>,
    config_dir: Option<&Path>,
) -> ServiceAnswer {
    let holder = async {
        match endpoint {
            Some(endpoint) => find_holder(tools, platform, endpoint, std::process::id()).await,
            None => None,
        }
    };
    let restart = async {
        let config_dir = config_dir?;
        match timeout(
            DETECT_BUDGET,
            detect(tools, platform, &config_dir.join("config")),
        )
        .await
        {
            Ok(Detection::Found(service)) => Some(service.restart_command()),
            Ok(Detection::NotFound(_)) | Err(_) => None,
        }
    };
    let (holder, restart) = tokio::join!(holder, restart);
    ServiceAnswer::Silent {
        waited_secs: (QUICK_RPC_BUDGET * 2 + RETRY_WAIT).as_secs(),
        holder,
        restart,
    }
}

fn node_facts(
    runtime: &MeshRuntime,
    now: SystemTime,
    wider: WiderNetwork,
    answers: ServiceAnswer,
) -> NodeFacts {
    let current = runtime.propagation_nodes().current(now);
    let configured = runtime.configured_propagation_nodes();
    let bundled_list = bundled_fetched_at().map(|fetched| {
        let age = now.duration_since(fetched).unwrap_or_default();
        (fetched, age.as_secs() / 86_400)
    });
    NodeFacts {
        interfaces: runtime.interface_states(),
        service_reading: runtime.rnsd_reading_seen(),
        sessions_seen: runtime
            .listed_peers()
            .iter()
            .filter(|peer| !peer.is_expired(now))
            .count(),
        mailbox: MailboxFacts {
            configured: configured.hashes().len(),
            configured_missing: configured.missing_from(&current).len(),
            seen_current: current.len(),
        },
        wider,
        bundled_list,
        answers,
    }
}

pub(crate) fn diagnose(facts: &LocalFacts) -> DoctorReport {
    let Some(node) = &facts.node else {
        return DoctorReport {
            checks: vec![mesh_off(facts.enabled_in_config)],
        };
    };
    let connection = connection(&node.interfaces);
    let connected = connection.status == CheckStatus::Ok;
    let mut checks = vec![
        ok("mesh on", "the mesh is on in this session".to_string()),
        connection,
    ];
    if connected {
        checks.extend(service_answers(&node.answers));
    }
    checks.push(service_report(node.service_reading));
    checks.push(wider_network(&node.wider));
    checks.extend(old_bundled_list(node.bundled_list));
    checks.push(sessions_seen(node.sessions_seen));
    checks.push(mailbox(node.mailbox));
    DoctorReport { checks }
}

fn ok(what: &'static str, detail: String) -> Check {
    Check::new(CheckStatus::Ok, what, detail, None)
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
    Check::new(
        CheckStatus::Fail,
        "mesh on",
        detail.to_string(),
        Some(next_step),
    )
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
    Check::new(status, CONNECTION, detail.to_string(), Some(next_step))
}

const SERVICE_ANSWERS: &str = "mesh service answers";

fn service_answers(answers: &ServiceAnswer) -> Option<Check> {
    let (waited_secs, holder, restart) = match answers {
        ServiceAnswer::NotAsked => return None,
        ServiceAnswer::Answered => {
            return Some(ok(SERVICE_ANSWERS, "the mesh service answers".to_string()));
        }
        ServiceAnswer::Silent {
            waited_secs,
            holder,
            restart,
        } => (waited_secs, holder, restart),
    };
    let mut detail = format!(
        "the mesh service is running but did not answer within {waited_secs} s; sessions on this machine may not reach each other"
    );
    if let Some(Holder { pid, program }) = holder {
        detail.push_str(&format!(
            "; it is waiting on `{program}` (process {pid}), which stopped talking to it"
        ));
    }
    let next_step = if restart.is_some() {
        "restart the mesh service with the command below; sessions reconnect by themselves"
    } else {
        "restart the mesh service the way you started it"
    };
    Some(Check {
        command: restart.clone(),
        ..Check::new(CheckStatus::Fail, SERVICE_ANSWERS, detail, Some(next_step))
    })
}

const SERVICE_REPORT: &str = "what the mesh service last reported";

fn service_report(reading: Option<RnsdReading>) -> Check {
    let Some(reading) = reading else {
        return Check::new(
            CheckStatus::Warn,
            SERVICE_REPORT,
            "the mesh service has not answered yet".to_string(),
            None,
        );
    };
    if !reading.relay_online {
        let alone = match reading.lan {
            Some(LanReading::Unknown) => Some(
                "the mesh service could not count the machines on this network, and no relay is connected",
            ),
            None => Some(
                "the mesh service is not looking for machines on this network, and no relay is connected",
            ),
            Some(LanReading::Count(_)) => None,
        };
        if let Some(detail) = alone {
            return Check::new(CheckStatus::Warn, SERVICE_REPORT, detail.to_string(), None);
        }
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

const WIDER_NETWORK: &str = "wider network";

fn wider_network(wider: &WiderNetwork) -> Check {
    match wider {
        WiderNetwork::Connected(names) => ok(
            WIDER_NETWORK,
            format!("connected through {}", quoted_names(names)),
        ),
        WiderNetwork::OnlyThis => Check::new(
            CheckStatus::Ok,
            WIDER_NETWORK,
            "only this network; Coyote has not added a public entry".to_string(),
            Some("run `.mesh network find` to reach sessions beyond this network"),
        ),
        WiderNetwork::NoneConnected { added } => Check::new(
            CheckStatus::Warn,
            WIDER_NETWORK,
            format!(
                "{} added, none connected",
                plural(*added, "public entry", "public entries")
            ),
            Some(
                "`.mesh network list` shows each one; an entry may be down or a firewall may block it",
            ),
        ),
        WiderNetwork::NotKnown => Check::new(
            CheckStatus::Warn,
            WIDER_NETWORK,
            "the mesh service did not answer, so Coyote cannot tell".to_string(),
            None,
        ),
    }
}

const BUNDLED_LIST: &str = "list shipped with Coyote";

/// Past this many days the list shipped with Coyote is worth a warning.
const BUNDLED_LIST_MAX_DAYS: u64 = 180;

fn old_bundled_list(bundled_list: Option<(SystemTime, u64)>) -> Option<Check> {
    let (fetched, days) = bundled_list.filter(|(_, days)| *days > BUNDLED_LIST_MAX_DAYS)?;
    let stamp = rfc3339_utc(fetched);
    let from = &stamp[..10];
    Some(Check::new(
        CheckStatus::Warn,
        BUNDLED_LIST,
        format!(
            "from {from}, {days} days old; when directory.rns.recipes does not answer, find offers entries that may be gone"
        ),
        Some("update Coyote for a newer list"),
    ))
}

const SESSIONS: &str = "sessions seen";

fn sessions_seen(count: usize) -> Check {
    if count > 0 {
        return ok(
            SESSIONS,
            format!("{} seen", plural(count, "session", "sessions")),
        );
    }
    Check::new(
        CheckStatus::Warn,
        SESSIONS,
        "no other session seen yet; working alone is fine".to_string(),
        Some("check that the other session is on the same network and has the mesh on"),
    )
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
        return Check::new(
            CheckStatus::Warn,
            MAILBOX,
            detail,
            Some("check the addresses in `mesh.propagation_nodes`"),
        );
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
    Check::new(
        CheckStatus::Warn,
        MAILBOX,
        "no mailbox server seen; messages to people who are offline can't be held for them"
            .to_string(),
        Some("add one to `mesh.propagation_nodes`"),
    )
}

/// Everything `diagnose_person` judges about one other session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PersonFacts {
    /// `None` when the session is not in the table of sessions seen.
    pub row: Option<RowFacts>,
    /// The mesh service's answer to the one question asked of it: whether it holds a
    /// route to the session.
    pub path_known: bool,
    pub last_failure: Option<FailureFacts>,
    /// The background status card fetch stopped asking them: they refused it or let it go
    /// unanswered.
    pub refused_us: bool,
    /// How long ago you replied to their invite with `.mesh connect`, while they have not
    /// answered a request since.
    pub awaiting_reply: Option<Duration>,
}

/// What the table of sessions seen holds about the session, and the trust list's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowFacts {
    pub trust: Verdict,
    pub standing: IdentityStanding,
    pub compatibility: Compatibility,
    pub seen_ago: Duration,
    /// Unseen for `PEER_STALE_AFTER`, so it may have left without saying so.
    pub stale: bool,
    /// It said it was leaving.
    pub left: bool,
}

/// The last failed direct request to the session in this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailureFacts {
    pub kind: FailedContact,
    pub ago: Duration,
}

/// How long doctor waits on the mesh service's route table before it falls back to the
/// routes this node holds itself.
const ROUTE_READ_BUDGET: Duration = PATH_READ_BUDGET;

/// The facts `diagnose_person` reads about `destination`. Whether a route is known is the
/// one question asked of the local mesh service; the rest is the runtime's own state, all
/// copied before that question goes out. `None` when `destination` is not a full session
/// address or is this session's own.
pub(crate) async fn person_facts(runtime: &MeshRuntime, destination: &str) -> Option<PersonFacts> {
    let destination = canonical_hash(destination)?;
    if runtime.is_own_destination(&destination) {
        return None;
    }
    let now = SystemTime::now();
    let since = |then: SystemTime| now.duration_since(then).unwrap_or_default();
    let row = runtime.listed_peer(&destination).map(|row| {
        let trust = runtime.trust();
        let origin = decode_name_hash(&row.name_hash).zip(parse_hash(&row.identity_hash));
        RowFacts {
            trust: match origin {
                Some((name_hash, identity)) => {
                    trust.origin_verdict_at(&identity, &name_hash, now).verdict
                }
                // Older tables hold no name hash, so no collision can be judged.
                None => trust.authorize(&row.identity_hash, &destination),
            },
            standing: trust.identity_standing(&row.identity_hash),
            compatibility: row.compatibility,
            seen_ago: since(row.last_seen),
            stale: row.is_stale(now),
            left: row.left_at.is_some(),
        }
    });
    let last_failure = runtime
        .last_failure(&destination)
        .map(|failure| FailureFacts {
            kind: failure.kind,
            ago: since(failure.at),
        });
    let refused_us = runtime.card_cadence().is_refused(&destination);
    let awaiting_reply = runtime
        .pending_connect(&destination)
        .and_then(|record| record.created.time())
        .map(since);
    Some(PersonFacts {
        row,
        path_known: route_known(runtime, &destination).await,
        last_failure,
        refused_us,
        awaiting_reply,
    })
}

/// Whether a route to `destination` is held, with the mesh service's answer cut off at
/// `ROUTE_READ_BUDGET`; false once the node has stopped.
async fn route_known(runtime: &MeshRuntime, destination: &str) -> bool {
    let Ok(hash) = AddressHash::new_from_hex_string(destination) else {
        return false;
    };
    let Some(transport) = runtime.transport_handle().await else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + ROUTE_READ_BUDGET;
    runtime
        .routes(&transport)
        .routed_by(&[hash], deadline)
        .await
        .contains(&hash)
}

pub(crate) fn diagnose_person(facts: &PersonFacts) -> DoctorReport {
    let incompatible = facts
        .row
        .is_some_and(|row| row.compatibility != Compatibility::Compatible);
    let last_refused = facts
        .last_failure
        .is_some_and(|failure| failure.kind == FailedContact::Refused);
    let awaiting = facts.awaiting_reply.is_some();
    let last_asks_for_reply_code = awaiting
        && facts.last_failure.is_some_and(|failure| {
            matches!(
                failure.kind,
                FailedContact::NoAnswer | FailedContact::Refused
            )
        });
    let mut checks = vec![
        trust(facts.row.as_ref()),
        last_seen(facts.row.as_ref()),
        coyote_version(facts.row.as_ref()),
        reachable(facts.path_known),
        last_connection(facts.last_failure, incompatible, awaiting),
        refused_you(facts.refused_us, last_refused, awaiting),
    ];
    if awaiting {
        checks.push(awaiting_reply(!last_asks_for_reply_code));
    }
    DoctorReport { checks }
}

const ASK_FOR_TRUST: &str = "ask them to trust you with `.mesh access ask <who>`";

const TRUST: &str = "trust";

fn trust(row: Option<&RowFacts>) -> Check {
    let Some(row) = row else {
        return Check::new(
            CheckStatus::Warn,
            TRUST,
            "not seen yet, so their trust can't be checked".to_string(),
            None,
        );
    };
    let (detail, next_step) = match (row.trust.decision, row.trust.rule, row.standing) {
        (Decision::Allow, _, _) => return ok(TRUST, "you trust them".to_string()),
        (Decision::Refuse, Rule::DestinationDenied, _) => (
            "you blocked this session of theirs",
            "unblock it with `.mesh access unblock session <who>`",
        ),
        (Decision::Refuse, Rule::IdentityBlocked, _) => (
            "you blocked this user",
            "unblock them with `.mesh access unblock user <who>`",
        ),
        // The session may be someone else under the old name, so the advice must never be
        // to trust it. Short of a block, only a changed user ID refuses a user trusted for
        // every session.
        (Decision::Refuse, Rule::IdentityChanged, _)
        | (
            Decision::Refuse,
            _,
            IdentityStanding::Trusted {
                all_destinations: true,
            },
        ) => (
            "this session now belongs to a different user ID from the one you trusted",
            "check with them that they started over with a new user ID before you trust it again",
        ),
        (
            Decision::Refuse,
            _,
            IdentityStanding::Trusted {
                all_destinations: false,
            },
        ) => (
            "you trust another session of theirs, but not this one",
            "trust it with `.mesh access trust session <who>`",
        ),
        (Decision::Refuse, _, _) => (
            "you have not trusted them",
            "trust them with `.mesh access trust session <who>`",
        ),
    };
    Check::new(
        CheckStatus::Fail,
        TRUST,
        detail.to_string(),
        Some(next_step),
    )
}

const LAST_SEEN: &str = "last seen";

fn last_seen(row: Option<&RowFacts>) -> Check {
    let Some(row) = row else {
        return Check::new(
            CheckStatus::Fail,
            LAST_SEEN,
            "they have not been seen on this network".to_string(),
            Some("check that they are on the same network and have the mesh on"),
        );
    };
    let ago = elapsed_text(row.seen_ago);
    let detail = if row.left {
        format!("they said they were leaving; last seen {ago}")
    } else if row.stale {
        format!("last seen {ago}; they may have left")
    } else {
        return ok(LAST_SEEN, format!("last seen {ago}"));
    };
    Check::new(CheckStatus::Warn, LAST_SEEN, detail, None)
}

const COYOTE_VERSION_CHECK: &str = "Coyote version";

fn coyote_version(row: Option<&RowFacts>) -> Check {
    let Some(row) = row else {
        return Check::new(
            CheckStatus::Warn,
            COYOTE_VERSION_CHECK,
            "not seen yet, so their version can't be checked".to_string(),
            None,
        );
    };
    let Compatibility::Incompatible { found } = row.compatibility else {
        return ok(
            COYOTE_VERSION_CHECK,
            "your versions of Coyote can talk to each other".to_string(),
        );
    };
    let ours = if MESH_PROTOCOL_MIN_SUPPORTED == MESH_PROTOCOL_VERSION {
        MESH_PROTOCOL_VERSION.to_string()
    } else {
        format!("{MESH_PROTOCOL_MIN_SUPPORTED} to {MESH_PROTOCOL_VERSION}")
    };
    let next_step = if found > MESH_PROTOCOL_VERSION {
        "update your Coyote; theirs is newer"
    } else {
        "ask them to update their Coyote; theirs is older"
    };
    Check::new(
        CheckStatus::Fail,
        COYOTE_VERSION_CHECK,
        format!(
            "their Coyote speaks mesh protocol {found} and yours speaks {ours}, so nothing can be sent to them"
        ),
        Some(next_step),
    )
}

const REACHABLE: &str = "reachable";

fn reachable(path_known: bool) -> Check {
    if path_known {
        return ok(REACHABLE, "a route to them is known".to_string());
    }
    Check::new(
        CheckStatus::Warn,
        REACHABLE,
        "no route to them is known right now".to_string(),
        Some("wait until they are seen online, then check again"),
    )
}

const LAST_CONNECTION: &str = "last connection";

/// `incompatible` leaves a version refusal without a step of its own: the version check
/// already says which side has to update. `awaiting_reply` points an unanswered or
/// refused request at the reply code they have not accepted yet.
fn last_connection(
    failure: Option<FailureFacts>,
    incompatible: bool,
    awaiting_reply: bool,
) -> Check {
    let Some(FailureFacts { kind, ago }) = failure else {
        return ok(
            LAST_CONNECTION,
            "no request to them has failed since the mesh came on".to_string(),
        );
    };
    let ago = elapsed_text(ago);
    let (detail, next_step) = match kind {
        FailedContact::NoAnswer => (
            format!("no answer came back to the last request, {ago}"),
            Some(if awaiting_reply {
                REPLY_CODE_AGAIN
            } else {
                "try again in a minute"
            }),
        ),
        FailedContact::NoConnection => (
            format!("no connection to them came up for the last request, {ago}"),
            Some("check that they are on and have the mesh on"),
        ),
        FailedContact::Refused => (
            format!("they turned down the last request, {ago}"),
            Some(if awaiting_reply {
                REPLY_CODE_AGAIN
            } else {
                ASK_FOR_TRUST
            }),
        ),
        FailedContact::VersionRefused => (
            format!(
                "they turned down the last request, {ago}, because your versions of Coyote differ"
            ),
            (!incompatible).then_some("one of you needs to update Coyote"),
        ),
    };
    Check::new(CheckStatus::Warn, LAST_CONNECTION, detail, next_step)
}

const REFUSED_YOU: &str = "did they refuse you";

/// `last_refused` means the last connection check already asks them for trust, so this
/// one does not ask again. While `awaiting_reply`, the reply code is the step and another
/// check gives it, so this one gives none.
fn refused_you(refused_us: bool, last_refused: bool, awaiting_reply: bool) -> Check {
    if !refused_us {
        return ok(
            REFUSED_YOU,
            "they have not refused a request for their status card".to_string(),
        );
    }
    if last_refused {
        return Check::new(
            CheckStatus::Warn,
            REFUSED_YOU,
            "they also refused or did not answer a request for their status card".to_string(),
            None,
        );
    }
    Check::new(
        CheckStatus::Warn,
        REFUSED_YOU,
        "they refused or did not answer a request for their status card; they may not have trusted you yet"
            .to_string(),
        (!awaiting_reply).then_some(ASK_FOR_TRUST),
    )
}

/// How to get a reply code to a session that has not accepted it: doctor's step, and the
/// end of the warning or note a send, an unanswered ask or a failed fetch to that session
/// carries.
pub(crate) const REPLY_CODE_AGAIN: &str =
    "Send them the reply code again: `.mesh connect <code>` with their invite code shows it again.";

/// What follows the session's name in the warning a send, an unanswered ask or a failed
/// fetch to a session still holding your reply code carries.
pub(crate) fn reply_code_waiting_tail() -> String {
    format!(
        " has not accepted your reply code yet, so they cannot hear you and this will not reach them. {REPLY_CODE_AGAIN}"
    )
}

/// What follows the session's name in the note a send or a fetch the session turned down
/// carries while it still holds your reply code.
pub(crate) fn reply_code_refused_tail() -> String {
    format!(
        " has not accepted your reply code yet, so they turn down what you send. {REPLY_CODE_AGAIN}"
    )
}

/// `with_step` is false when the last connection check already gives the reply code step.
fn awaiting_reply(with_step: bool) -> Check {
    Check::new(
        CheckStatus::Warn,
        "reply code",
        "waiting for them to accept your reply code; it clears once you message or check on them"
            .to_string(),
        with_step.then_some(REPLY_CODE_AGAIN),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::service_restart::{ToolOutput, Unidentified};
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
            wider: WiderNetwork::Connected(vec!["Hub".to_string()]),
            bundled_list: Some((SystemTime::UNIX_EPOCH, 30)),
            answers: ServiceAnswer::Answered,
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

    fn wider_with(wider: WiderNetwork) -> Check {
        check(NodeFacts { wider, ..healthy() }, WIDER_NETWORK)
    }

    fn wider_shapes() -> [WiderNetwork; 6] {
        [
            WiderNetwork::OnlyThis,
            WiderNetwork::Connected(vec!["A".to_string()]),
            WiderNetwork::Connected(vec!["A".to_string(), "B".to_string()]),
            WiderNetwork::NoneConnected { added: 1 },
            WiderNetwork::NoneConnected { added: 2 },
            WiderNetwork::NotKnown,
        ]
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
        for wider in wider_shapes() {
            facts.push(running(NodeFacts { wider, ..healthy() }));
        }
        for bundled_list in [None, Some((SystemTime::UNIX_EPOCH, 181))] {
            facts.push(running(NodeFacts {
                bundled_list,
                ..healthy()
            }));
        }
        for answers in answer_shapes() {
            facts.push(running(NodeFacts {
                answers: answers.clone(),
                ..healthy()
            }));
            facts.push(running(NodeFacts {
                interfaces: vec![interface(lost())],
                answers,
                ..healthy()
            }));
        }
        facts
    }

    const LAUNCHD_RESTART: &str = "launchctl kickstart -k gui/501/com.coyote.rnsd";

    fn silent(holder: Option<Holder>, restart: Option<&str>) -> ServiceAnswer {
        ServiceAnswer::Silent {
            waited_secs: 4,
            holder,
            restart: restart.map(str::to_string),
        }
    }

    fn lxmd() -> Option<Holder> {
        Some(Holder {
            pid: 4242,
            program: "lxmd".to_string(),
        })
    }

    fn answer_shapes() -> [ServiceAnswer; 6] {
        [
            ServiceAnswer::NotAsked,
            ServiceAnswer::Answered,
            silent(None, None),
            silent(lxmd(), None),
            silent(None, Some(LAUNCHD_RESTART)),
            silent(lxmd(), Some(LAUNCHD_RESTART)),
        ]
    }

    fn verdict(decision: Decision, rule: Rule) -> Verdict {
        Verdict { decision, rule }
    }

    fn trusted_row() -> RowFacts {
        RowFacts {
            trust: verdict(Decision::Allow, Rule::DestinationTrusted),
            standing: IdentityStanding::Unknown,
            compatibility: Compatibility::Compatible,
            seen_ago: Duration::from_secs(5 * 60),
            stale: false,
            left: false,
        }
    }

    fn refused_row(rule: Rule, standing: IdentityStanding) -> RowFacts {
        RowFacts {
            trust: verdict(Decision::Refuse, rule),
            standing,
            ..trusted_row()
        }
    }

    fn reachable_person() -> PersonFacts {
        PersonFacts {
            row: Some(trusted_row()),
            path_known: true,
            last_failure: None,
            refused_us: false,
            awaiting_reply: None,
        }
    }

    fn failed(kind: FailedContact) -> Option<FailureFacts> {
        Some(FailureFacts {
            kind,
            ago: Duration::from_secs(2 * 60),
        })
    }

    fn person_check(facts: PersonFacts, what: &str) -> Check {
        diagnose_person(&facts)
            .checks
            .into_iter()
            .find(|check| check.what == what)
            .unwrap_or_else(|| panic!("no {what} check"))
    }

    fn incompatible_row(found: u16) -> RowFacts {
        RowFacts {
            compatibility: Compatibility::Incompatible { found },
            ..trusted_row()
        }
    }

    /// Every person-fact shape the rules tell apart, for the same invariants.
    fn every_person_shape() -> Vec<PersonFacts> {
        let rows = [
            None,
            Some(trusted_row()),
            Some(refused_row(
                Rule::DestinationDenied,
                IdentityStanding::Unknown,
            )),
            Some(refused_row(
                Rule::IdentityBlocked,
                IdentityStanding::Blocked,
            )),
            Some(refused_row(
                Rule::DefaultClosed,
                IdentityStanding::Trusted {
                    all_destinations: false,
                },
            )),
            Some(refused_row(Rule::DefaultClosed, IdentityStanding::Unknown)),
            Some(refused_row(
                Rule::IdentityChanged,
                IdentityStanding::Unknown,
            )),
            Some(refused_row(
                Rule::IdentityChanged,
                IdentityStanding::Trusted {
                    all_destinations: true,
                },
            )),
            Some(refused_row(
                Rule::DefaultClosed,
                IdentityStanding::Trusted {
                    all_destinations: true,
                },
            )),
            Some(RowFacts {
                stale: true,
                seen_ago: Duration::from_secs(3 * 3600),
                ..trusted_row()
            }),
            Some(RowFacts {
                left: true,
                ..trusted_row()
            }),
            Some(incompatible_row(0)),
            Some(incompatible_row(MESH_PROTOCOL_VERSION + 1)),
        ];
        let failures = [
            None,
            failed(FailedContact::NoAnswer),
            failed(FailedContact::NoConnection),
            failed(FailedContact::Refused),
            failed(FailedContact::VersionRefused),
        ];
        let mut facts = Vec::new();
        for row in rows {
            facts.push(PersonFacts {
                row,
                ..reachable_person()
            });
        }
        for last_failure in failures {
            facts.push(PersonFacts {
                last_failure,
                ..reachable_person()
            });
        }
        for (path_known, refused_us) in [(false, false), (true, true), (false, true)] {
            facts.push(PersonFacts {
                path_known,
                refused_us,
                ..reachable_person()
            });
        }
        facts.push(PersonFacts {
            row: Some(incompatible_row(0)),
            last_failure: failed(FailedContact::VersionRefused),
            ..reachable_person()
        });
        facts.push(PersonFacts {
            last_failure: failed(FailedContact::Refused),
            refused_us: true,
            ..reachable_person()
        });
        facts.push(PersonFacts {
            awaiting_reply: Some(Duration::from_secs(60)),
            ..reachable_person()
        });
        facts
    }

    fn every_check() -> Vec<Check> {
        let local = every_shape().into_iter().map(|facts| diagnose(&facts));
        let people = every_person_shape()
            .into_iter()
            .map(|facts| diagnose_person(&facts));
        local
            .chain(people)
            .flat_map(|report| report.checks)
            .collect()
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
                vec![Check::new(
                    CheckStatus::Fail,
                    "mesh on",
                    detail.to_string(),
                    Some(next_step),
                )]
            );
        }
    }

    #[test]
    fn a_running_mesh_runs_every_check_in_order() {
        let report = diagnose(&running(healthy()));
        let whats: Vec<_> = report.checks.iter().map(|check| check.what).collect();
        assert_eq!(
            whats,
            [
                "mesh on",
                CONNECTION,
                SERVICE_ANSWERS,
                SERVICE_REPORT,
                WIDER_NETWORK,
                SESSIONS,
                MAILBOX
            ]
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
    fn a_mesh_service_that_answers_passes() {
        assert_eq!(
            check(healthy(), SERVICE_ANSWERS),
            ok(SERVICE_ANSWERS, "the mesh service answers".to_string())
        );
    }

    #[test]
    fn a_silent_mesh_service_fails_naming_the_holder_and_the_restart_line() {
        let answers = |answers| {
            check(
                NodeFacts {
                    answers,
                    ..healthy()
                },
                SERVICE_ANSWERS,
            )
        };
        let silent_detail = "the mesh service is running but did not answer within 4 s; sessions on this machine may not reach each other";
        let held = format!(
            "{silent_detail}; it is waiting on `lxmd` (process 4242), which stopped talking to it"
        );
        assert_eq!(
            answers(silent(lxmd(), Some(LAUNCHD_RESTART))),
            Check {
                command: Some(LAUNCHD_RESTART.to_string()),
                ..Check::new(
                    CheckStatus::Fail,
                    SERVICE_ANSWERS,
                    held.clone(),
                    Some(
                        "restart the mesh service with the command below; sessions reconnect by themselves"
                    ),
                )
            }
        );
        assert_eq!(
            answers(silent(lxmd(), None)),
            Check::new(
                CheckStatus::Fail,
                SERVICE_ANSWERS,
                held,
                Some("restart the mesh service the way you started it"),
            )
        );
        assert_eq!(
            answers(silent(None, None)),
            Check::new(
                CheckStatus::Fail,
                SERVICE_ANSWERS,
                silent_detail.to_string(),
                Some("restart the mesh service the way you started it"),
            )
        );
    }

    #[test]
    fn the_answer_check_shows_only_when_asked_after_a_passing_connection() {
        let has_answer_check = |node| {
            diagnose(&running(node))
                .checks
                .iter()
                .any(|check| check.what == SERVICE_ANSWERS)
        };
        assert!(!has_answer_check(NodeFacts {
            answers: ServiceAnswer::NotAsked,
            ..healthy()
        }));
        for states in [
            vec![],
            vec![connecting(Some(DialAdvice::StartRnsd))],
            vec![connecting(Some(DialAdvice::Redialing))],
            vec![lost()],
        ] {
            assert!(
                !has_answer_check(NodeFacts {
                    interfaces: states.iter().cloned().map(interface).collect(),
                    answers: silent(lxmd(), Some(LAUNCHD_RESTART)),
                    ..healthy()
                }),
                "{states:?}"
            );
        }
    }

    const AGENT_DIR: &str = "/Users/ada/.reticulum";

    /// lsof sees lxmd holding the control port; launchd runs the agent with `agent_dir`,
    /// answering `launchctl print` after `delay`.
    struct LaunchdWithHolder {
        agent_dir: &'static str,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl ServiceTools for LaunchdWithHolder {
        async fn run(
            &self,
            program: &str,
            _args: &[&str],
            _env: &[(&str, &str)],
        ) -> std::io::Result<ToolOutput> {
            let stdout = match program {
                "id" => "501\n".to_string(),
                "lsof" => "p69060\ncPython\nf9\nn127.0.0.1:37429->127.0.0.1:50001\np4242\nclxmd\nf5\nn127.0.0.1:50001->127.0.0.1:37429\n".to_string(),
                "launchctl" => {
                    sleep(self.delay).await;
                    format!(
                        "gui/501/com.coyote.rnsd = {{\n\tstate = running\n\targuments = {{\n\t\t/usr/local/bin/rnsd\n\t\t--config\n\t\t{}\n\t}}\n}}\n",
                        self.agent_dir
                    )
                }
                other => panic!("unscripted tool: {other}"),
            };
            Ok(ToolOutput {
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    async fn silent_facts(delay: Duration, agent_dir: &'static str) -> ServiceAnswer {
        let tools = LaunchdWithHolder { agent_dir, delay };
        let endpoint = RpcEndpoint::Tcp(([127, 0, 0, 1], 37429).into());
        silent_service(
            &tools,
            Platform::MacOs,
            Some(&endpoint),
            Some(Path::new(AGENT_DIR)),
        )
        .await
    }

    #[tokio::test]
    async fn a_silent_service_run_by_the_agent_for_this_config_gets_its_restart_line() {
        assert_eq!(
            silent_facts(Duration::ZERO, AGENT_DIR).await,
            silent(lxmd(), Some(LAUNCHD_RESTART))
        );
    }

    async fn probed(script: &[Probe]) -> (Probe, usize) {
        let mut calls = 0;
        let probe = probe_with_retry(|| {
            calls += 1;
            std::future::ready(script[calls - 1])
        })
        .await;
        (probe, calls)
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_second_silence_is_silent() {
        assert_eq!(probed(&[Probe::Answered]).await, (Probe::Answered, 1));
        assert_eq!(probed(&[Probe::NotAsked]).await, (Probe::NotAsked, 1));
        let started = tokio::time::Instant::now();
        assert_eq!(
            probed(&[Probe::Silent, Probe::Answered]).await,
            (Probe::Answered, 2)
        );
        assert_eq!(started.elapsed(), RETRY_WAIT);
        assert_eq!(
            probed(&[Probe::Silent, Probe::NotAsked]).await,
            (Probe::NotAsked, 2)
        );
        assert_eq!(
            probed(&[Probe::Silent, Probe::Silent]).await,
            (Probe::Silent, 2)
        );
    }

    #[tokio::test]
    async fn an_agent_running_another_config_gives_no_command() {
        let tools = LaunchdWithHolder {
            agent_dir: "/Users/ada/other/.reticulum",
            delay: Duration::ZERO,
        };
        assert!(matches!(
            detect(
                &tools,
                Platform::MacOs,
                &Path::new(AGENT_DIR).join("config")
            )
            .await,
            Detection::NotFound(Unidentified::OtherConfig(_))
        ));
        assert_eq!(
            silent_facts(Duration::ZERO, "/Users/ada/other/.reticulum").await,
            silent(lxmd(), None)
        );
    }

    /// The probes and the lookup together keep the doctor under 10 s.
    #[tokio::test(start_paused = true)]
    async fn a_service_manager_slower_than_the_detect_budget_gives_no_command() {
        let started = tokio::time::Instant::now();
        let answer = silent_facts(Duration::from_secs(5), AGENT_DIR).await;
        let took = started.elapsed();
        assert_eq!(answer, silent(lxmd(), None));
        let probes = QUICK_RPC_BUDGET * 2 + RETRY_WAIT;
        assert!(probes + took < Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn a_mesh_service_that_has_not_reported_is_a_warning_with_nothing_to_do() {
        let check = report_with(None);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(check.detail, "the mesh service has not answered yet");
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
        let alone = report_with(reading(None, false));
        assert_eq!(
            alone.status,
            CheckStatus::Warn,
            "a mesh service looking for no machines nearby and with no relay reaches nobody"
        );
        assert_eq!(
            alone.detail,
            "the mesh service is not looking for machines on this network, and no relay is connected"
        );
        let check = report_with(reading(None, true));
        assert_eq!(check.status, CheckStatus::Ok);
        assert_eq!(
            check.detail,
            "not looking for machines on this network, and a relay is connected"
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
    fn a_trusted_session_seen_lately_passes_every_check_in_order() {
        let report = diagnose_person(&reachable_person());
        let whats: Vec<_> = report.checks.iter().map(|check| check.what).collect();
        assert_eq!(
            whats,
            [
                TRUST,
                LAST_SEEN,
                COYOTE_VERSION_CHECK,
                REACHABLE,
                LAST_CONNECTION,
                REFUSED_YOU
            ]
        );
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.status == CheckStatus::Ok),
            "{report:?}"
        );
        assert_eq!(report.checks[1].detail, "last seen 5m ago");
    }

    #[test]
    fn a_session_not_trusted_fails_and_names_the_command_that_fixes_it() {
        for (row, detail, next_step) in [
            (
                refused_row(Rule::DestinationDenied, IdentityStanding::Unknown),
                "you blocked this session of theirs",
                "unblock it with `.mesh access unblock session <who>`",
            ),
            (
                refused_row(Rule::IdentityBlocked, IdentityStanding::Blocked),
                "you blocked this user",
                "unblock them with `.mesh access unblock user <who>`",
            ),
            (
                refused_row(
                    Rule::DefaultClosed,
                    IdentityStanding::Trusted {
                        all_destinations: false,
                    },
                ),
                "you trust another session of theirs, but not this one",
                "trust it with `.mesh access trust session <who>`",
            ),
            (
                refused_row(Rule::DefaultClosed, IdentityStanding::Unknown),
                "you have not trusted them",
                "trust them with `.mesh access trust session <who>`",
            ),
        ] {
            let check = person_check(
                PersonFacts {
                    row: Some(row),
                    ..reachable_person()
                },
                TRUST,
            );
            assert_eq!(check.status, CheckStatus::Fail);
            assert_eq!(check.detail, detail);
            assert_eq!(check.next_step, Some(next_step));
        }
    }

    #[test]
    fn a_trusted_session_passes_the_trust_check_whatever_rule_allowed_it() {
        for rule in [Rule::DestinationTrusted, Rule::IdentityTrusted] {
            let check = person_check(
                PersonFacts {
                    row: Some(RowFacts {
                        trust: verdict(Decision::Allow, rule),
                        ..trusted_row()
                    }),
                    ..reachable_person()
                },
                TRUST,
            );
            assert_eq!(check.status, CheckStatus::Ok);
            assert_eq!(check.detail, "you trust them");
            assert_eq!(check.next_step, None);
        }
    }

    /// A session that now derives under another user ID may be someone else, so the
    /// advice never says to trust it.
    #[test]
    fn a_session_under_a_changed_user_id_fails_without_advising_trust() {
        for row in [
            refused_row(Rule::IdentityChanged, IdentityStanding::Unknown),
            refused_row(
                Rule::IdentityChanged,
                IdentityStanding::Trusted {
                    all_destinations: false,
                },
            ),
            refused_row(
                Rule::IdentityChanged,
                IdentityStanding::Trusted {
                    all_destinations: true,
                },
            ),
            refused_row(
                Rule::DefaultClosed,
                IdentityStanding::Trusted {
                    all_destinations: true,
                },
            ),
        ] {
            let check = person_check(
                PersonFacts {
                    row: Some(row),
                    ..reachable_person()
                },
                TRUST,
            );
            assert_eq!(check.status, CheckStatus::Fail, "{row:?}");
            assert_eq!(
                check.detail,
                "this session now belongs to a different user ID from the one you trusted"
            );
            assert_eq!(
                check.next_step,
                Some(
                    "check with them that they started over with a new user ID before you trust it again"
                )
            );
        }
    }

    #[test]
    fn a_session_never_seen_fails_last_seen_and_only_warns_on_trust() {
        let unseen = PersonFacts {
            row: None,
            ..reachable_person()
        };
        let trust = person_check(unseen, TRUST);
        assert_eq!(trust.status, CheckStatus::Warn);
        assert_eq!(
            trust.detail,
            "not seen yet, so their trust can't be checked"
        );
        let seen = person_check(unseen, LAST_SEEN);
        assert_eq!(seen.status, CheckStatus::Fail);
        assert_eq!(
            seen.next_step,
            Some("check that they are on the same network and have the mesh on")
        );
    }

    #[test]
    fn a_session_unseen_for_a_while_or_that_left_is_a_warning() {
        let stale = person_check(
            PersonFacts {
                row: Some(RowFacts {
                    stale: true,
                    seen_ago: Duration::from_secs(3 * 3600),
                    ..trusted_row()
                }),
                ..reachable_person()
            },
            LAST_SEEN,
        );
        assert_eq!(stale.status, CheckStatus::Warn);
        assert_eq!(stale.detail, "last seen 3h ago; they may have left");
        let left = person_check(
            PersonFacts {
                row: Some(RowFacts {
                    left: true,
                    ..trusted_row()
                }),
                ..reachable_person()
            },
            LAST_SEEN,
        );
        assert_eq!(left.status, CheckStatus::Warn);
        assert_eq!(left.detail, "they said they were leaving; last seen 5m ago");
    }

    #[test]
    fn no_known_route_is_a_warning_with_a_next_step() {
        let check = person_check(
            PersonFacts {
                path_known: false,
                ..reachable_person()
            },
            REACHABLE,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(check.detail, "no route to them is known right now");
        assert!(check.next_step.is_some());
    }

    #[test]
    fn a_failed_request_warns_with_its_age_and_a_step_for_how_it_failed() {
        for (kind, detail, next_step) in [
            (
                FailedContact::NoAnswer,
                "no answer came back to the last request, 2m ago",
                "try again in a minute",
            ),
            (
                FailedContact::NoConnection,
                "no connection to them came up for the last request, 2m ago",
                "check that they are on and have the mesh on",
            ),
            (
                FailedContact::Refused,
                "they turned down the last request, 2m ago",
                "ask them to trust you with `.mesh access ask <who>`",
            ),
            (
                FailedContact::VersionRefused,
                "they turned down the last request, 2m ago, because your versions of Coyote differ",
                "one of you needs to update Coyote",
            ),
        ] {
            let check = person_check(
                PersonFacts {
                    last_failure: failed(kind),
                    ..reachable_person()
                },
                LAST_CONNECTION,
            );
            assert_eq!(check.status, CheckStatus::Warn);
            assert_eq!(check.detail, detail);
            assert_eq!(check.next_step, Some(next_step));
        }
    }

    #[test]
    fn a_refused_status_card_says_they_may_not_have_trusted_you_yet() {
        let check = person_check(
            PersonFacts {
                refused_us: true,
                ..reachable_person()
            },
            REFUSED_YOU,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check.detail.ends_with("they may not have trusted you yet"),
            "{check:?}"
        );
        assert_eq!(check.next_step, Some(ASK_FOR_TRUST));
    }

    #[test]
    fn an_unseen_session_has_no_version_to_check() {
        let check = person_check(
            PersonFacts {
                row: None,
                ..reachable_person()
            },
            COYOTE_VERSION_CHECK,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            check.detail,
            "not seen yet, so their version can't be checked"
        );
        assert_eq!(check.next_step, None);
        let compatible = person_check(reachable_person(), COYOTE_VERSION_CHECK);
        assert_eq!(compatible.status, CheckStatus::Ok);
    }

    #[test]
    fn an_incompatible_row_fails_with_the_side_that_must_update() {
        for (found, next_step) in [
            (2, "update your Coyote; theirs is newer"),
            (0, "ask them to update their Coyote; theirs is older"),
        ] {
            let check = person_check(
                PersonFacts {
                    row: Some(incompatible_row(found)),
                    ..reachable_person()
                },
                COYOTE_VERSION_CHECK,
            );
            assert_eq!(check.status, CheckStatus::Fail);
            assert_eq!(
                check.detail,
                format!(
                    "their Coyote speaks mesh protocol {found} and yours speaks 1, so nothing can be sent to them"
                )
            );
            assert_eq!(check.next_step, Some(next_step));
        }
    }

    #[test]
    fn a_version_refusal_already_explained_carries_no_second_step() {
        let check = person_check(
            PersonFacts {
                row: Some(incompatible_row(2)),
                last_failure: failed(FailedContact::VersionRefused),
                ..reachable_person()
            },
            LAST_CONNECTION,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            check.detail,
            "they turned down the last request, 2m ago, because your versions of Coyote differ"
        );
        assert_eq!(check.next_step, None);
    }

    #[test]
    fn a_refused_card_after_a_refused_request_gives_the_trust_step_once() {
        let report = diagnose_person(&PersonFacts {
            last_failure: failed(FailedContact::Refused),
            refused_us: true,
            ..reachable_person()
        });
        let asks = report
            .checks
            .iter()
            .filter(|check| check.next_step == Some(ASK_FOR_TRUST))
            .count();
        assert_eq!(asks, 1, "{report:?}");
        let refused = report
            .checks
            .iter()
            .find(|check| check.what == REFUSED_YOU)
            .unwrap();
        assert_eq!(refused.status, CheckStatus::Warn);
        assert_eq!(
            refused.detail,
            "they also refused or did not answer a request for their status card"
        );
        assert_eq!(refused.next_step, None);
    }

    #[test]
    fn a_reply_code_still_waiting_warns_with_how_to_send_it_again() {
        let check = person_check(
            PersonFacts {
                awaiting_reply: Some(Duration::from_secs(5 * 60)),
                ..reachable_person()
            },
            "reply code",
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            check.detail,
            "waiting for them to accept your reply code; it clears once you message or check on them"
        );
        assert_eq!(
            check.next_step,
            Some(
                "Send them the reply code again: `.mesh connect <code>` with their invite code shows it again."
            )
        );
    }

    #[test]
    fn no_reply_code_check_shows_while_none_is_waiting() {
        let report = diagnose_person(&reachable_person());
        assert!(
            report.checks.iter().all(|check| check.what != "reply code"),
            "{report:?}"
        );
    }

    #[test]
    fn an_unanswered_request_while_a_reply_code_waits_says_to_send_the_code_again() {
        let reply_step = "Send them the reply code again: `.mesh connect <code>` with their invite code shows it again.";
        let waiting = person_check(
            PersonFacts {
                last_failure: failed(FailedContact::NoAnswer),
                awaiting_reply: Some(Duration::from_secs(5 * 60)),
                ..reachable_person()
            },
            LAST_CONNECTION,
        );
        assert_eq!(waiting.next_step, Some(reply_step));

        let not_waiting = person_check(
            PersonFacts {
                last_failure: failed(FailedContact::NoAnswer),
                ..reachable_person()
            },
            LAST_CONNECTION,
        );
        assert_eq!(not_waiting.next_step, Some("try again in a minute"));

        let refused_while_waiting = person_check(
            PersonFacts {
                last_failure: failed(FailedContact::Refused),
                awaiting_reply: Some(Duration::from_secs(5 * 60)),
                ..reachable_person()
            },
            LAST_CONNECTION,
        );
        assert_eq!(refused_while_waiting.next_step, Some(reply_step));

        let refused_not_waiting = person_check(
            PersonFacts {
                last_failure: failed(FailedContact::Refused),
                ..reachable_person()
            },
            LAST_CONNECTION,
        );
        assert_eq!(refused_not_waiting.next_step, Some(ASK_FOR_TRUST));
    }

    #[test]
    fn a_refused_card_while_a_reply_code_waits_leaves_the_step_to_the_reply_code_check() {
        let waiting = person_check(
            PersonFacts {
                refused_us: true,
                awaiting_reply: Some(Duration::from_secs(5 * 60)),
                ..reachable_person()
            },
            REFUSED_YOU,
        );
        assert_eq!(
            waiting.detail,
            "they refused or did not answer a request for their status card; they may not have trusted you yet"
        );
        assert_eq!(waiting.next_step, None);

        let not_waiting = person_check(
            PersonFacts {
                refused_us: true,
                ..reachable_person()
            },
            REFUSED_YOU,
        );
        assert_eq!(not_waiting.next_step, Some(ASK_FOR_TRUST));
    }

    #[test]
    fn the_reply_code_step_shows_once_whatever_else_failed() {
        let failures = [
            None,
            failed(FailedContact::NoAnswer),
            failed(FailedContact::NoConnection),
            failed(FailedContact::Refused),
            failed(FailedContact::VersionRefused),
        ];
        for last_failure in failures {
            for refused_us in [false, true] {
                for awaiting in [false, true] {
                    let report = diagnose_person(&PersonFacts {
                        last_failure,
                        refused_us,
                        awaiting_reply: awaiting.then_some(Duration::from_secs(5 * 60)),
                        ..reachable_person()
                    });
                    let shown: usize = report
                        .checks
                        .iter()
                        .map(|check| {
                            check.detail.matches(REPLY_CODE_AGAIN).count()
                                + usize::from(check.next_step == Some(REPLY_CODE_AGAIN))
                        })
                        .sum();
                    assert_eq!(
                        shown,
                        usize::from(awaiting),
                        "{last_failure:?} refused_us={refused_us} awaiting={awaiting}: {report:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_failure_says_what_to_do_and_only_a_pass_reaching_less_than_it_could_does() {
        for check in every_check() {
            match check.status {
                CheckStatus::Ok if check.what == WIDER_NETWORK => {}
                CheckStatus::Ok => assert_eq!(check.next_step, None, "{check:?}"),
                CheckStatus::Fail => assert!(check.next_step.is_some(), "{check:?}"),
                CheckStatus::Warn => {}
            }
        }
    }

    /// The source scan reads literals only, so the sentences built at run time are
    /// matched against the glossary here.
    #[test]
    fn every_built_sentence_keeps_to_the_glossary() {
        for check in every_check() {
            // `command` is skipped: it is machine text the user pastes at a shell and must
            // name programs exactly, so it may hold a retired term such as `rnsd`.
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

    #[tokio::test]
    async fn a_session_without_a_runtime_has_no_node_facts() {
        assert_eq!(
            local_facts(None, true, Some(WiderNetwork::NotKnown)).await,
            LocalFacts {
                enabled_in_config: true,
                node: None,
            }
        );
    }

    #[test]
    fn the_wider_network_passes_when_an_added_entry_is_connected_or_none_was_added() {
        assert_eq!(
            wider_with(WiderNetwork::Connected(vec![
                "A".to_string(),
                "B".to_string()
            ])),
            ok(WIDER_NETWORK, "connected through 'A' and 'B'".to_string())
        );
        assert_eq!(
            wider_with(WiderNetwork::OnlyThis),
            Check::new(
                CheckStatus::Ok,
                WIDER_NETWORK,
                "only this network; Coyote has not added a public entry".to_string(),
                Some("run `.mesh network find` to reach sessions beyond this network"),
            )
        );
    }

    #[test]
    fn the_wider_network_warns_when_no_added_entry_is_connected_or_nothing_answered() {
        let step = Some(
            "`.mesh network list` shows each one; an entry may be down or a firewall may block it",
        );
        for (added, detail) in [
            (1, "1 public entry added, none connected"),
            (2, "2 public entries added, none connected"),
        ] {
            assert_eq!(
                wider_with(WiderNetwork::NoneConnected { added }),
                Check::new(CheckStatus::Warn, WIDER_NETWORK, detail.to_string(), step)
            );
        }
        assert_eq!(
            wider_with(WiderNetwork::NotKnown),
            Check::new(
                CheckStatus::Warn,
                WIDER_NETWORK,
                "the mesh service did not answer, so Coyote cannot tell".to_string(),
                None,
            )
        );
    }

    #[test]
    fn the_list_shipped_with_coyote_is_a_warning_only_past_180_days() {
        let fetched = SystemTime::UNIX_EPOCH + Duration::from_secs(20_000 * 86_400);
        let report = |bundled_list| {
            diagnose(&running(NodeFacts {
                bundled_list,
                ..healthy()
            }))
            .checks
        };
        for quiet in [None, Some((fetched, 0)), Some((fetched, 180))] {
            assert!(
                report(quiet).iter().all(|check| check.what != BUNDLED_LIST),
                "{quiet:?}"
            );
        }
        let checks = report(Some((fetched, 181)));
        assert_eq!(
            checks[5],
            Check::new(
                CheckStatus::Warn,
                BUNDLED_LIST,
                "from 2024-10-04, 181 days old; when directory.rns.recipes does not answer, find offers entries that may be gone".to_string(),
                Some("update Coyote for a newer list"),
            )
        );
        assert_eq!(checks[4].what, WIDER_NETWORK);
    }
}

#[cfg(all(test, unix))]
mod node_facts_tests {
    use super::*;
    use crate::mesh::message::{OutboundPeer, PeerKind, to_request_body, unix_now};
    use crate::mesh::request::MESSAGE_PATH;
    use crate::mesh::test_support::{
        BesideHungRnsd, FakeRnsd, TempDir, TestNode, beside_a_stub_that_does_not_know_it,
        derived_sighting, loopback_relay,
    };
    use crate::mesh::{MeshSlot, NodeOptions, PEER_TTL, RequestOptions};
    use std::sync::Arc;

    async fn stop(runtime: &Arc<MeshRuntime>) {
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
    }

    fn short_wait() -> RequestOptions {
        RequestOptions {
            request_timeout: Duration::from_secs(2),
            link_timeout: Duration::from_secs(2),
            ..RequestOptions::default()
        }
    }

    fn message_body() -> rmpv::Value {
        let message = OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap();
        to_request_body(&message, unix_now())
    }

    async fn last_failure_kind(runtime: &MeshRuntime, destination: &str) -> Option<FailedContact> {
        person_facts(runtime, destination)
            .await
            .expect("a full session address of another session")
            .last_failure
            .map(|failure| failure.kind)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fresh_node_has_no_reading_no_sessions_and_no_mailbox_server() {
        let (addr, relay, _) = loopback_relay().await;
        let rnsd = FakeRnsd::holding(Vec::new()).await;
        let rnsd_dir = TempDir::new("doctor-fresh-rnsd");
        let node = TestNode::new("doctor-fresh")
            .rnsd_port(addr.port())
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .start()
            .await;

        let now = SystemTime::now();
        let facts = node_facts(
            &node.runtime,
            now,
            WiderNetwork::NotKnown,
            ServiceAnswer::NotAsked,
        );

        assert!(
            facts
                .interfaces
                .iter()
                .any(|status| status.state == InterfaceState::Connected),
            "{facts:?}"
        );
        assert_eq!(facts.service_reading, None);
        assert_eq!(facts.sessions_seen, 0);
        assert_eq!(facts.mailbox, MailboxFacts::default());
        assert_eq!(facts.wider, WiderNetwork::NotKnown);
        let fetched = bundled_fetched_at().unwrap();
        let days = now.duration_since(fetched).unwrap().as_secs() / 86_400;
        assert_eq!(facts.bundled_list, Some((fetched, days)));
        stop(&node.runtime).await;
        relay.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mesh_service_that_answers_the_probe_is_answered() {
        let (addr, relay, _) = loopback_relay().await;
        let rnsd = FakeRnsd::holding(Vec::new()).await;
        let rnsd_dir = TempDir::new("doctor-answers-rnsd");
        let node = TestNode::new("doctor-answers")
            .rnsd_port(addr.port())
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .start()
            .await;

        let facts = local_facts(Some(&node.runtime), true, None).await;

        assert_eq!(facts.node.unwrap().answers, ServiceAnswer::Answered);
        stop(&node.runtime).await;
        relay.abort();
    }

    /// `.mesh people list` still shows a stale row, so only a row the sweep is due to
    /// drop is left out of the count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_seen_leaves_out_rows_past_the_peer_ttl() {
        let (addr, relay, _) = loopback_relay().await;
        let node = TestNode::new("doctor-sessions-ttl")
            .rnsd_port(addr.port())
            .start()
            .await;
        let now = SystemTime::now();
        let peers = node.runtime.peers();
        peers.observe(
            derived_sighting("doctor-expired", None),
            now - PEER_TTL - Duration::from_secs(60),
        );
        peers.observe(
            derived_sighting("doctor-stale", None),
            now - PEER_TTL + Duration::from_secs(60),
        );
        peers.observe(derived_sighting("doctor-fresh", None), now);
        assert_eq!(node.runtime.listed_peers().len(), 3);

        assert_eq!(
            node_facts(
                &node.runtime,
                now,
                WiderNetwork::OnlyThis,
                ServiceAnswer::NotAsked
            )
            .sessions_seen,
            2
        );
        stop(&node.runtime).await;
        relay.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn person_facts_read_the_row_and_the_route_and_refuse_this_sessions_own() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("doctor-person").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();

        let facts = person_facts(runtime, &to.to_ascii_uppercase())
            .await
            .unwrap();

        let row = facts.row.expect("the stub is in the table");
        assert_eq!(row.trust.decision, Decision::Allow);
        assert!(!row.stale && !row.left, "{row:?}");
        assert!(facts.path_known);
        assert_eq!(facts.last_failure, None);
        assert!(!facts.refused_us);
        let own = runtime.current_destination_hash();
        assert_eq!(person_facts(runtime, &own).await, None);
        assert_eq!(person_facts(runtime, "abcd").await, None);
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }

    /// A mesh service that takes the question and never answers costs doctor one read
    /// budget, and the route this node holds itself still counts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mesh_service_that_never_answers_holds_person_facts_to_one_read_budget() {
        let beside = BesideHungRnsd::start("doctor-hung-rnsd").await;
        let to = beside.stub.destination_hex();

        let started = tokio::time::Instant::now();
        let facts = person_facts(&beside.node.runtime, &to).await.unwrap();
        let took = started.elapsed();

        assert!(facts.path_known, "{facts:?}");
        assert!(
            took < ROUTE_READ_BUDGET + Duration::from_millis(500),
            "person_facts waited past its budget: {took:?}"
        );
        beside.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn person_facts_read_an_incompatible_mark() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("doctor-version").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        runtime.peers().mark_incompatible(&to, 7);

        let row = person_facts(runtime, &to)
            .await
            .unwrap()
            .row
            .expect("the stub is in the table");

        assert_eq!(row.compatibility, Compatibility::Incompatible { found: 7 });
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_whose_connection_never_comes_up_is_kept_as_no_connection() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("doctor-no-link").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        stub.stop().await;

        let outcome = runtime
            .request_without_recovery(&desc, MESSAGE_PATH, message_body(), short_wait())
            .await;

        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            last_failure_kind(runtime, &to).await,
            Some(FailedContact::NoConnection)
        );
        assert!(slot.stop().await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unanswered_request_is_kept_until_the_next_one_is_answered() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("doctor-cleared").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();

        let unanswered = runtime
            .request_without_recovery(&desc, MESSAGE_PATH, message_body(), short_wait())
            .await;
        assert!(unanswered.is_err(), "{unanswered:?}");
        assert_eq!(
            last_failure_kind(runtime, &to).await,
            Some(FailedContact::NoAnswer)
        );

        stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
        runtime
            .request_without_recovery(&desc, MESSAGE_PATH, message_body(), short_wait())
            .await
            .unwrap();

        assert_eq!(last_failure_kind(runtime, &to).await, None);
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}
