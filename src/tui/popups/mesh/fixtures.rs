//! Made-up mesh states for the area's screen tests.

use super::view::{
    Activity, AddedEntry, AnsweredBy, BudgetOverrides, Card, Disposition, DownloadId, Downloaded,
    EntryState, Envoy, EnvoyMemory, GrantFacts, Invite, InviteScope, KeptOut, Me, MeshView,
    MessageId, MessageKind, Network, NetworkEntry, ParamDescriptor, ParamType, PeerKind,
    PeerMessage, Person, PersonWork, Presence, ProfileDescriptor, ProfileScope, Received,
    ReplyDisposition, Repo, Request, RequestKey, RequestKind, Sent, SentBy, SentKind, SentState,
    Session, SessionId, ShareKind, ShareLayer, ShareRule, ShareWith, Shares, Standing,
    SteerProgress, SteerReview, Steering, SteeringView, TaskSent, TaskState, TasksHere,
    ThisSession, Todo, UserId, Why, WorkGrant, WorkOffer, WorkView, Worker, builtin_denies,
    parse_hash, settings_of,
};
use crate::config::SteeringSource;
use crate::config::mesh_config::{MeshBrief, MeshConfig};
use crate::repl::mesh::WorkFacts;
use crate::worker::owner::{
    CardListing, GrantRow, LiveLimit, ProfileRow, QueueRow, RequesterLoad, UNLIMITED_GROUP_LIMIT,
};
use crate::worker::requester_group;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 2026-12-22T14:00:00Z, a Tuesday: every time in the fixtures is set from it.
pub(crate) const NOW_SECS: u64 = 1_797_948_000;

/// Each user's identity hash; one shown in full on a screen is used whole, the rest
/// repeat the eight characters the screens show.
const USERS: [(&str, &str); 8] = [
    ("you", "6d3e8a14"),
    ("Maki", "3f9a1c2e"),
    ("Bea", "c41d77a0e9b3f21c6d08a5b7e4c19d32"),
    ("Jo", "7d20e5a1c0ffee12ab34cd56ef7890a1"),
    ("9e04b1f7", "9e04b1f7"),
    ("b10c4ed0", "b10c4ed0"),
    ("Alex", "7d1a08e3"),
    // Sends this node's worker tasks, though the view lists no session of theirs.
    ("5a17c0de", "5a17c0de"),
];

/// Each session's destination hash, padded the same way.
const SESSIONS: [(&str, &str); 10] = [
    ("parser-fix", "f0c3b7a2"),
    ("docs-rewrite", "d0c5e7b1"),
    ("ephemeris", "a71c04d2"),
    ("review", "5be0e913"),
    ("laptop", "88f2b0c49a1d3e7f0c55b2a8d6e41f90"),
    ("build-bot", "e2c9f3105a7c19be04d27f33aa01c9d8"),
    ("2d6c88e1", "2d6c88e1"),
    ("0bad5e55", "0bad5e55"),
    ("main", "9c2e51a7"),
    // A session of Maki's the view no longer lists, which a sent task went to.
    ("retired", "4e7a2c91"),
];

pub(crate) fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(NOW_SECS)
}

fn ago(minutes: u64) -> SystemTime {
    now() - Duration::from_secs(minutes * 60)
}

fn full(hash: &str) -> String {
    if hash.len() == 32 {
        hash.to_string()
    } else {
        hash.repeat(4)
    }
}

fn hash_of(table: &[(&str, &str)], name: &str) -> String {
    table
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, hash)| full(hash))
        .unwrap_or_else(|| panic!("no fixture is named {name}"))
}

/// The session the fixtures call `name`; panics on a name they do not have.
pub(crate) fn session_id(name: &str) -> SessionId {
    SessionId::new(&hash_of(&SESSIONS, name))
}

/// The user the fixtures call `name`; panics on a name they do not have.
pub(crate) fn user_id(name: &str) -> UserId {
    UserId::new(&hash_of(&USERS, name))
}

/// The mesh as the screens draw it: on, four sessions online, three requests waiting.
pub(crate) fn view() -> MeshView {
    MeshView {
        on: true,
        me: me(),
        people: people(),
        received: received(),
        requests: requests(),
        sent: sent(),
        shares: shares(),
        ..MeshView::default()
    }
}

/// `view()` as `edit` leaves it, for a test that needs one thing different.
pub(crate) fn view_with(edit: impl FnOnce(&mut MeshView)) -> MeshView {
    let mut view = view();
    edit(&mut view);
    view
}

/// `view()` with steering in use: Maki may steer you at your default bound, Maki's
/// review session is kept out in every session of yours, Maki's question is a steer
/// handed to your model, two steers were settled in the past week, and ephemeris's
/// card is pinned.
pub(crate) fn steer_view() -> MeshView {
    view_with(|view| {
        let maki = user_id("Maki");
        view.pinned = vec![session_id("ephemeris")];
        for session in view
            .people
            .iter_mut()
            .flat_map(|person| &mut person.sessions)
        {
            if session.id == session_id("review") {
                session.kept_out = Some(KeptOut::EverySession);
            }
        }
        for request in &mut view.requests {
            if request.key == RequestKey::Inbound(MessageId::new("q3")) {
                request.steer = Some(SteerProgress::Handed);
            }
        }
        let settled =
            |text: &str, answer: &str, by: AnsweredBy, settled: &str, minutes| SteerReview {
                from: session_id("ephemeris"),
                user: maki.clone(),
                text: text.to_string(),
                answer: answer.to_string(),
                settled_at: ago(minutes),
                answered_by: by,
                disposition: Disposition::Answered,
                settled: settled.to_string(),
            };
        view.steering = Steering {
            enabled: true,
            session: SteeringView {
                switch_on: true,
                capable: true,
                autonomous: false,
                autonomous_source: SteeringSource::Config,
                model_can_steer: true,
                model: "openai:gpt-4o".to_string(),
                session_exclusions: Default::default(),
            },
            open: 1,
            grants: [(
                maki.clone(),
                GrantFacts {
                    bound_text: "6 per hour (your default)".to_string(),
                    granted_at: ago(2 * 24 * 60),
                },
            )]
            .into(),
            settled: vec![
                settled(
                    "Skip the flaky test?",
                    "Yes, skip it until the retry fix lands.",
                    AnsweredBy::Owner,
                    "answered by you",
                    29 * 60,
                ),
                settled(
                    "Pin the CI image?",
                    "Yes, pin it to 1.82 for now. I've noted it in the parser-fix plan \
                     and will unpin once the retry fix lands.",
                    AnsweredBy::Model,
                    "answered by your model",
                    22 * 60 - 5,
                ),
            ],
            settled_refusal: None,
        };
    })
}

pub(crate) fn off() -> MeshView {
    MeshView {
        on: false,
        me: Me {
            this: None,
            envoy: Envoy::default(),
            settings: settings_of(&MeshConfig::default()),
        },
        ..MeshView::default()
    }
}

fn param(name: &str, kind: ParamType, required: bool) -> ParamDescriptor {
    ParamDescriptor {
        name: name.to_string(),
        kind,
        required,
        max_chars: None,
        values: None,
        pattern: false,
    }
}

fn review_pr_params() -> Vec<ParamDescriptor> {
    vec![
        param("pr", ParamType::Uint, true),
        param("repo", ParamType::Str, true),
        param("model", ParamType::Str, false),
    ]
}

fn run_tests_params() -> Vec<ParamDescriptor> {
    vec![param("suite", ParamType::Str, true)]
}

fn named(names: &[&str]) -> ProfileScope {
    ProfileScope::Named(names.iter().map(|name| name.to_string()).collect())
}

/// Maki's grant in `work_view()`.
pub(crate) fn maki_work_grant() -> WorkGrant {
    WorkGrant::new(
        named(&["review-pr", "run-tests"]),
        BudgetOverrides {
            concurrency: Some(2),
            max_tokens_per_day: Some(50_000),
            run_timeout_secs: Some(1200),
            ..BudgetOverrides::default()
        },
        None,
        None,
        ago(3 * 24 * 60),
    )
}

/// Jo's grant in `work_view()`.
pub(crate) fn jo_work_grant() -> WorkGrant {
    WorkGrant::new(
        named(&["review-pr"]),
        BudgetOverrides::default(),
        None,
        None,
        ago(24 * 60),
    )
}

/// What ephemeris's card offers in `work_view()`.
pub(crate) fn work_offer() -> WorkOffer {
    WorkOffer {
        profiles: vec![
            ProfileDescriptor {
                name: "review-pr".to_string(),
                default: true,
                params: Some(review_pr_params()),
            },
            ProfileDescriptor {
                name: "run-tests".to_string(),
                default: false,
                params: Some(run_tests_params()),
            },
        ],
    }
}

/// `view()` with this node taking work: three profiles, review-pr the default. Maki
/// holds a grant for review-pr and run-tests whose run group allows 3 at once, and
/// ephemeris's card offers Maki both; Jo holds a grant for review-pr that is inert
/// because Jo's session is not trusted; nobody else holds one. Maki's review session
/// answered with a card that offers no work. This session sent tasks in every state,
/// one to a session of Maki's the view no longer lists, and the worker here holds
/// tasks in every queued or running state for Maki, Bea and a requester the view
/// does not list.
pub(crate) fn work_view() -> MeshView {
    view_with(|view| {
        let maki_grant = maki_work_grant();
        let jo_grant = jo_work_grant();
        let inert = Why::DestinationNotTrusted;

        let mut people: HashMap<UserId, PersonWork> = view
            .people
            .iter()
            .filter(|person| person.id != user_id("you"))
            .map(|person| {
                let work = PersonWork {
                    facts: WorkFacts {
                        line: "work: none".to_string(),
                        grant: None,
                        inert: None,
                    },
                    live: LiveLimit::Unknown,
                    group: requester_group(&parse_hash(person.id.as_str()).unwrap()),
                };
                (person.id.clone(), work)
            })
            .collect();
        let maki = people.get_mut(&user_id("Maki")).unwrap();
        maki.facts = WorkFacts {
            line: "work: granted (review-pr, run-tests)".to_string(),
            grant: Some(maki_grant.clone()),
            inert: None,
        };
        maki.live = LiveLimit::Number(3);
        people.get_mut(&user_id("Jo")).unwrap().facts = WorkFacts {
            line: format!("work: granted, inert: {}", inert.text()),
            grant: Some(jo_grant.clone()),
            inert: Some(inert),
        };

        let row = |name: &str, default, params| ProfileRow {
            name: name.to_string(),
            default,
            params: Some(params),
            card: CardListing::WithParams,
        };
        let grant_row = |name: &str, grant: WorkGrant, inert| GrantRow {
            identity: user_id(name).as_str().to_string(),
            holder: name.to_string(),
            grant,
            inert,
        };
        view.work = WorkView {
            worker: Worker {
                enabled: true,
                default_profile: Some("review-pr".to_string()),
            },
            profiles: Ok(vec![
                row("review-pr", true, review_pr_params()),
                row("run-tests", false, run_tests_params()),
                row("docs-build", false, Vec::new()),
            ]),
            grants: vec![
                grant_row("Maki", maki_grant, None),
                grant_row("Jo", jo_grant, Some(inert)),
            ],
            people,
        };

        let offer = work_offer();
        for session in view
            .people
            .iter_mut()
            .flat_map(|person| &mut person.sessions)
        {
            if session.id == session_id("ephemeris") {
                let card = session.card.as_mut().unwrap();
                card.work = Some(offer.clone());
            } else if session.id == session_id("review") {
                session.card = Some(Card {
                    activity: Activity::Idle,
                    since: None,
                    objective: None,
                    repo: None,
                    todo: None,
                    about: None,
                    served_at: Some(ago(180)),
                    work: None,
                });
            }
        }
        view.tasks_sent = tasks_sent();
        view.tasks_here = tasks_here();
    })
}

fn task_sent(id: &str, worker: &str, to: &str, state: TaskState, minutes: u64) -> TaskSent {
    TaskSent {
        id: id.to_string(),
        worker: user_id(worker),
        to: session_id(to),
        profile: Some("review-pr".to_string()),
        state,
        sent_by: SentBy::Human,
        at: ago(minutes),
        question: String::new(),
        reply: None,
        last_notice: "-".to_string(),
        reply_entry: None,
        new: false,
    }
}

/// What Maki's `session` answered to the task `task`.
fn task_reply(
    id: &str,
    task: &str,
    session: &str,
    disposition: ReplyDisposition,
    text: &str,
) -> PeerMessage {
    PeerMessage::fixture()
        .with_message_id(id)
        .with_kind(PeerKind::Reply)
        .with_in_reply_to(Some(task.to_string()))
        .with_disposition(Some(disposition))
        .with_source_identity(user_id("Maki").as_str())
        .with_source_destination(session_id(session).as_str())
        .with_content(text)
}

/// Newest first, as the view holds them.
fn tasks_sent() -> Vec<TaskSent> {
    let long_reply =
        std::iter::once("All 214 integration tests pass on fix/parser-ci.".to_string())
            .chain((1..=30).map(|suite| format!("- suite {suite}: passed, no retries")))
            .collect::<Vec<_>>()
            .join("\n");
    vec![
        TaskSent {
            question: "Look at the error handling in the retry path. The sleep-and-retry hides \
                       the first error; say whether a fake clock is enough."
                .to_string(),
            last_notice: "ephemeris (Maki) accepted task 8c1f3e2a (fresh session, queued at \
                          position 2)"
                .to_string(),
            ..task_sent("8c1f3e2a", "Maki", "ephemeris", TaskState::Accepted, 4)
        },
        TaskSent {
            profile: Some("docs-build".to_string()),
            sent_by: SentBy::Model,
            question: "Check the docs build".to_string(),
            ..task_sent("1f0d6b3c", "Bea", "laptop", TaskState::Sent, 20)
        },
        TaskSent {
            profile: Some("run-tests".to_string()),
            question: "Run the integration suite on fix/parser-ci".to_string(),
            reply: Some(task_reply(
                "r-6a2c9d40",
                "6a2c9d40",
                "ephemeris",
                ReplyDisposition::Answered,
                &long_reply,
            )),
            last_notice: "ephemeris (Maki) answered task 6a2c9d40".to_string(),
            reply_entry: Some(MessageId::new("r-6a2c9d40")),
            new: true,
            ..task_sent("6a2c9d40", "Maki", "ephemeris", TaskState::Answered, 60)
        },
        TaskSent {
            profile: None,
            question: "Should the lexer keep tabs or expand them?".to_string(),
            ..task_sent("b3e8017a", "Maki", "review", TaskState::Escalated, 120)
        },
        TaskSent {
            question: "Review PR 398".to_string(),
            reply: Some(task_reply(
                "r-4d9e0b17",
                "4d9e0b17",
                "ephemeris",
                ReplyDisposition::Failed,
                "The run timed out after 20 minutes.",
            )),
            last_notice: "ephemeris (Maki) reports task 4d9e0b17 failed: the run timed out"
                .to_string(),
            reply_entry: Some(MessageId::new("r-4d9e0b17")),
            ..task_sent("4d9e0b17", "Maki", "ephemeris", TaskState::Failed, 180)
        },
        TaskSent {
            question: "Review PR 401".to_string(),
            reply: Some(task_reply(
                "r-e07c5a12",
                "e07c5a12",
                "review",
                ReplyDisposition::Refused,
                "This session takes no work.",
            )),
            last_notice: "review (Maki) refused task e07c5a12: this session takes no work"
                .to_string(),
            ..task_sent("e07c5a12", "Maki", "review", TaskState::Failed, 300)
        },
        TaskSent {
            question: "Bisect the flaky lexer test".to_string(),
            ..task_sent("9d41c7e5", "Maki", "retired", TaskState::Sent, 2 * 24 * 60)
        },
    ]
}

fn queue_row(
    id: &str,
    requester: &str,
    profile: &str,
    state: &'static str,
    run_id: Option<u64>,
) -> QueueRow {
    QueueRow {
        id: id.to_string(),
        requester: user_id(requester).as_str().to_string(),
        profile: profile.to_string(),
        state,
        run_id,
        box_name: Some(format!("coyote-work-{}", id.repeat(3))),
    }
}

fn requester_load(
    name: &str,
    queued: usize,
    running: usize,
    limit: Option<usize>,
) -> RequesterLoad {
    RequesterLoad {
        identity: user_id(name).as_str().to_string(),
        queued,
        running,
        limit,
    }
}

fn tasks_here() -> TasksHere {
    TasksHere {
        tasks: vec![
            queue_row("2b7e19f0", "Maki", "review-pr", "running", Some(1042)),
            queue_row("5e2b90c1", "Maki", "run-tests", "submitted", Some(1043)),
            queue_row("77ac04d9", "Maki", "review-pr", "accepted", None),
            queue_row("a03f7d12", "Bea", "review-pr", "admitted", None),
            queue_row(
                "c5d2e8f1",
                "5a17c0de",
                "review-pr",
                "cancelling",
                Some(1040),
            ),
        ],
        requesters: vec![
            requester_load("Maki", 2, 1, Some(3)),
            requester_load("Bea", 1, 0, None),
            requester_load("5a17c0de", 0, 1, Some(UNLIMITED_GROUP_LIMIT)),
        ],
    }
}

/// `off()` with the config set to start the mesh, as after `.mesh off`.
pub(crate) fn off_enabled() -> MeshView {
    MeshView {
        enabled_in_config: true,
        ..off()
    }
}

/// The friend's side of an invite: Alex's `main` session, online and named by
/// Alex's display name, was sent your reply code three minutes ago. Maki and Bea
/// keep one session each, and neither your own sessions nor anyone blocked is
/// listed, so Contacts shows no ME or BLOCKED group.
pub(crate) fn awaiting_view() -> MeshView {
    view_with(|view| {
        let shown = [
            user_id("Maki"),
            user_id("Bea"),
            user_id("Jo"),
            user_id("9e04b1f7"),
        ];
        view.people.retain(|person| shown.contains(&person.id));
        for person in &mut view.people {
            person.sessions.truncate(1);
        }
        let alex = Person {
            id: user_id("Alex"),
            name: "\"Alex\"".to_string(),
            every_session: false,
            sessions: vec![Session {
                last_heard: Some(now() - Duration::from_secs(40)),
                ..session("main", Standing::Trusted, Presence::Online, None)
            }],
        };
        view.people.insert(0, alex);
        view.awaiting = [(session_id("main"), ago(3))].into();
        view.enabled_in_config = true;
    })
}

/// An invite labelled for Sam and one with no label.
pub(crate) fn invites_view() -> MeshView {
    view_with(|view| {
        let hours = |n: u64| Some(Duration::from_secs(n * 3_600));
        view.invites = vec![
            Invite {
                label: Some("Sam".to_string()),
                trusts: InviteScope::Session,
                uses_left: 1,
                expires_in: hours(23),
                made_ago: hours(1),
                id: "3fa9c1".to_string(),
            },
            Invite {
                label: None,
                trusts: InviteScope::User,
                uses_left: 3,
                expires_in: hours(6 * 24),
                made_ago: hours(24),
                id: "b27e04".to_string(),
            },
        ];
        view.enabled_in_config = true;
    })
}

/// Two added public entries, one connected, with discovery on.
pub(crate) fn network_view() -> MeshView {
    view_with(|view| {
        let added = |name: &str, host: &str, keep, state| NetworkEntry {
            entry: AddedEntry {
                name: name.to_string(),
                host: host.to_string(),
                port: Some(4242),
                keep,
            },
            state,
        };
        view.network = Network {
            path: PathBuf::from("~/.reticulum/config"),
            entries: vec![
                added(
                    "Air Barcelona Node",
                    "airbarcelona.strangled.net",
                    false,
                    EntryState::Connected,
                ),
                added(
                    "Arborisis Belgium",
                    "rns.arborisis.com",
                    true,
                    EntryState::NotConnected,
                ),
            ],
            discovery: true,
        };
        view.enabled_in_config = true;
    })
}

/// Neither the invite store nor the public entries could be read.
pub(crate) fn refused_view() -> MeshView {
    view_with(|view| {
        view.invites_refusal = Some("invites.jsonl: permission denied".to_string());
        view.network_refusal = Some("~/.reticulum/config: permission denied".to_string());
        view.enabled_in_config = true;
    })
}

fn own_card() -> Card {
    Card {
        activity: Activity::Working,
        since: Some(ago(58)),
        objective: Some("Fix the flaky parser CI".to_string()),
        repo: Some(Repo {
            name: "coyote".to_string(),
            branch: Some("fix/parser-ci".to_string()),
        }),
        todo: Some(Todo {
            goal: None,
            done: 2,
            total: 5,
        }),
        about: None,
        served_at: Some(now()),
        work: None,
    }
}

fn me() -> Me {
    Me {
        this: Some(ThisSession {
            id: session_id("parser-fix"),
            user: user_id("you"),
            name: "parser-fix".to_string(),
            display_name: Some("Alex".to_string()),
            card: own_card(),
        }),
        envoy: Envoy {
            brief_mode: MeshBrief::Auto,
            note: Some("Ask me before sharing anything under src/".to_string()),
            brief: Some(
                "Working on the parser tests on `fix/parser-ci`; objective: fix the flaky \
                 parser CI. Ask me before sharing anything under src/."
                    .to_string(),
            ),
            memory: EnvoyMemory::On {
                conversations: 7,
                users: 3,
            },
            hands_off_after_secs: 0,
        },
        settings: settings_of(&MeshConfig::default()),
    }
}

fn session(name: &str, standing: Standing, presence: Presence, heard: Option<u64>) -> Session {
    Session {
        id: session_id(name),
        name: name.to_string(),
        standing,
        presence,
        last_heard: heard.map(ago),
        left_at: None,
        hops: None,
        card: None,
        kept_out: None,
    }
}

fn person(name: &str, every_session: bool, sessions: Vec<Session>) -> Person {
    Person {
        id: user_id(name),
        name: name.to_string(),
        every_session,
        sessions,
    }
}

fn people() -> Vec<Person> {
    let ephemeris_card = Card {
        activity: Activity::Working,
        since: Some(ago(40)),
        objective: Some("Make the parser tests deterministic".to_string()),
        repo: Some(Repo {
            name: "coyote".to_string(),
            branch: Some("fix/parser-ci".to_string()),
        }),
        todo: Some(Todo {
            goal: Some("Parser hardening".to_string()),
            done: 3,
            total: 7,
        }),
        about: Some("Maki's main dev session".to_string()),
        served_at: Some(now() - Duration::from_secs(40)),
        work: None,
    };
    vec![
        person(
            "you",
            false,
            vec![
                Session {
                    card: Some(own_card()),
                    ..session("parser-fix", Standing::Me, Presence::ThisSession, None)
                },
                session("docs-rewrite", Standing::Me, Presence::Online, Some(1)),
            ],
        ),
        person(
            "Maki",
            true,
            vec![
                Session {
                    hops: Some(1),
                    card: Some(ephemeris_card),
                    ..session("ephemeris", Standing::Trusted, Presence::Online, Some(1))
                },
                session("review", Standing::Trusted, Presence::Quiet, Some(180)),
            ],
        ),
        person(
            "Bea",
            false,
            vec![Session {
                left_at: Some(ago(120)),
                ..session("laptop", Standing::Trusted, Presence::Left, Some(120))
            }],
        ),
        person(
            "Jo",
            false,
            vec![Session {
                hops: Some(3),
                ..session("build-bot", Standing::Known, Presence::Online, Some(14))
            }],
        ),
        person(
            "9e04b1f7",
            false,
            vec![session(
                "2d6c88e1",
                Standing::Untrusted,
                Presence::Online,
                Some(8),
            )],
        ),
        person(
            "b10c4ed0",
            false,
            vec![session(
                "0bad5e55",
                Standing::Blocked,
                Presence::Unheard,
                None,
            )],
        ),
    ]
}

fn received_row(id: &str, from: &str, kind: MessageKind, text: &str, minutes: u64) -> Received {
    Received {
        id: MessageId::new(id),
        from: session_id(from),
        kind,
        text: text.to_string(),
        at: ago(minutes),
        new: false,
        model_unread: false,
        envoy_reply: None,
        via_mailbox: false,
    }
}

fn received() -> Vec<Received> {
    vec![
        received_row(
            "m-docs",
            "docs-rewrite",
            MessageKind::Message,
            "Wiki pages for the mesh are pushed",
            40,
        ),
        Received {
            new: true,
            model_unread: true,
            envoy_reply: Some(
                "Not today: Alex is on the CI config on fix/parser-ci, not the parser tests."
                    .to_string(),
            ),
            ..received_row(
                "m-ci",
                "ephemeris",
                MessageKind::Question,
                "Are you touching the parser tests?",
                6,
            )
        },
        received_row(
            "m-rel",
            "review",
            MessageKind::Reply,
            "Re: release date: Friday works",
            60,
        ),
        Received {
            model_unread: true,
            via_mailbox: true,
            ..received_row(
                "m-bul",
                "laptop",
                MessageKind::Bulletin,
                "Deploy freeze starts at 17:00",
                180,
            )
        },
    ]
}

fn requests() -> Vec<Request> {
    vec![
        Request {
            key: RequestKey::Inbound(MessageId::new("q3")),
            from: session_id("ephemeris"),
            at: ago(2),
            kind: RequestKind::Question {
                text: "Should I rebase parser-fix onto main first, or wait for your merge? \
                       I don't want to step on your branch."
                    .to_string(),
                envoy_question: "Rebase parser-fix onto main first?".to_string(),
            },
            steer: None,
        },
        Request {
            key: RequestKey::Inbound(MessageId::new("fr")),
            from: session_id("laptop"),
            at: ago(9),
            kind: RequestKind::Files {
                paths: vec!["docs/plan.md".to_string(), "docs/rollout.md".to_string()],
                reason: "For the rollout review on Thursday".to_string(),
            },
            steer: None,
        },
        Request {
            key: RequestKey::Knock(session_id("build-bot")),
            from: session_id("build-bot"),
            at: ago(14),
            kind: RequestKind::Contact {
                intro: Some("Jo's CI bot; it posts build results".to_string()),
            },
            steer: None,
        },
    ]
}

fn sent() -> Vec<Sent> {
    let two_days = Duration::from_secs(2 * 24 * 3600);
    vec![
        Sent {
            id: MessageId::new("s2"),
            to: session_id("ephemeris"),
            kind: SentKind::Message,
            sent_by: SentBy::Human,
            text: "I'm on the parser tests today".to_string(),
            at: ago(5),
            gives_up_at: Some(ago(5) + two_days),
            state: SentState::Open,
            answer: None,
        },
        Sent {
            id: MessageId::new("s3"),
            to: session_id("laptop"),
            kind: SentKind::Question,
            sent_by: SentBy::Human,
            text: "Can you share the rollout doc?".to_string(),
            at: ago(20),
            gives_up_at: Some(now() + two_days + Duration::from_secs(10 * 60)),
            state: SentState::Open,
            answer: None,
        },
        Sent {
            id: MessageId::new("s1"),
            to: session_id("review"),
            kind: SentKind::Question,
            sent_by: SentBy::Human,
            text: "When is the release?".to_string(),
            at: ago(120),
            gives_up_at: Some(ago(120) + two_days),
            state: SentState::Answered,
            answer: Some("Friday works".to_string()),
        },
    ]
}

fn shares() -> Shares {
    let rule = |layer, kind| ShareRule { layer, kind };
    Shares {
        rules: vec![
            rule(
                ShareLayer::Global,
                ShareKind::Allow {
                    pattern: "src/parser/**".to_string(),
                    with: ShareWith::User(user_id("Maki")),
                },
            ),
            rule(
                ShareLayer::Global,
                ShareKind::Deny {
                    pattern: "src/vault/*".to_string(),
                },
            ),
            rule(
                ShareLayer::Workspace,
                ShareKind::Allow {
                    pattern: "docs/**".to_string(),
                    with: ShareWith::EveryTrusted,
                },
            ),
        ],
        builtin_deny: builtin_denies(),
        global_file: Some(PathBuf::from("/home/alex/.config/coyote/mesh/shares.yaml")),
        workspace_file: Some(PathBuf::from(
            "/home/alex/src/coyote/.coyote/mesh-shares.yaml",
        )),
        refusal: None,
    }
}

/// Files fetched from ephemeris and from the laptop, as the Downloaded view lists them.
pub(crate) fn with_downloads(view: &mut MeshView) {
    let file = |from: &str, path: &str, size: u64, minutes: u64| {
        let from = session_id(from);
        Downloaded {
            id: DownloadId::new(&format!("{}/{path}", from.as_str())),
            from,
            path: path.to_string(),
            size,
            modified: ago(minutes),
        }
    };
    view.downloaded = vec![
        file("ephemeris", "docs/ci.md", 12_288, 25),
        file("ephemeris", "docs/parser-notes.md", 4_096, 80),
        file("laptop", "notes/rollout.txt", 900, 200),
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minutes_before_now(at: SystemTime) -> u64 {
        now().duration_since(at).unwrap().as_secs() / 60
    }

    #[test]
    fn the_fixture_counts_four_online_and_three_requests_waiting() {
        let view = view();
        assert!(view.on);
        assert_eq!(view.online(), 4);
        let named = (view.received.iter().map(|row| &row.from))
            .chain(view.requests.iter().map(|row| &row.from))
            .chain(view.sent.iter().map(|row| &row.to));
        for id in named {
            assert!(view.session(id).is_some(), "{id:?} is not in people");
        }

        let standings = [
            Standing::Me,
            Standing::Trusted,
            Standing::Known,
            Standing::Untrusted,
            Standing::Blocked,
        ];
        let users: Vec<usize> = standings
            .iter()
            .map(|standing| {
                view.people
                    .iter()
                    .filter(|person| person.sessions[0].standing == *standing)
                    .count()
            })
            .collect();
        assert_eq!(users, [1, 2, 1, 1, 1]);
        let sessions: Vec<usize> = standings
            .iter()
            .map(|standing| {
                view.people
                    .iter()
                    .flat_map(|person| &person.sessions)
                    .filter(|session| session.standing == *standing)
                    .count()
            })
            .collect();
        assert_eq!(sessions, [2, 3, 1, 1, 1]);
        let every_session: Vec<&UserId> = view
            .people
            .iter()
            .filter(|person| person.every_session)
            .map(|person| &person.id)
            .collect();
        assert_eq!(every_session, [&user_id("Maki")]);

        assert_eq!(view.received.len(), 4);
        let new_items = view.received.iter().filter(|row| row.new).count() + view.requests.len();
        assert_eq!(new_items, 4);
        assert_eq!(
            view.received.iter().filter(|row| row.model_unread).count(),
            2
        );
        assert_eq!(
            view.received
                .iter()
                .filter(|row| row.envoy_reply.is_some())
                .count(),
            1
        );

        let kinds: Vec<_> = view
            .requests
            .iter()
            .map(|request| std::mem::discriminant(&request.kind))
            .collect();
        assert_eq!(kinds.len(), 3);
        assert!(kinds[0] != kinds[1] && kinds[1] != kinds[2] && kinds[0] != kinds[2]);

        let sent: Vec<_> = view.sent.iter().map(|row| (row.kind, row.state)).collect();
        assert_eq!(
            sent,
            [
                (SentKind::Message, SentState::Open),
                (SentKind::Question, SentState::Open),
                (SentKind::Question, SentState::Answered),
            ]
        );
        assert_eq!(view.shares.rules.len(), 3);

        let (jo, build_bot) = view.session(&session_id("build-bot")).unwrap();
        assert_eq!((jo.id.clone(), build_bot.hops), (user_id("Jo"), Some(3)));
        let this = view.me.this.as_ref().unwrap();
        assert_eq!(this.card.activity, Activity::Working);
        assert_eq!(
            view.session(&this.id).map(|(_, row)| row.presence),
            Some(Presence::ThisSession)
        );
    }

    #[test]
    fn the_fixture_rows_carry_their_ages_from_now() {
        let view = view();
        let heard = [
            ("docs-rewrite", 1),
            ("ephemeris", 1),
            ("review", 180),
            ("laptop", 120),
            ("build-bot", 14),
            ("2d6c88e1", 8),
        ];
        for (name, minutes) in heard {
            let (_, session) = view.session(&session_id(name)).unwrap();
            assert_eq!(
                minutes_before_now(session.last_heard.unwrap()),
                minutes,
                "{name}"
            );
        }
        let (_, laptop) = view.session(&session_id("laptop")).unwrap();
        assert_eq!(minutes_before_now(laptop.left_at.unwrap()), 120);

        let received: Vec<u64> = view
            .received
            .iter()
            .map(|row| minutes_before_now(row.at))
            .collect();
        assert_eq!(received, [40, 6, 60, 180]);
        let requests: Vec<u64> = view
            .requests
            .iter()
            .map(|row| minutes_before_now(row.at))
            .collect();
        assert_eq!(requests, [2, 9, 14]);
        let sent: Vec<u64> = view
            .sent
            .iter()
            .map(|row| minutes_before_now(row.at))
            .collect();
        assert_eq!(sent, [5, 20, 120]);

        let since = view
            .me
            .this
            .as_ref()
            .and_then(|this| this.card.since)
            .unwrap();
        assert_eq!(minutes_before_now(since), 58);
    }

    #[test]
    fn the_off_fixture_is_off() {
        let view = off();
        assert!(!view.on);
        assert!(view.me.this.is_none());
        assert_eq!(view.online(), 0);
        assert!(view.people.is_empty() && view.received.is_empty());
        assert!(view.requests.is_empty() && view.sent.is_empty());
        assert!(!view.me.settings.is_empty());
    }

    #[test]
    fn the_plain_fixture_has_no_steering() {
        let view = view();
        assert_eq!(view.steering, Steering::default());
        let sessions = view.people.iter().flat_map(|person| &person.sessions);
        assert!(sessions.clone().all(|session| session.kept_out.is_none()));
        assert!(view.requests.iter().all(|request| request.steer.is_none()));
    }

    #[test]
    fn the_steer_fixture_adds_only_steering_and_a_pin_to_the_plain_one() {
        let steer = steer_view();
        let plain = view();
        assert_eq!(
            (&steer.received, &steer.sent, &steer.shares),
            (&plain.received, &plain.sent, &plain.shares)
        );
        assert_eq!(steer.pinned, [session_id("ephemeris")]);

        let (maki, _) = steer.session(&session_id("ephemeris")).unwrap();
        let grant = steer.grant(maki).unwrap();
        assert_eq!(grant.bound_text, "6 per hour (your default)");
        assert_eq!(minutes_before_now(grant.granted_at), 2 * 24 * 60);
        let granted: Vec<&UserId> = steer.steering.grants.keys().collect();
        assert_eq!(granted, [&user_id("Maki")]);

        let kept_out: Vec<_> = steer
            .people
            .iter()
            .flat_map(|person| &person.sessions)
            .filter_map(|session| Some((session.name.as_str(), session.kept_out?)))
            .collect();
        assert_eq!(kept_out, [("review", KeptOut::EverySession)]);

        let steers: Vec<_> = steer
            .requests
            .iter()
            .filter_map(|request| Some((request.key.clone(), request.steer?)))
            .collect();
        let q3 = RequestKey::Inbound(MessageId::new("q3"));
        assert_eq!(steers, [(q3, SteerProgress::Handed)]);
        assert_eq!(steer.steering.open, 1);

        let settled: Vec<_> = steer
            .steering
            .settled
            .iter()
            .map(|row| (row.text.as_str(), row.settled.as_str()))
            .collect();
        assert_eq!(
            settled,
            [
                ("Skip the flaky test?", "answered by you"),
                ("Pin the CI image?", "answered by your model"),
            ]
        );
        let session = &steer.steering.session;
        assert!(steer.steering.enabled && session.switch_on && !session.autonomous);
        assert_eq!(session.autonomous_source, SteeringSource::Config);
        assert!(session.model_can_steer);
    }

    #[test]
    fn the_plain_fixture_takes_no_work() {
        let view = view();
        assert_eq!(view.work, WorkView::default());
        assert!(view.tasks_sent.is_empty());
        assert_eq!(view.tasks_here, TasksHere::default());
        let cards = view.people.iter().flat_map(|person| &person.sessions);
        assert!(
            cards
                .filter_map(|session| session.card.as_ref())
                .all(|card| card.work.is_none())
        );
    }

    #[test]
    fn the_work_fixture_adds_only_work_and_a_card_to_the_plain_one() {
        let work = work_view();
        let plain = view();
        assert_eq!(
            (&work.received, &work.requests, &work.sent, &work.steering),
            (
                &plain.received,
                &plain.requests,
                &plain.sent,
                &plain.steering
            )
        );
        assert!(work.work.worker.enabled);
        assert_eq!(
            work.work.worker.default_profile.as_deref(),
            Some("review-pr")
        );
        let profiles: Vec<_> = (work.work.profiles.as_ref().unwrap().iter())
            .map(|row| {
                (
                    row.name.as_str(),
                    row.default,
                    row.params.as_ref().unwrap().len(),
                )
            })
            .collect();
        assert_eq!(
            profiles,
            [
                ("review-pr", true, 3),
                ("run-tests", false, 1),
                ("docs-build", false, 0)
            ]
        );

        let (maki, ephemeris) = work.session(&session_id("ephemeris")).unwrap();
        let maki_work = work.work(maki).unwrap();
        assert_eq!(maki_work.facts.line, "work: granted (review-pr, run-tests)");
        let grant = maki_work.facts.grant.as_ref().unwrap();
        assert_eq!(grant.overrides.concurrency, Some(2));
        assert_eq!(grant.overrides.max_tokens_per_day, Some(50_000));
        assert_eq!(grant.overrides.run_timeout_secs, Some(1200));
        assert_eq!(maki_work.facts.inert, None);
        assert_eq!(maki_work.live, LiveLimit::Number(3));
        assert_eq!(maki_work.group, "work-3f9a1c2e");
        let offered: Vec<_> = (ephemeris.card.as_ref().unwrap().work.as_ref().unwrap())
            .profiles
            .iter()
            .map(|profile| (profile.name.as_str(), profile.default))
            .collect();
        assert_eq!(offered, [("review-pr", true), ("run-tests", false)]);
        let (_, review) = work.session(&session_id("review")).unwrap();
        assert_eq!(review.card.as_ref().unwrap().work, None);

        let (bea, _) = work.session(&session_id("laptop")).unwrap();
        let bea_work = work.work(bea).unwrap();
        assert_eq!(bea_work.facts.line, "work: none");
        assert_eq!((&bea_work.facts.grant, bea_work.facts.inert), (&None, None));
        assert_eq!(bea_work.live, LiveLimit::Unknown);

        let (jo, _) = work.session(&session_id("build-bot")).unwrap();
        let jo_work = work.work(jo).unwrap();
        assert_eq!(jo_work.facts.inert, Some(Why::DestinationNotTrusted));
        assert_eq!(
            jo_work.facts.line,
            "work: granted, inert: the session is not trusted"
        );
        assert_eq!(jo_work.live, LiveLimit::Unknown);

        let (you, _) = work.session(&session_id("parser-fix")).unwrap();
        assert_eq!(work.work(you), None);
        let holders: Vec<_> = (work.work.grants.iter())
            .map(|row| (row.holder.as_str(), row.inert))
            .collect();
        assert_eq!(
            holders,
            [("Maki", None), ("Jo", Some(Why::DestinationNotTrusted))]
        );
    }

    #[test]
    fn the_work_fixture_sent_a_task_in_every_state_newest_first() {
        let view = work_view();
        let disposition = |task: &TaskSent| task.reply.as_ref().and_then(|reply| reply.disposition);
        let states: Vec<_> = (view.tasks_sent.iter())
            .map(|task| (task.id.as_str(), task.state, disposition(task)))
            .collect();
        assert_eq!(
            states,
            [
                ("8c1f3e2a", TaskState::Accepted, None),
                ("1f0d6b3c", TaskState::Sent, None),
                (
                    "6a2c9d40",
                    TaskState::Answered,
                    Some(ReplyDisposition::Answered)
                ),
                ("b3e8017a", TaskState::Escalated, None),
                (
                    "4d9e0b17",
                    TaskState::Failed,
                    Some(ReplyDisposition::Failed)
                ),
                (
                    "e07c5a12",
                    TaskState::Failed,
                    Some(ReplyDisposition::Refused)
                ),
                ("9d41c7e5", TaskState::Sent, None),
            ]
        );
        assert!(
            view.tasks_sent
                .windows(2)
                .all(|pair| pair[0].at >= pair[1].at)
        );
    }

    #[test]
    fn the_work_fixture_accepted_task_holds_its_accepted_notice() {
        let view = work_view();
        let accepted = &view.tasks_sent[0];
        assert_eq!(accepted.state, TaskState::Accepted);
        assert_eq!(
            accepted.last_notice,
            "ephemeris (Maki) accepted task 8c1f3e2a (fresh session, queued at position 2)"
        );
        assert_eq!(minutes_before_now(accepted.at), 4);
    }

    #[test]
    fn the_work_fixture_answered_task_holds_an_unread_reply_longer_than_a_pane() {
        let view = work_view();
        let answered = (view.tasks_sent.iter())
            .find(|task| task.state == TaskState::Answered)
            .unwrap();
        let reply = answered.reply.as_ref().unwrap();
        assert!(reply.content.lines().count() > 30, "{}", reply.content);
        assert_eq!(
            answered.reply_entry,
            Some(MessageId::new(&reply.message_id))
        );
        assert!(answered.new);
        let read: Vec<_> = (view.tasks_sent.iter())
            .filter(|task| task.reply_entry.is_some() && !task.new)
            .map(|task| task.id.as_str())
            .collect();
        assert_eq!(read, ["4d9e0b17"]);
    }

    #[test]
    fn the_work_fixture_sent_one_task_to_a_session_the_view_does_not_list() {
        let view = work_view();
        let unlisted: Vec<_> = (view.tasks_sent.iter())
            .filter(|task| view.session(&task.to).is_none())
            .map(|task| (task.id.as_str(), &task.worker))
            .collect();
        assert_eq!(unlisted, [("9d41c7e5", &user_id("Maki"))]);
        assert!(
            view.people
                .iter()
                .any(|person| person.id == user_id("Maki"))
        );
    }

    #[test]
    fn the_work_fixture_queue_holds_a_task_in_every_queued_or_running_state() {
        let view = work_view();
        let rows: Vec<_> = (view.tasks_here.tasks.iter())
            .map(|row| (row.state, row.run_id))
            .collect();
        assert_eq!(
            rows,
            [
                ("running", Some(1042)),
                ("submitted", Some(1043)),
                ("accepted", None),
                ("admitted", None),
                ("cancelling", Some(1040)),
            ]
        );
        assert!(
            view.tasks_here
                .tasks
                .iter()
                .all(|row| row.box_name.is_some())
        );
    }

    #[test]
    fn the_work_fixture_requesters_hold_each_kind_of_run_limit() {
        let view = work_view();
        let loads: Vec<_> = (view.tasks_here.requesters.iter())
            .map(|load| (UserId::new(&load.identity), load.limit))
            .collect();
        assert_eq!(
            loads,
            [
                (user_id("Maki"), Some(3)),
                (user_id("Bea"), None),
                (user_id("5a17c0de"), Some(UNLIMITED_GROUP_LIMIT)),
            ]
        );
        let listed = |id: &UserId| view.people.iter().any(|person| person.id == *id);
        assert!(listed(&user_id("Maki")) && listed(&user_id("Bea")));
        assert!(!listed(&user_id("5a17c0de")));
        for load in &view.tasks_here.requesters {
            let tasks = (view.tasks_here.tasks.iter())
                .filter(|row| row.requester == load.identity)
                .count();
            assert_eq!(tasks, load.queued + load.running, "{}", load.identity);
        }
    }

    #[test]
    fn ids_keep_their_full_hashes_and_shorten_to_the_first_eight() {
        let laptop = session_id("laptop");
        assert_eq!(laptop.as_str(), "88f2b0c49a1d3e7f0c55b2a8d6e41f90");
        assert_eq!(laptop.short(), "88f2b0c4");
        let maki = user_id("Maki");
        assert_eq!(maki.as_str(), "3f9a1c2e".repeat(4));
        assert_eq!(maki.short(), "3f9a1c2e");
    }
}
