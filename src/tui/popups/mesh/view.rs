//! The mesh state the area shows, read from the running mesh into plain data.

use crate::config::mesh_config::{MeshBrief, MeshConfig, WorkerConfig, mesh_settings_rows};
use crate::config::mesh_pins::MeshPinStore;
use crate::config::{AppConfig, AppState};
use crate::mesh::card::{CardSource, STATE_IDLE, STATE_WORKING, StatusCard, StatusHandler};
pub(crate) use crate::mesh::doctor::WIDER_NETWORK;
pub(crate) use crate::mesh::human_size;
use crate::mesh::inbox::{StagedFile, StagedFiles};
pub(crate) use crate::mesh::invites::InviteScope;
use crate::mesh::knocks::KnockRecord;
pub(crate) use crate::mesh::limits::PeerLimitConfig;
use crate::mesh::message::{PeekedEntry, PeerVia};
pub(crate) use crate::mesh::message::{PeerKind, PeerMessage};
pub(crate) use crate::mesh::notify::NoticeText;
pub(crate) use crate::mesh::pending::SentBy;
use crate::mesh::pending::{
    Correlation, CorrelationKind, InboundKind, InboundRecord, PendingState,
};
use crate::mesh::people::Namer;
use crate::mesh::people::listing::{PeerRow, PeopleRow, listing};
pub(crate) use crate::mesh::public_nodes::{AddedEntry, EntryState, WiderNetwork, wider_network};
pub(crate) use crate::mesh::setup::{SettingChange, SettingsAnswers};
pub(crate) use crate::mesh::shares::WriteScope;
use crate::mesh::shares::{Layer, RawEntry, RawKind, ShareSet, builtin_deny_list};
pub(crate) use crate::mesh::snapshot::SteeringView;
pub(crate) use crate::mesh::steering::SteerProgress;
use crate::mesh::steering::grant_bound_text;
pub(crate) use crate::mesh::steering::review::AnsweredBy;
pub(crate) use crate::mesh::steering::review::Disposition;
pub(crate) use crate::mesh::steering::review::{REVIEW_KEPT_FOR, settled_words};
use crate::mesh::steering::review::{ReviewRecord, ReviewStore};
pub(crate) use crate::mesh::trust::TrustStore;
pub(crate) use crate::mesh::trust::parse_hash;
use crate::mesh::trust::{IdentityStanding, TRUST_LABELS, Tier, trust_label};
pub(crate) use crate::mesh::work::card::WorkOffer;
use crate::mesh::work::requester::WORK_CAP;
use crate::mesh::{
    MeshPaths, MeshRuntime, MeshSlot, PeerRecord, listed_destination, parse_rfc3339, short,
};
pub(crate) use crate::repl::mesh::TaskState;
use crate::repl::mesh::{
    InviteRow, NetworkList, SentTask, ShareMatches, WorkFacts, invite_list_rows, sent_tasks,
    work_facts,
};
use crate::runs::paths::RunsPaths;
use crate::supervisor::mailbox::EnvelopePayload;
use crate::worker::owner::{
    GrantRow, LiveLimit, ProfileRow, QueueRow, QueueView, RequesterLoad, grant_rows,
    person_live_limits, profile_rows, queue_view,
};
use crate::worker::requester_group;

#[cfg(test)]
pub(crate) use crate::mesh::doctor::AWAITING_REPLY;
#[cfg(test)]
pub(crate) use crate::mesh::message::Disposition as ReplyDisposition;
#[cfg(test)]
pub(crate) use crate::mesh::notify::MeshVerbError;
#[cfg(all(test, unix))]
pub(crate) use crate::mesh::notify::command_error_text;
#[cfg(test)]
pub(crate) use crate::mesh::say_progress;
#[cfg(test)]
pub(crate) use crate::mesh::setup::APPLY_WITH_OFF_ON;
#[cfg(all(test, unix))]
pub(crate) use crate::mesh::test_support::{
    Announced, PeerSighting, TempDir, announced, snapshot_fixture, started_runtime,
};
#[cfg(test)]
pub(crate) use crate::mesh::work::fields::{ParamDescriptor, ParamType, ProfileDescriptor};
#[cfg(test)]
pub(crate) use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, Why, WorkGrant};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A user, by identity hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct UserId(String);

/// A session, by destination hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SessionId(String);

/// A peer message, by the id it carries.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct MessageId(String);

/// A downloaded file, by where it sits in the download folder:
/// `<session's destination hash>/<path>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DownloadId(String);

impl UserId {
    pub(crate) fn new(hash: &str) -> Self {
        Self(hash.to_ascii_lowercase())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn short(&self) -> &str {
        short(&self.0)
    }
}

impl SessionId {
    pub(crate) fn new(hash: &str) -> Self {
        Self(hash.to_ascii_lowercase())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn short(&self) -> &str {
        short(&self.0)
    }
}

impl MessageId {
    pub(crate) fn new(id: &str) -> Self {
        Self(id.to_string())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl DownloadId {
    pub(crate) fn new(path: &str) -> Self {
        Self(path.to_string())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// What a request is filed under: an escalated question or access request by its
/// message id, a knock by the session that knocked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum RequestKey {
    Inbound(MessageId),
    Knock(SessionId),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct MeshView {
    pub(crate) on: bool,
    pub(crate) me: Me,
    /// Every session `received`, `requests` and `sent` name is among these.
    pub(crate) people: Vec<Person>,
    /// Oldest first, as the inbox holds them.
    pub(crate) received: Vec<Received>,
    /// Newest first.
    pub(crate) requests: Vec<Request>,
    /// Newest first.
    pub(crate) sent: Vec<Sent>,
    pub(crate) shares: Shares,
    /// The listed sessions whose cards the user pinned, in the order pinned.
    pub(crate) pinned: Vec<SessionId>,
    /// Why the pin file could not be read, when it could not: nothing is
    /// shown pinned and the file must not be saved over.
    pub(crate) pins_refusal: Option<String>,
    /// The files fetched from other sessions, by session then path.
    pub(crate) downloaded: Vec<Downloaded>,
    pub(crate) downloads: DownloadsRead,
    /// What each share pattern reaches, or why it could not be counted, by
    /// pattern. A walk of the share root, so the load never fills it; each
    /// rule's pane asks for its own.
    pub(crate) share_matches: HashMap<String, Result<ShareMatches, String>>,
    /// Who may steer this session and what came of their steers.
    pub(crate) steering: Steering,
    /// What this node takes as a worker and who may send it work.
    pub(crate) work: WorkView,
    /// When you sent each session your reply code to its invite, for those that
    /// have not answered since.
    pub(crate) awaiting: HashMap<SessionId, SystemTime>,
    /// Whether the config starts the mesh, as the request context read it, not
    /// the in-memory config that `.mesh off` rewrites.
    pub(crate) enabled_in_config: bool,
    /// Read whether the mesh is on or off.
    pub(crate) invites: Vec<Invite>,
    /// Why the invite store could not be read, when it could not.
    pub(crate) invites_refusal: Option<String>,
    /// Read only while the mesh is on, and only by the area's own load.
    pub(crate) network: Network,
    /// Why the public entries could not be read, when they could not.
    pub(crate) network_refusal: Option<String>,
    /// Newest first; empty while the mesh is off.
    pub(crate) tasks_sent: Vec<TaskSent>,
    /// This machine's worker queue; empty while the mesh is off.
    pub(crate) tasks_here: TasksHere,
    /// Why the worker queue could not be read, when it could not.
    pub(crate) tasks_here_refusal: Option<String>,
}

impl MeshView {
    /// The sessions heard recently enough to count as online; agrees with
    /// `online_count` read at the same moment.
    pub(crate) fn online(&self) -> usize {
        self.sessions()
            .filter(|(_, session)| session.presence == Presence::Online)
            .count()
    }

    pub(crate) fn session(&self, id: &SessionId) -> Option<(&Person, &Session)> {
        self.sessions().find(|(_, session)| session.id == *id)
    }

    pub(crate) fn request(&self, key: &RequestKey) -> Option<&Request> {
        self.requests.iter().find(|request| request.key == *key)
    }

    pub(crate) fn grant(&self, person: &Person) -> Option<&GrantFacts> {
        self.steering.grants.get(&person.id)
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-2008: the Contacts pane reads it")
    )]
    pub(crate) fn work(&self, person: &Person) -> Option<&PersonWork> {
        self.work.people.get(&person.id)
    }

    #[cfg(test)]
    pub(crate) fn received(&self, id: &MessageId) -> Option<&Received> {
        self.received.iter().find(|received| received.id == *id)
    }

    fn sessions(&self) -> impl Iterator<Item = (&Person, &Session)> {
        self.people
            .iter()
            .flat_map(|person| person.sessions.iter().map(move |session| (person, session)))
    }
}

/// Who may steer this session and what came of their steers, as `.mesh steering list`
/// and `.mesh steering log` give it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Steering {
    /// `mesh.steering.enabled`, the node's opt-in, which only the config file changes.
    pub(crate) enabled: bool,
    /// As the session last published it; the default while nothing is published.
    pub(crate) session: SteeringView,
    /// The steers open with your model now.
    pub(crate) open: usize,
    /// The users holding a steering grant.
    pub(crate) grants: HashMap<UserId, GrantFacts>,
    /// The steers settled inside the review window, newest first.
    pub(crate) settled: Vec<SteerReview>,
    /// Why the review store could not be read, when it could not: nothing is
    /// listed as settled.
    pub(crate) settled_refusal: Option<String>,
}

/// A user's steering grant, as the trust store records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantFacts {
    /// `6 per hour (your default)` and the like, in `.mesh steering list`'s words.
    pub(crate) bound_text: String,
    /// When the grant was written; the view works out its age as it draws.
    pub(crate) granted_at: SystemTime,
}

/// What this node takes as a worker, as `.mesh work profiles` and `.mesh work grants`
/// list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkView {
    pub(crate) worker: Worker,
    /// The profiles the config declares, or why they do not compile.
    pub(crate) profiles: Result<Vec<ProfileRow>, String>,
    /// Every work grant; empty while the mesh is off.
    pub(crate) grants: Vec<GrantRow>,
    /// Everyone listed but you whose user ID reads as a hash; empty while the mesh is off.
    pub(crate) people: HashMap<UserId, PersonWork>,
}

impl Default for WorkView {
    fn default() -> Self {
        Self {
            worker: Worker::default(),
            profiles: Ok(Vec::new()),
            grants: Vec::new(),
            people: HashMap::new(),
        }
    }
}

/// The `mesh.worker` settings the work area names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Worker {
    pub(crate) enabled: bool,
    pub(crate) default_profile: Option<String>,
}

/// One person's work grant here and the run group its tasks run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersonWork {
    pub(crate) facts: WorkFacts,
    /// Read only for a grant holder; Unknown for anyone else.
    pub(crate) live: LiveLimit,
    /// The run group's name, whether or not the group exists yet.
    pub(crate) group: String,
}

/// Where a session is kept out of steering this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeptOut {
    /// By the trust list, so in every session of yours.
    EverySession,
    /// By this session's own setting.
    ThisSession,
}

/// A settled steer, as the review store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SteerReview {
    pub(crate) from: SessionId,
    pub(crate) user: UserId,
    /// The steer's title, or its question when it has none.
    pub(crate) text: String,
    pub(crate) answer: String,
    pub(crate) settled_at: SystemTime,
    pub(crate) answered_by: AnsweredBy,
    pub(crate) disposition: Disposition,
    /// `answered by your model` and the like.
    pub(crate) settled: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Me {
    /// `None` while the mesh is off.
    pub(crate) this: Option<ThisSession>,
    pub(crate) envoy: Envoy,
    pub(crate) settings: Vec<Setting>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ThisSession {
    pub(crate) id: SessionId,
    pub(crate) user: UserId,
    pub(crate) name: String,
    pub(crate) display_name: Option<String>,
    /// The card trusted peers are served.
    pub(crate) card: Card,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Envoy {
    pub(crate) brief_mode: MeshBrief,
    /// The note the user wrote for the envoy.
    pub(crate) note: Option<String>,
    /// The brief as peers are served it.
    pub(crate) brief: Option<String>,
    pub(crate) memory: EnvoyMemory,
    pub(crate) hands_off_after_secs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EnvoyMemory {
    #[default]
    Off,
    On {
        conversations: usize,
        users: usize,
    },
    Unreadable,
}

/// How much of the download folder `downloaded` holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DownloadsRead {
    #[default]
    Whole,
    /// The read stopped at its bound, so only part of the folder is listed.
    Partial,
    /// The folder could not be read, so nothing is listed whatever it holds.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Setting {
    pub(crate) key: String,
    pub(crate) value: String,
}

/// Where a session stands with you; the declaration order is the order the trees
/// group sessions in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Standing {
    Me,
    Trusted,
    Known,
    Untrusted,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    ThisSession,
    Online,
    /// Not heard for `PEER_STALE_AFTER`.
    Quiet,
    /// Said goodbye.
    Left,
    /// Known from the trust list or a message, but absent from the peer table.
    Unheard,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Person {
    pub(crate) id: UserId,
    pub(crate) name: String,
    /// Trusted for every session, present and future.
    pub(crate) every_session: bool,
    pub(crate) sessions: Vec<Session>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Session {
    pub(crate) id: SessionId,
    pub(crate) name: String,
    pub(crate) standing: Standing,
    pub(crate) presence: Presence,
    pub(crate) last_heard: Option<SystemTime>,
    pub(crate) left_at: Option<SystemTime>,
    pub(crate) hops: Option<u8>,
    /// The last card the session answered with.
    pub(crate) card: Option<Card>,
    /// `None` while the session may steer this one.
    pub(crate) kept_out: Option<KeptOut>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Card {
    pub(crate) activity: Activity,
    pub(crate) since: Option<SystemTime>,
    pub(crate) objective: Option<String>,
    pub(crate) repo: Option<Repo>,
    pub(crate) todo: Option<Todo>,
    pub(crate) about: Option<String>,
    /// By the serving session's clock; `None` past what a time can hold.
    pub(crate) served_at: Option<SystemTime>,
    /// The profiles the card offers; `None` unless it lists the work capability.
    pub(crate) work: Option<WorkOffer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    Idle,
    Working,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    pub(crate) name: String,
    pub(crate) branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Todo {
    pub(crate) goal: Option<String>,
    pub(crate) done: u32,
    pub(crate) total: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Received {
    pub(crate) id: MessageId,
    pub(crate) from: SessionId,
    pub(crate) kind: MessageKind,
    pub(crate) text: String,
    /// When it landed here.
    pub(crate) at: SystemTime,
    /// Not yet shown to you.
    pub(crate) new: bool,
    pub(crate) model_unread: bool,
    /// What your envoy answered, for a question it answered.
    pub(crate) envoy_reply: Option<String>,
    pub(crate) via_mailbox: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageKind {
    Message,
    Question,
    Reply,
    Bulletin,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Request {
    pub(crate) key: RequestKey,
    pub(crate) from: SessionId,
    pub(crate) at: SystemTime,
    pub(crate) kind: RequestKind,
    /// Set on a question filed as a steer: how far it got.
    pub(crate) steer: Option<SteerProgress>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RequestKind {
    /// A question your envoy passed to you, with what it asked you about it.
    Question {
        text: String,
        envoy_question: String,
    },
    Files {
        paths: Vec<String>,
        reason: String,
    },
    Contact {
        intro: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sent {
    pub(crate) id: MessageId,
    pub(crate) to: SessionId,
    pub(crate) kind: SentKind,
    /// Who asked for the send, shown as you or your assistant.
    pub(crate) sent_by: SentBy,
    pub(crate) text: String,
    pub(crate) at: SystemTime,
    pub(crate) gives_up_at: Option<SystemTime>,
    pub(crate) state: SentState,
    pub(crate) answer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SentKind {
    Question,
    Message,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SentState {
    Open,
    /// The other side's human has been asked.
    Escalated,
    Answered,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Shares {
    /// Global file first, each in file order; empty while a file is refused.
    pub(crate) rules: Vec<ShareRule>,
    pub(crate) builtin_deny: &'static [&'static str],
    pub(crate) global_file: Option<PathBuf>,
    pub(crate) workspace_file: Option<PathBuf>,
    /// Why nothing is shared, when a share file could not be read.
    pub(crate) refusal: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShareRule {
    pub(crate) layer: ShareLayer,
    pub(crate) kind: ShareKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShareLayer {
    Global,
    Workspace,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ShareKind {
    Allow { pattern: String, with: ShareWith },
    Deny { pattern: String },
    Override { path: String },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ShareWith {
    EveryTrusted,
    User(UserId),
    Session(SessionId),
    /// A hash no known user or session carries, as written.
    Unknown(String),
}

/// A file fetched from a session, waiting in this session's download folder.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Downloaded {
    pub(crate) id: DownloadId,
    /// The session whose folder holds it; the folder is named for its destination.
    pub(crate) from: SessionId,
    /// Where it sits in that folder, `/`-separated, as the peer named it.
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) modified: SystemTime,
}

/// An open invite, as `.mesh invite list` shows it; the label is raw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Invite {
    pub(crate) label: Option<String>,
    pub(crate) trusts: InviteScope,
    pub(crate) uses_left: u32,
    pub(crate) expires_in: Option<Duration>,
    pub(crate) made_ago: Option<Duration>,
    pub(crate) id: String,
}

/// The public entries Coyote added to the mesh service config, as `.mesh network
/// list` shows them; names and hosts are raw.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Network {
    pub(crate) path: PathBuf,
    /// In file order.
    pub(crate) entries: Vec<NetworkEntry>,
    /// Whether the config has the mesh service discover other entries.
    pub(crate) discovery: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NetworkEntry {
    pub(crate) entry: AddedEntry,
    pub(crate) state: EntryState,
}

/// A task this session sent, as `.mesh task list` lists it; every text is raw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TaskSent {
    pub(crate) id: String,
    pub(crate) worker: UserId,
    pub(crate) to: SessionId,
    /// `None` for the worker's default profile.
    pub(crate) profile: Option<String>,
    pub(crate) state: TaskState,
    pub(crate) sent_by: SentBy,
    pub(crate) at: SystemTime,
    pub(crate) question: String,
    pub(crate) reply: Option<PeerMessage>,
    /// The work notice for the worker's newest word on the task, else `-`.
    pub(crate) last_notice: String,
    /// The inbox entry the reply came in, while the inbox holds it; the inbox's
    /// read mark is what clears `new`.
    pub(crate) reply_entry: Option<MessageId>,
    /// The reply is not yet shown to you.
    pub(crate) new: bool,
}

/// The tasks this machine's worker holds, as `.mesh work queue` lists them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TasksHere {
    pub(crate) tasks: Vec<QueueRow>,
    pub(crate) requesters: Vec<RequesterLoad>,
}

/// Reads the mesh as it stands without changing it: no read mark moves and no
/// store is pruned. The file reads run off the async runtime; the grant holders'
/// run group limits and the worker queue are read after them. The public entries
/// are left at their default; the area's `load` in mod.rs reads them.
pub(crate) async fn load(app: &AppState) -> anyhow::Result<MeshView> {
    let app = app.clone();
    let Some(runtime) = app.mesh.get() else {
        return tokio::task::spawn_blocking(move || Ok(with_invites(&app, off_view(&app.config))))
            .await?;
    };
    let peers = runtime.listed_peers();
    let wanted: Vec<_> = peers.iter().filter_map(listed_destination).collect();
    let routed = runtime.routed(&wanted).await;
    let mut view = tokio::task::spawn_blocking(move || {
        let rows = listing(&runtime, peers, &routed);
        let view = on_view(&app.mesh, &runtime, &app.config, rows, SystemTime::now())?;
        anyhow::Ok(with_tasks_sent(&app, with_invites(&app, view)))
    })
    .await??;
    let runs = RunsPaths::resolve();
    fill_live_limits(&mut view, &runs).await;
    (view.tasks_here, view.tasks_here_refusal) =
        tasks_here_of(queue_view(&MeshPaths::from_env().cache_dir, &runs, None).await);
    Ok(view)
}

async fn fill_live_limits(view: &mut MeshView, runs: &RunsPaths) {
    let holders: Vec<UserId> = view
        .work
        .people
        .iter()
        .filter(|(_, work)| work.facts.grant.is_some())
        .map(|(id, _)| id.clone())
        .collect();
    let identities: Vec<&str> = holders.iter().map(UserId::as_str).collect();
    let limits = person_live_limits(runs, &identities).await;
    for (id, live) in holders.iter().zip(limits) {
        if let Some(work) = view.work.people.get_mut(id) {
            work.live = live;
        }
    }
}

fn with_invites(app: &AppState, mut view: MeshView) -> MeshView {
    (view.invites, view.invites_refusal) = invites_of(invite_list_rows(app, SystemTime::now()));
    view
}

fn with_tasks_sent(app: &AppState, mut view: MeshView) -> MeshView {
    let inbox = app.mesh.peer_inbox().peek();
    view.tasks_sent = tasks_sent_of(sent_tasks(app), &inbox, SystemTime::now());
    view
}

/// A send time that cannot be read stands at `now`, as a sent message's does.
fn tasks_sent_of(tasks: Vec<SentTask>, inbox: &[PeekedEntry], now: SystemTime) -> Vec<TaskSent> {
    tasks
        .into_iter()
        .map(|task| {
            let (reply_entry, new) = task
                .reply
                .as_ref()
                .and_then(|reply| {
                    let entry = inbox.iter().find(|entry| match &entry.envelope.payload {
                        EnvelopePayload::Peer(message) => message.message_id == reply.message_id,
                        _ => false,
                    })?;
                    Some((MessageId::new(&reply.message_id), entry.new))
                })
                .unzip();
            TaskSent {
                reply_entry,
                new: new.unwrap_or(false),
                id: task.id,
                worker: UserId::new(&task.worker_identity),
                to: SessionId::new(&task.worker_destination),
                profile: task.profile,
                state: task.state,
                sent_by: task.sent_by,
                at: task.sent_at.time().unwrap_or(now),
                question: task.question,
                reply: task.reply,
                last_notice: task.last_notice,
            }
        })
        .collect()
}

/// A queue that cannot be read lists nothing; one with no store yet is empty.
fn tasks_here_of(read: anyhow::Result<QueueView>) -> (TasksHere, Option<String>) {
    match read {
        Ok(QueueView { tasks, requesters }) => (TasksHere { tasks, requesters }, None),
        Err(err) => (TasksHere::default(), Some(format!("{err:#}"))),
    }
}

fn invites_of(rows: anyhow::Result<Vec<InviteRow>>) -> (Vec<Invite>, Option<String>) {
    match rows {
        Ok(rows) => (
            rows.into_iter()
                .map(|row| Invite {
                    label: row.label,
                    trusts: row.trusts,
                    uses_left: row.uses_left,
                    expires_in: row.expires_in,
                    made_ago: row.made_ago,
                    id: row.id,
                })
                .collect(),
            None,
        ),
        Err(err) => (Vec::new(), Some(format!("{err:#}"))),
    }
}

pub(crate) fn network_of(list: anyhow::Result<NetworkList>) -> (Network, Option<String>) {
    match list {
        Ok(list) => (
            Network {
                path: list.path,
                entries: list
                    .rows
                    .into_iter()
                    .map(|row| NetworkEntry {
                        entry: row.entry,
                        state: row.state,
                    })
                    .collect(),
                discovery: list.discovery,
            },
            None,
        ),
        Err(err) => (Network::default(), Some(format!("{err:#}"))),
    }
}

/// The sessions online now, by the same rule as `MeshView::online`, read without
/// copying the peer table.
pub(crate) fn online_count(slot: &MeshSlot) -> usize {
    let Some(runtime) = slot.get() else {
        return 0;
    };
    let own = runtime.current_destination_hash();
    let now = SystemTime::now();
    runtime.count_peers_matching(|peer| is_online_peer(peer, &own, now))
}

/// The patterns no share file can open, listed beside the rules.
pub(crate) fn builtin_denies() -> &'static [&'static str] {
    builtin_deny_list()
}

fn presence_of(peer: &PeerRecord, now: SystemTime) -> Presence {
    if peer.left_at.is_some() {
        Presence::Left
    } else if peer.is_stale(now) {
        Presence::Quiet
    } else {
        Presence::Online
    }
}

/// Every standing counts: online says the session is there, not that you trust it.
fn is_online_peer(peer: &PeerRecord, own_destination: &str, now: SystemTime) -> bool {
    !peer.destination_hash.eq_ignore_ascii_case(own_destination)
        && presence_of(peer, now) == Presence::Online
}

fn off_view(config: &AppConfig) -> MeshView {
    let mut view = MeshView::default();
    view.me.envoy.brief_mode = config.mesh.brief;
    view.me.settings = settings_of(&config.mesh);
    view.steering.enabled = config.mesh.steering.enabled;
    view.work = configured_work(&config.mesh.worker);
    view.enabled_in_config = config.mesh.enabled;
    view
}

/// The part of the work area the config alone gives.
fn configured_work(worker: &WorkerConfig) -> WorkView {
    WorkView {
        worker: Worker {
            enabled: worker.enabled,
            default_profile: worker.default_profile.clone(),
        },
        profiles: profile_rows(worker).map_err(|err| format!("{err:#}")),
        ..WorkView::default()
    }
}

/// The config rows `.mesh config show` lists, then a `propagation_nodes` row
/// naming the configured propagation nodes by short id when any are
/// configured. While the mesh is on, `.mesh config show` itself lists those
/// nodes by full hash.
pub(crate) fn settings_of(mesh: &MeshConfig) -> Vec<Setting> {
    let mut settings: Vec<Setting> = mesh_settings_rows(mesh)
        .into_iter()
        .map(|(key, value)| Setting { key, value })
        .collect();
    let nodes = mesh.propagation_node_hashes();
    if !nodes.is_empty() {
        settings.push(Setting {
            key: "propagation_nodes".to_string(),
            value: nodes
                .iter()
                .map(|node| short(node))
                .collect::<Vec<_>>()
                .join(", "),
        });
    }
    settings
}

/// What every row is named and judged by, read once per load.
struct Lookup<'a> {
    namer: Namer,
    trust: Arc<TrustStore>,
    own_identity: &'a str,
    own_destination: String,
    /// The sessions this session's own setting keeps out of steering it.
    excluded_here: BTreeSet<String>,
}

impl Lookup<'_> {
    /// Your own identity is `Me` whatever the list says; anyone else stands where the
    /// trust column would show them.
    fn standing(&self, identity: &str, destination: &str) -> Standing {
        if identity.eq_ignore_ascii_case(self.own_identity) {
            return Standing::Me;
        }
        let label = trust_label(
            self.trust.authorize(identity, destination),
            self.trust.identity_standing(identity),
        );
        let standings = [
            Standing::Trusted,
            Standing::Known,
            Standing::Untrusted,
            Standing::Blocked,
            Standing::Blocked,
        ];
        TRUST_LABELS
            .iter()
            .zip(standings)
            .find_map(|(known, standing)| (*known == label).then_some(standing))
            .unwrap_or(Standing::Untrusted)
    }

    /// The trust list's exclusion holds in every session, so it names the place
    /// when this session's own setting excludes the session too.
    fn kept_out(&self, identity: &str, destination: &str) -> Option<KeptOut> {
        if self.trust.is_excluded(identity, destination) {
            Some(KeptOut::EverySession)
        } else if self
            .excluded_here
            .contains(&destination.to_ascii_lowercase())
        {
            Some(KeptOut::ThisSession)
        } else {
            None
        }
    }

    fn unheard(&self, identity: &str, destination: &str) -> Session {
        Session {
            id: SessionId::new(destination),
            name: self.namer.session(Some(identity), destination),
            standing: self.standing(identity, destination),
            presence: Presence::Unheard,
            last_heard: None,
            left_at: None,
            hops: None,
            card: None,
            kept_out: self.kept_out(identity, destination),
        }
    }

    /// Adds `session` under the person `identity` names, who is added when new.
    fn file(&self, people: &mut Vec<Person>, identity: &str, session: Session) {
        let id = UserId::new(identity);
        match people.iter_mut().find(|person| person.id == id) {
            Some(person) => person.sessions.push(session),
            None => people.push(Person {
                id,
                name: self.namer.user(Some(identity)),
                every_session: self.trust.identity_standing(identity)
                    == IdentityStanding::Trusted {
                        all_destinations: true,
                    },
                sessions: vec![session],
            }),
        }
    }
}

fn on_view(
    slot: &Arc<MeshSlot>,
    runtime: &MeshRuntime,
    config: &AppConfig,
    rows: Vec<PeopleRow>,
    now: SystemTime,
) -> anyhow::Result<MeshView> {
    let published = slot
        .snapshot()
        .map(|snapshot| snapshot.steering.clone())
        .unwrap_or_default();
    let lookup = Lookup {
        namer: runtime.namer(),
        trust: runtime.trust(),
        own_identity: runtime.fingerprint(),
        own_destination: runtime.current_destination_hash(),
        excluded_here: published.session_exclusions.clone(),
    };
    let me = read_me(slot, runtime, config, &lookup, now);
    let mut people = Vec::new();
    if let Some(this) = &me.this {
        lookup.file(&mut people, lookup.own_identity, this_row(this));
    }
    let awaiting = read_people(&mut people, runtime, &lookup, rows, now);

    let inbound = match slot.inbound_store() {
        Some(store) => store.list(now)?,
        None => Vec::new(),
    };
    let knocks = runtime.pending_knocks(now)?;
    let entries = slot.peer_inbox().peek();
    let correlations = slot.correlations().list();
    let mut mentioned: Vec<(&String, &String)> = Vec::new();
    for record in &inbound {
        mentioned.push((&record.peer_identity, &record.peer_destination));
    }
    for knock in &knocks {
        mentioned.push((&knock.identity_hash, &knock.destination_hash));
    }
    for record in correlations.iter().map(|entry| &entry.record) {
        mentioned.push((&record.peer_identity, &record.peer_destination));
    }
    for entry in &entries {
        if let EnvelopePayload::Peer(message) = &entry.envelope.payload
            && !slot.is_from_self(message)
        {
            mentioned.push((&message.source_identity, &message.source_destination));
        }
    }
    add_unlisted(&mut people, &mentioned, &lookup);

    let waiting: HashSet<&str> = inbound.iter().map(|record| record.id.as_str()).collect();
    let received = received_rows(entries, |message| slot.is_from_self(message), &waiting);
    let requests = requests_of(inbound, knocks, now);
    let sent = correlations
        .into_iter()
        .map(|entry| sent_of(entry, now))
        .collect();
    let shares = read_shares(slot, config, &people);
    let (pinned, pins_refusal) = pins_of(MeshPinStore::load(), &people);
    let (downloaded, downloads) = downloaded_from(runtime.inbox_staging().staged_files(), now);
    let steering = read_steering(slot, runtime, config, &lookup, published, now);
    let work = read_work(runtime, config, &lookup, &people);
    Ok(MeshView {
        on: true,
        me,
        people,
        received,
        requests,
        sent,
        shares,
        pinned,
        pins_refusal,
        downloaded,
        downloads,
        share_matches: HashMap::new(),
        steering,
        work,
        awaiting,
        enabled_in_config: config.mesh.enabled,
        invites: Vec::new(),
        invites_refusal: None,
        network: Network::default(),
        network_refusal: None,
        tasks_sent: Vec::new(),
        tasks_here: TasksHere::default(),
        tasks_here_refusal: None,
    })
}

/// Every run limit reads as Unknown here; `load` reads the grant holders' limits
/// once this returns.
fn read_work(
    runtime: &MeshRuntime,
    config: &AppConfig,
    lookup: &Lookup<'_>,
    people: &[Person],
) -> WorkView {
    let enabled = config.mesh.worker.enabled;
    let people = people
        .iter()
        .filter(|person| !person.id.as_str().eq_ignore_ascii_case(lookup.own_identity))
        .filter_map(|person| {
            let identity = person.id.as_str();
            let work = PersonWork {
                group: requester_group(&parse_hash(identity)?),
                facts: work_facts(runtime, enabled, identity),
                live: LiveLimit::Unknown,
            };
            Some((person.id.clone(), work))
        })
        .collect();
    WorkView {
        grants: grant_rows(&lookup.trust, enabled, &runtime.known_sessions(), None),
        people,
        ..configured_work(&config.mesh.worker)
    }
}

fn read_steering(
    slot: &MeshSlot,
    runtime: &MeshRuntime,
    config: &AppConfig,
    lookup: &Lookup<'_>,
    session: SteeringView,
    now: SystemTime,
) -> Steering {
    let default = config.mesh.steering.max_per_hour;
    let grants = lookup
        .trust
        .steering_records()
        .grants
        .iter()
        .map(|(identity, grant)| {
            let facts = GrantFacts {
                bound_text: grant_bound_text(grant, default),
                granted_at: grant.granted_at,
            };
            (UserId::new(identity), facts)
        })
        .collect();
    let reviewed = ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id()).list(now);
    let (settled, settled_refusal) = settled_from(reviewed);
    Steering {
        enabled: config.mesh.steering.enabled,
        session,
        open: slot.open_steers(now).len(),
        grants,
        settled,
        settled_refusal,
    }
}

/// A record whose `answered_at` cannot be read is left out rather than shown with a
/// made-up time; `ReviewStore` already refuses such records on write and read, so the
/// skip is defensive.
fn settled_from(reviewed: anyhow::Result<Vec<ReviewRecord>>) -> (Vec<SteerReview>, Option<String>) {
    let records = match reviewed {
        Ok(records) => records,
        Err(err) => return (Vec::new(), Some(format!("{err:#}"))),
    };
    let mut rows: Vec<SteerReview> = records
        .into_iter()
        .filter_map(|record| {
            Some(SteerReview {
                from: SessionId::new(record.handle.destination()),
                user: UserId::new(record.handle.identity()),
                settled: record.settled_text(),
                settled_at: parse_rfc3339(&record.answered_at)?,
                answered_by: record.answered_by,
                disposition: record.disposition,
                text: if record.title.is_empty() {
                    record.question
                } else {
                    record.title
                },
                answer: record.answer,
            })
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.settled_at));
    (rows, None)
}

/// The pins `loaded` holds of a session `people` lists; a pin of any other
/// is not shown.
fn pins_of(
    loaded: anyhow::Result<MeshPinStore>,
    people: &[Person],
) -> (Vec<SessionId>, Option<String>) {
    match loaded {
        Ok(store) => (
            store
                .sessions()
                .iter()
                .filter(|pinned| knows_session(people, pinned))
                .map(|pinned| SessionId::new(pinned))
                .collect(),
            None,
        ),
        Err(err) => (Vec::new(), Some(format!("{err:#}"))),
    }
}

fn read_me(
    slot: &Arc<MeshSlot>,
    runtime: &MeshRuntime,
    config: &AppConfig,
    lookup: &Lookup<'_>,
    now: SystemTime,
) -> Me {
    let source: Arc<dyn CardSource> = slot.clone();
    let card = StatusHandler::new(Arc::downgrade(&source)).card(now);
    let (identity, destination) = (lookup.own_identity, &lookup.own_destination);
    let this = ThisSession {
        id: SessionId::new(destination),
        user: UserId::new(identity),
        name: lookup.namer.session(Some(identity), destination),
        display_name: runtime.display_name().map(str::to_string),
        card: card_of(&card),
    };
    let envoy = Envoy {
        brief_mode: config.mesh.brief,
        note: slot.user_brief().map(|note| note.to_string()),
        brief: slot.brief().map(|brief| brief.text.clone()),
        memory: envoy_memory_of(runtime.envoy_memory().map(|store| store.stats())),
        hands_off_after_secs: config.mesh.envoy_escalation_timeout,
    };
    Me {
        this: Some(this),
        envoy,
        settings: settings_of(&config.mesh),
    }
}

fn this_row(this: &ThisSession) -> Session {
    Session {
        id: this.id.clone(),
        name: this.name.clone(),
        standing: Standing::Me,
        presence: Presence::ThisSession,
        last_heard: None,
        left_at: None,
        hops: None,
        card: Some(this.card.clone()),
        kept_out: None,
    }
}

/// Every heard row, then each trusted, denied or blocked session the table no longer
/// holds and each unseen session awaiting your reply code, both as unheard; returns
/// when each awaiting session was sent your reply code.
/// An awaiting session with no identity is left out: it would file under a blank person.
fn read_people(
    people: &mut Vec<Person>,
    runtime: &MeshRuntime,
    lookup: &Lookup<'_>,
    rows: Vec<PeopleRow>,
    now: SystemTime,
) -> HashMap<SessionId, SystemTime> {
    let mut awaiting = HashMap::new();
    let mut unseen = Vec::new();
    for PeopleRow {
        row,
        awaiting_reply,
    } in rows
    {
        let destination = match row {
            PeerRow::Heard(peer, _, _, facts) => {
                let (identity, destination) = (&peer.identity_hash, &peer.destination_hash);
                let session = Session {
                    id: SessionId::new(destination),
                    name: lookup.namer.session(Some(identity), destination),
                    standing: lookup.standing(identity, destination),
                    presence: presence_of(&peer, now),
                    last_heard: Some(peer.last_seen),
                    left_at: peer.left_at,
                    hops: facts.hops,
                    card: runtime.last_card(destination).as_ref().map(card_of),
                    kept_out: lookup.kept_out(identity, destination),
                };
                lookup.file(people, identity, session);
                peer.destination_hash
            }
            PeerRow::DenyOnly(record, _) | PeerRow::MarkedOnly(record, ..) => record.hash,
            PeerRow::AwaitingOnly { identity: None, .. } => continue,
            PeerRow::AwaitingOnly {
                destination,
                identity: Some(identity),
                ..
            } => {
                unseen.push((identity, destination.clone()));
                destination
            }
        };
        if let Some(at) = awaiting_reply {
            awaiting.insert(SessionId::new(&destination), at);
        }
    }
    for record in lookup.trust.records() {
        let Some(identity) = record.identity.as_deref() else {
            continue;
        };
        if record.tier != Tier::Destination
            || record.hash.eq_ignore_ascii_case(&lookup.own_destination)
            || knows_session(people, &record.hash)
        {
            continue;
        }
        lookup.file(people, identity, lookup.unheard(identity, &record.hash));
    }
    for (identity, destination) in unseen {
        if !knows_session(people, &destination) {
            lookup.file(people, &identity, lookup.unheard(&identity, &destination));
        }
    }
    awaiting
}

/// Files every session a list names that `people` lacks, as unheard.
fn add_unlisted(people: &mut Vec<Person>, mentioned: &[(&String, &String)], lookup: &Lookup<'_>) {
    for (identity, destination) in mentioned {
        if destination.is_empty() || knows_session(people, destination) {
            continue;
        }
        lookup.file(people, identity, lookup.unheard(identity, destination));
    }
}

fn knows_session(people: &[Person], destination: &str) -> bool {
    let id = SessionId::new(destination);
    people
        .iter()
        .any(|person| person.sessions.iter().any(|session| session.id == id))
}

/// The human's inbox rows. A reply this session's envoy filed rides on the question
/// it answers, and a question still waiting as a request is left to that request.
fn received_rows(
    entries: Vec<PeekedEntry>,
    is_from_self: impl Fn(&PeerMessage) -> bool,
    waiting: &HashSet<&str>,
) -> Vec<Received> {
    let mut rows: Vec<Received> = Vec::new();
    let mut envoy_replies = Vec::new();
    for entry in entries {
        let EnvelopePayload::Peer(message) = entry.envelope.payload else {
            continue;
        };
        let message = *message;
        if is_from_self(&message) {
            if let Some(question) = message.in_reply_to {
                envoy_replies.push((question, message.content));
            }
            continue;
        }
        if waiting.contains(message.message_id.as_str()) {
            continue;
        }
        rows.push(Received {
            id: MessageId::new(&message.message_id),
            from: SessionId::new(&message.source_destination),
            kind: match message.kind {
                PeerKind::Message | PeerKind::Task => MessageKind::Message,
                PeerKind::Ask => MessageKind::Question,
                PeerKind::Reply => MessageKind::Reply,
                PeerKind::Bulletin => MessageKind::Bulletin,
            },
            text: message.content,
            at: SystemTime::from(entry.envelope.timestamp),
            new: entry.new,
            model_unread: entry.unread_by_model,
            envoy_reply: None,
            via_mailbox: message.via == PeerVia::StoreAndForward,
        });
    }
    for (question, reply) in envoy_replies {
        if let Some(row) = rows.iter_mut().find(|row| row.id.as_str() == question) {
            row.envoy_reply = Some(reply);
        }
    }
    rows
}

/// Stored times passed the store's own check on the way in, so `now` stands in only
/// for a time that cannot be read.
fn requests_of(
    inbound: Vec<InboundRecord>,
    knocks: Vec<KnockRecord>,
    now: SystemTime,
) -> Vec<Request> {
    let inbound = inbound.into_iter().map(|record| Request {
        key: RequestKey::Inbound(MessageId::new(&record.id)),
        from: SessionId::new(&record.peer_destination),
        at: record.received_at.time().unwrap_or(now),
        steer: record.steer.as_ref().map(SteerProgress::of),
        kind: match record.kind {
            InboundKind::Question => RequestKind::Question {
                text: record.question,
                envoy_question: record.envoy_question,
            },
            InboundKind::Access => RequestKind::Files {
                paths: record.paths,
                reason: record.reason,
            },
        },
    });
    let knocks = knocks.into_iter().map(|knock| Request {
        key: RequestKey::Knock(SessionId::new(&knock.destination_hash)),
        from: SessionId::new(&knock.destination_hash),
        at: knock.received_at.time().unwrap_or(now),
        kind: RequestKind::Contact { intro: knock.intro },
        steer: None,
    });
    let mut requests: Vec<Request> = inbound.chain(knocks).collect();
    requests.sort_by_key(|request| std::cmp::Reverse(request.at));
    requests
}

fn sent_of(entry: Correlation, now: SystemTime) -> Sent {
    let record = entry.record;
    Sent {
        id: MessageId::new(&record.id),
        to: SessionId::new(&record.peer_destination),
        kind: match record.kind {
            // The screen has no task view; a task awaits its result as a question does.
            CorrelationKind::Ask | CorrelationKind::Task => SentKind::Question,
            CorrelationKind::Message => SentKind::Message,
        },
        sent_by: record.sent_by,
        text: record.question,
        at: record.sent_at.time().unwrap_or(now),
        gives_up_at: record.timeout_at.time(),
        state: match record.state {
            PendingState::Open | PendingState::Accepted => SentState::Open,
            PendingState::Escalated => SentState::Escalated,
            PendingState::Answered => SentState::Answered,
        },
        answer: entry.reply.or(record.reply).map(|reply| reply.content),
    }
}

fn card_of(card: &StatusCard) -> Card {
    Card {
        activity: match card.state.code {
            STATE_IDLE => Activity::Idle,
            STATE_WORKING => Activity::Working,
            _ => Activity::Unknown,
        },
        since: card.state.since_secs.and_then(unix_time),
        objective: card.objective.clone(),
        repo: card.repo.as_ref().map(|repo| Repo {
            name: repo.name.clone(),
            branch: repo.branch.clone(),
        }),
        todo: card.todo.as_ref().map(|todo| Todo {
            goal: todo.goal.clone(),
            done: todo.done,
            total: todo.total,
        }),
        about: card.about.clone(),
        served_at: unix_time(card.served_at_secs),
        work: if card.caps.iter().any(|cap| cap == WORK_CAP) {
            card.work.clone()
        } else {
            None
        },
    }
}

/// A card's seconds come from a peer unclamped, so one past what a time holds is none.
fn unix_time(secs: u64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn envoy_memory_of<E>(stats: Option<Result<(usize, usize), E>>) -> EnvoyMemory {
    match stats {
        None => EnvoyMemory::Off,
        Some(Ok((conversations, users))) => EnvoyMemory::On {
            conversations,
            users,
        },
        Some(Err(_)) => EnvoyMemory::Unreadable,
    }
}

/// With no share root yet, as before the first turn, only the built-in denies are known.
fn read_shares(slot: &MeshSlot, config: &AppConfig, people: &[Person]) -> Shares {
    let builtin_deny = builtin_denies();
    let Some((_, locations)) = slot.share_locations(
        || config.mesh.fetch.inbox_dir(),
        |cache_dir| config.mesh.worker.work_root_in(cache_dir),
    ) else {
        return Shares {
            builtin_deny,
            ..Shares::default()
        };
    };
    let global_file = Some(locations.global.clone());
    let workspace_file = Some(locations.workspace.clone());
    let (set, _warning) = ShareSet::load_quietly(locations);
    Shares {
        rules: set
            .entries()
            .into_iter()
            .map(|entry| share_rule_of(entry, people))
            .collect(),
        builtin_deny,
        global_file,
        workspace_file,
        refusal: set.refusal().map(str::to_string),
    }
}

fn share_rule_of(entry: RawEntry, people: &[Person]) -> ShareRule {
    let layer = match entry.layer {
        Layer::Global => ShareLayer::Global,
        Layer::Workspace => ShareLayer::Workspace,
    };
    let kind = match entry.kind {
        RawKind::Allow { pattern, peer } => ShareKind::Allow {
            pattern,
            with: peer.map_or(ShareWith::EveryTrusted, |hash| share_with(hash, people)),
        },
        RawKind::Deny { pattern } => ShareKind::Deny { pattern },
        RawKind::Override { path } => ShareKind::Override { path },
    };
    ShareRule { layer, kind }
}

/// An allow names a user or a session by hash; which one is told by who carries it.
fn share_with(hash: String, people: &[Person]) -> ShareWith {
    let user = UserId::new(&hash);
    if people.iter().any(|person| person.id == user) {
        return ShareWith::User(user);
    }
    if knows_session(people, &hash) {
        return ShareWith::Session(SessionId::new(&hash));
    }
    ShareWith::Unknown(hash)
}

/// What a read of the download folder found, and how much of it that is.
fn downloaded_from(
    read: io::Result<StagedFiles>,
    now: SystemTime,
) -> (Vec<Downloaded>, DownloadsRead) {
    let staged = match read {
        Ok(staged) => staged,
        Err(err) => {
            warn!("Failed to read the mesh download folder: {err}");
            return (Vec::new(), DownloadsRead::Unreadable);
        }
    };
    let files = staged
        .files
        .into_iter()
        .map(|file| downloaded_of(file, now))
        .collect();
    let downloads = if staged.truncated {
        DownloadsRead::Partial
    } else {
        DownloadsRead::Whole
    };
    (files, downloads)
}

/// `now` stands in for a modified time the filesystem does not keep.
fn downloaded_of(file: StagedFile, now: SystemTime) -> Downloaded {
    Downloaded {
        id: DownloadId::new(&format!("{}/{}", file.peer_dir, file.path)),
        from: SessionId::new(&file.peer_dir),
        path: file.path,
        size: file.size,
        modified: file.modified.unwrap_or(now),
    }
}

/// Delivers a direct message with id `id` to `app`'s peer inbox, unread by
/// the user and by the model, for tabs' tests that need a real inbox.
#[cfg(test)]
pub(crate) fn deliver_test_message(app: &AppState, id: &str) {
    app.mesh.peer_inbox().deliver(
        PeerMessage::fixture()
            .with_content(format!("content of {id}"))
            .with_message_id(id.repeat(16)),
    );
}

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod compose_live_tests;

#[cfg(test)]
mod answer_live_tests;

#[cfg(test)]
mod shares_live_tests;

#[cfg(test)]
mod me_live_tests;

#[cfg(test)]
mod requests_live_tests;

#[cfg(test)]
mod two_session_live_tests;

#[cfg(test)]
mod steering_live_tests;

#[cfg(test)]
mod work_live_tests;

#[cfg(test)]
mod awaiting_live_tests;

#[cfg(test)]
mod invites_live_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mesh::PEER_STALE_AFTER;
    use crate::mesh::Rfc3339;
    use crate::mesh::card::{CardRepo, CardState, CardTodo, STATE_UNKNOWN};
    use crate::mesh::inbox::InboxStaging;
    use crate::mesh::message::PeerInbox;
    use crate::mesh::pending::PendingRecord;
    use crate::mesh::test_support::{TempDir, TrustList};
    use crate::mesh::work::fields::ProfileDescriptor;
    use crate::mesh::work::queue::{WorkQueue, work_queue_dir};
    use crate::testing::TestConfigDirGuard;
    use crate::worker::owner::CardListing;
    use serial_test::serial;
    use std::collections::BTreeSet;
    use std::fs;

    const WORKER_YAML: &str = "mesh:
  worker:
    enabled: true
    default_profile: review-pr
    profiles:
    - name: review-pr
      macro: [\"Review PR {{pr}}\"]
      params:
        pr: {type: uint, required: true}
    - name: docs-build
      macro: [\"Build the docs\"]
";

    fn worker_config() -> WorkerConfig {
        Config::load_from_str(WORKER_YAML).unwrap().mesh.worker
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn hash(byte: &str) -> String {
        byte.repeat(16)
    }

    fn peer(destination: &str, last_seen: SystemTime) -> PeerRecord {
        PeerRecord {
            destination_hash: destination.to_string(),
            identity_hash: hash("ee"),
            name_hash: String::new(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
            compatibility: Default::default(),
            retired_hops: None,
            first_seen: last_seen,
            last_seen,
            left_at: None,
            served_instances: BTreeSet::new(),
        }
    }

    fn lookup(own_identity: &str, trust: Arc<TrustStore>) -> Lookup<'_> {
        Lookup {
            namer: Namer::default(),
            trust,
            own_identity,
            own_destination: hash("00"),
            excluded_here: BTreeSet::new(),
        }
    }

    #[test]
    fn presence_is_left_then_quiet_then_online() {
        let now = at(1_000_000);
        let fresh = now - PEER_STALE_AFTER + Duration::from_secs(1);
        let future = now + Duration::from_secs(60);
        assert_eq!(presence_of(&peer("a", fresh), now), Presence::Online);
        let stale = now - PEER_STALE_AFTER;
        assert_eq!(presence_of(&peer("a", stale), now), Presence::Quiet);
        assert_eq!(presence_of(&peer("a", future), now), Presence::Online);
        let mut left = peer("a", now);
        left.left_at = Some(now);
        assert_eq!(presence_of(&left, now), Presence::Left);
    }

    #[test]
    fn standing_follows_the_trust_list_and_your_own_identity_is_me() {
        let (me, trusted, known, blocked_user) = (hash("01"), hash("02"), hash("03"), hash("04"));
        let (trusted_at, known_at, denied_at) = (hash("a2"), hash("a3"), hash("a5"));
        let (trust, _tmp) = TrustList::default()
            .destination(&trusted_at, &trusted)
            .identity(&known, false)
            .deny(&denied_at)
            .block(&blocked_user)
            .open("view-standing");
        let lookup = lookup(&me, trust);
        let cases = [
            (&me, &hash("a1"), Standing::Me),
            (&trusted, &trusted_at, Standing::Trusted),
            (&known, &known_at, Standing::Known),
            (&hash("09"), &hash("a9"), Standing::Untrusted),
            (&hash("06"), &denied_at, Standing::Blocked),
            (&blocked_user, &hash("a4"), Standing::Blocked),
        ];
        for (identity, destination, want) in cases {
            assert_eq!(lookup.standing(identity, destination), want, "{identity}");
        }
    }

    #[test]
    fn is_online_peer_skips_this_session_and_counts_every_standing() {
        let now = at(1_000_000);
        let own = hash("00");
        assert!(!is_online_peer(&peer(&own, now), &own, now));
        let shouted = peer(&own.to_ascii_uppercase(), now);
        assert!(!is_online_peer(&shouted, &own, now));
        assert!(is_online_peer(&peer(&hash("0a"), now), &own, now));
        let quiet = peer(&hash("0b"), now - PEER_STALE_AFTER);
        assert!(!is_online_peer(&quiet, &own, now));
    }

    #[tokio::test]
    #[serial]
    async fn with_the_mesh_off_a_load_reads_only_config_and_nobody_is_online() {
        let _guard = TestConfigDirGuard::new("view-load-off-nobody-online");
        let app = AppState::test_default();
        let view = load(&app).await.unwrap();
        assert!(!view.on && view.me.this.is_none());
        assert!(view.people.is_empty() && view.received.is_empty());
        assert!(view.requests.is_empty() && view.sent.is_empty());
        assert_eq!(view.shares, Shares::default());
        assert_eq!(view.me.envoy.brief_mode, MeshBrief::default());
        let rows = mesh_settings_rows(&MeshConfig::default());
        assert_eq!(view.me.settings.len(), rows.len());
        assert_eq!(online_count(&app.mesh), 0);
    }

    #[tokio::test]
    #[serial]
    async fn with_the_mesh_off_a_load_says_whether_the_config_starts_it() {
        let _guard = TestConfigDirGuard::new("view-load-off-config-flag");
        for enabled in [false, true] {
            let app = AppState::test_with(|config| config.mesh.enabled = enabled);
            assert_eq!(load(&app).await.unwrap().enabled_in_config, enabled);
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_area_reads_whether_the_config_starts_the_mesh_from_the_request_context() {
        use crate::config::{RequestContext, WorkingMode};

        let _guard = TestConfigDirGuard::new("view-load-off-request-context");
        let app = AppState::test_with(|config| config.mesh.enabled = false);
        let mut ctx = RequestContext::new(app, WorkingMode::Repl);
        ctx.mesh_enabled_in_config = true;
        let data = super::super::load(&ctx).await.unwrap();
        assert_eq!(*data.view, super::super::fixtures::off_enabled());
    }

    #[test]
    fn invites_of_carries_each_row_or_the_reason_the_store_could_not_be_read() {
        let row = InviteRow {
            label: Some("Sam".to_string()),
            trusts: InviteScope::Session,
            uses_left: 1,
            expires_in: Some(Duration::from_secs(60)),
            made_ago: None,
            id: "3fa9c1".to_string(),
        };
        let want = Invite {
            label: Some("Sam".to_string()),
            trusts: InviteScope::Session,
            uses_left: 1,
            expires_in: Some(Duration::from_secs(60)),
            made_ago: None,
            id: "3fa9c1".to_string(),
        };
        assert_eq!(invites_of(Ok(vec![row])), (vec![want], None));
        let refused = invites_of(Err(anyhow::anyhow!("unreadable").context("invites.jsonl")));
        let want = Some("invites.jsonl: unreadable".to_string());
        assert_eq!(refused, (Vec::new(), want));
    }

    #[test]
    fn network_of_carries_each_entry_or_the_reason_it_could_not_be_read() {
        use crate::repl::mesh::NetworkRow;

        let entry = AddedEntry {
            name: "Arborisis Belgium".to_string(),
            host: "rns.arborisis.com".to_string(),
            port: Some(4242),
            keep: true,
        };
        let list = NetworkList {
            path: PathBuf::from("/etc/rns/config"),
            rows: vec![NetworkRow {
                entry: entry.clone(),
                state: EntryState::NotConnected,
            }],
            discovery: true,
        };
        let want = Network {
            path: PathBuf::from("/etc/rns/config"),
            entries: vec![NetworkEntry {
                entry,
                state: EntryState::NotConnected,
            }],
            discovery: true,
        };
        assert_eq!(network_of(Ok(list)), (want, None));
        let refused = network_of(Err(anyhow::anyhow!("no config")));
        assert_eq!(refused, (Network::default(), Some("no config".to_string())));
    }

    #[test]
    fn network_of_an_empty_list_keeps_the_path_and_gives_no_entries() {
        let list = NetworkList {
            path: PathBuf::from("/etc/rns/config"),
            rows: vec![],
            discovery: false,
        };
        let want = Network {
            path: PathBuf::from("/etc/rns/config"),
            entries: vec![],
            discovery: false,
        };
        assert_eq!(network_of(Ok(list)), (want, None));
    }

    fn sent_task(id: &str, reply: Option<&str>) -> SentTask {
        SentTask {
            id: id.to_string(),
            worker_identity: "CD".repeat(16),
            worker_destination: "AB".repeat(16),
            profile: Some("review-pr".to_string()),
            state: TaskState::Answered,
            sent_by: SentBy::Model,
            sent_at: Rfc3339::at(at(100)),
            question: "fix the build".to_string(),
            reply: reply.map(|reply| {
                PeerMessage::fixture()
                    .with_message_id(reply)
                    .with_kind(PeerKind::Reply)
                    .with_in_reply_to(Some(id.to_string()))
                    .with_content("done")
            }),
            last_notice: "Maki answered task t1.".to_string(),
        }
    }

    #[test]
    fn tasks_sent_of_copies_each_task_with_its_ids_lowered() {
        let task = sent_task("t1", Some("r1"));
        let reply = task.reply.clone();
        let want = TaskSent {
            id: "t1".to_string(),
            worker: UserId::new(&"cd".repeat(16)),
            to: SessionId::new(&"ab".repeat(16)),
            profile: Some("review-pr".to_string()),
            state: TaskState::Answered,
            sent_by: SentBy::Model,
            at: at(100),
            question: "fix the build".to_string(),
            reply,
            last_notice: "Maki answered task t1.".to_string(),
            reply_entry: None,
            new: false,
        };
        assert_eq!(tasks_sent_of(vec![task], &[], at(500)), [want]);
    }

    #[test]
    fn tasks_sent_of_reads_a_send_time_it_cannot_parse_as_now() {
        let task = SentTask {
            sent_at: Rfc3339::from("yesterday"),
            ..sent_task("t1", None)
        };
        assert_eq!(tasks_sent_of(vec![task], &[], at(500))[0].at, at(500));
    }

    #[test]
    fn tasks_sent_of_finds_the_inbox_entry_of_each_reply_and_whether_it_is_new() {
        let inbox = PeerInbox::default();
        inbox.deliver(delivered("r-read", PeerKind::Reply));
        inbox.read_for_human();
        inbox.deliver(delivered("r-new", PeerKind::Reply));
        let tasks = vec![
            sent_task("t-read", Some("r-read")),
            sent_task("t-new", Some("r-new")),
            sent_task("t-gone", Some("r-gone")),
            sent_task("t-open", None),
        ];
        let rows: Vec<_> = tasks_sent_of(tasks, &inbox.peek(), at(500))
            .into_iter()
            .map(|task| (task.id, task.reply_entry, task.new))
            .collect();
        assert_eq!(
            rows,
            [
                ("t-read".to_string(), Some(MessageId::new("r-read")), false),
                ("t-new".to_string(), Some(MessageId::new("r-new")), true),
                ("t-gone".to_string(), None, false),
                ("t-open".to_string(), None, false),
            ]
        );
    }

    #[tokio::test]
    async fn tasks_here_of_reads_a_missing_queue_as_empty_and_keeps_why_one_is_unreadable() {
        let tmp = TempDir::new("view-tasks-here");
        let runs = RunsPaths::under(&tmp.path);
        let read = tasks_here_of(queue_view(&tmp.path, &runs, None).await);
        assert_eq!(read, (TasksHere::default(), None));

        let dir = work_queue_dir(&tmp.path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("queue.json"), "not json").unwrap();
        let why = WorkQueue::open(&tmp.path).err().unwrap().to_string();
        let read = tasks_here_of(queue_view(&tmp.path, &runs, None).await);
        assert_eq!(read, (TasksHere::default(), Some(why)));
    }

    #[test]
    fn tasks_here_of_carries_every_row_and_load() {
        let row = QueueRow {
            id: "t1".to_string(),
            requester: "cd".repeat(16),
            profile: "review-pr".to_string(),
            state: "running",
            run_id: Some(7),
            box_name: None,
        };
        let load = RequesterLoad {
            identity: "cd".repeat(16),
            queued: 0,
            running: 1,
            limit: Some(2),
        };
        let view = QueueView {
            tasks: vec![row.clone()],
            requesters: vec![load.clone()],
        };
        let want = TasksHere {
            tasks: vec![row],
            requesters: vec![load],
        };
        assert_eq!(tasks_here_of(Ok(view)), (want, None));
    }

    fn delivered(id: &str, kind: PeerKind) -> PeerMessage {
        PeerMessage::fixture()
            .with_message_id(id)
            .with_kind(kind)
            .with_source_destination(hash("b1"))
    }

    fn peeked(messages: Vec<PeerMessage>) -> Vec<PeekedEntry> {
        let inbox = PeerInbox::default();
        for message in messages {
            inbox.deliver(message);
        }
        inbox.peek()
    }

    #[test]
    fn received_pairs_envoy_replies_and_leaves_waiting_questions_to_requests() {
        let reply = PeerMessage::fixture()
            .with_message_id("r1")
            .with_kind(PeerKind::Reply)
            .with_in_reply_to(Some("q1".to_string()))
            .with_content("not today");
        let entries = peeked(vec![
            delivered("q1", PeerKind::Ask),
            reply.clone(),
            delivered("q2", PeerKind::Ask),
            delivered("b1", PeerKind::Bulletin),
        ]);
        let waiting = HashSet::from(["q2"]);
        let rows = received_rows(entries, |message| *message == reply, &waiting);
        let kinds: Vec<_> = rows.iter().map(|row| (row.id.as_str(), row.kind)).collect();
        assert_eq!(
            kinds,
            [("q1", MessageKind::Question), ("b1", MessageKind::Bulletin)]
        );
        assert_eq!(rows[0].envoy_reply.as_deref(), Some("not today"));
        assert!(rows.iter().all(|row| row.new && row.model_unread));
        assert_eq!(rows[0].from, SessionId::new(&hash("b1")));
    }

    #[test]
    fn reading_received_moves_neither_mark() {
        let slot = MeshSlot::default();
        let inbox = slot.peer_inbox();
        inbox.deliver(delivered("m1", PeerKind::Message));
        let read = || received_rows(inbox.peek(), |_| false, &HashSet::new());
        assert_eq!((read().len(), read().len()), (1, 1));
        let view = inbox.human_view();
        assert_eq!((view.unseen, view.unread_by_model), (1, 1));
    }

    fn inbound(id: &str, kind: InboundKind, received: u64) -> InboundRecord {
        InboundRecord {
            version: 3,
            id: id.to_string(),
            peer_destination: hash("c1"),
            peer_identity: hash("c2"),
            thread: "t".to_string(),
            question: "may I?".to_string(),
            envoy_question: "let them?".to_string(),
            received_at: Rfc3339::at(at(received)),
            kind,
            paths: vec!["docs/a.md".to_string()],
            reason: "to read".to_string(),
            session_thread: String::new(),
            class: crate::mesh::pending::EscalationClass::Unclassified,
            steer: None,
        }
    }

    #[test]
    fn requests_map_questions_access_and_knocks_newest_first() {
        let knock = KnockRecord {
            version: 1,
            received_at: Rfc3339::at(at(300)),
            identity_hash: hash("d2"),
            destination_hash: hash("d1"),
            name_hash: String::new(),
            display_name: None,
            intro: Some("hello".to_string()),
            hops: 0,
        };
        let requests = requests_of(
            vec![
                inbound("q", InboundKind::Question, 100),
                inbound("f", InboundKind::Access, 200),
            ],
            vec![knock],
            at(1_000),
        );
        let keys: Vec<_> = requests.iter().map(|request| request.key.clone()).collect();
        assert_eq!(
            keys,
            [
                RequestKey::Knock(SessionId::new(&hash("d1"))),
                RequestKey::Inbound(MessageId::new("f")),
                RequestKey::Inbound(MessageId::new("q")),
            ]
        );
        assert_eq!(requests[0].at, at(300));
        let contact = &requests[0].kind;
        assert!(matches!(contact, RequestKind::Contact { intro: Some(_) }));
        assert!(matches!(&requests[1].kind, RequestKind::Files { paths, .. } if paths.len() == 1));
        assert!(matches!(&requests[2].kind, RequestKind::Question { .. }));
        assert_eq!(requests[2].from, SessionId::new(&hash("c1")));
    }

    #[test]
    fn sent_maps_kind_state_timeout_and_answer() {
        let record = PendingRecord {
            version: 1,
            id: "s1".to_string(),
            peer_destination: hash("e1"),
            peer_identity: hash("e2"),
            thread: "s1".to_string(),
            question: "when?".to_string(),
            sent_at: Rfc3339::at(at(100)),
            timeout_at: Rfc3339::at(at(500)),
            state: PendingState::Answered,
            reply: None,
            kind: CorrelationKind::Ask,
            sent_by: SentBy::Model,
            profile: None,
        };
        let reply = Some(PeerMessage::fixture().with_content("Friday"));
        let sent = sent_of(Correlation { record, reply }, at(1_000));
        let want = (SentKind::Question, SentState::Answered);
        assert_eq!((sent.kind, sent.state), want);
        assert_eq!(sent.sent_by, SentBy::Model);
        assert_eq!((sent.at, sent.gives_up_at), (at(100), Some(at(500))));
        assert_eq!(sent.answer.as_deref(), Some("Friday"));
        assert_eq!(sent.to, SessionId::new(&hash("e1")));
    }

    fn status_card(code: u64) -> StatusCard {
        StatusCard {
            display_name: None,
            session: None,
            person_name: None,
            objective: Some("ship".to_string()),
            state: CardState {
                code,
                since_secs: Some(100),
            },
            repo: Some(CardRepo {
                name: "coyote".to_string(),
                branch: None,
            }),
            todo: Some(CardTodo {
                goal: None,
                done: 2,
                total: 5,
            }),
            about: None,
            caps: Vec::new(),
            snapshot_age_secs: None,
            served_at_secs: 200,
            work: None,
        }
    }

    #[test]
    fn card_maps_each_state_code_and_its_times() {
        for (code, want) in [
            (STATE_IDLE, Activity::Idle),
            (STATE_WORKING, Activity::Working),
            (STATE_UNKNOWN, Activity::Unknown),
            (99, Activity::Unknown),
        ] {
            assert_eq!(card_of(&status_card(code)).activity, want, "{code}");
        }
        let card = card_of(&status_card(STATE_WORKING));
        assert_eq!((card.since, card.served_at), (Some(at(100)), Some(at(200))));
        assert_eq!(card.todo.map(|todo| (todo.done, todo.total)), Some((2, 5)));
        assert_eq!(card.repo.map(|repo| repo.name), Some("coyote".to_string()));
        let mut far = status_card(STATE_IDLE);
        far.served_at_secs = u64::MAX;
        assert_eq!(card_of(&far).served_at, None);
    }

    #[test]
    fn a_card_offers_work_only_when_it_lists_the_work_capability() {
        let offer = WorkOffer {
            profiles: vec![ProfileDescriptor {
                name: "review-pr".to_string(),
                default: true,
                params: None,
            }],
        };
        let mut card = status_card(STATE_IDLE);
        card.work = Some(offer.clone());
        card.caps = vec!["message".to_string()];
        assert_eq!(card_of(&card).work, None);
        card.caps.push(WORK_CAP.to_string());
        assert_eq!(card_of(&card).work, Some(offer));
    }

    #[test]
    fn the_off_view_reads_the_worker_and_its_profiles_from_the_config() {
        let mut config = AppConfig::default();
        config.mesh.worker = worker_config();

        let work = off_view(&config).work;

        assert_eq!(
            work.worker,
            Worker {
                enabled: true,
                default_profile: Some("review-pr".to_string()),
            }
        );
        let names: Vec<_> = (work.profiles.unwrap().into_iter())
            .map(|row| (row.name, row.default, row.card))
            .collect();
        assert_eq!(
            names,
            [
                ("review-pr".to_string(), true, CardListing::WithParams),
                ("docs-build".to_string(), false, CardListing::WithParams),
            ]
        );
        assert!(work.grants.is_empty() && work.people.is_empty());
    }

    #[test]
    fn the_off_view_says_why_the_profiles_do_not_compile() {
        let mut config = AppConfig::default();
        config.mesh.worker = worker_config();
        config.mesh.worker.profiles[0].macro_lines = vec!["Review {{missing}}".to_string()];

        let profiles = off_view(&config).work.profiles;

        let err = profiles.unwrap_err();
        assert!(
            err.starts_with("The profiles in mesh.worker.profiles do not compile"),
            "{err}"
        );
    }

    #[test]
    fn a_share_rule_keeps_its_layer_and_names_who_it_is_shared_with() {
        let me = hash("01");
        let (trust, _tmp) = TrustList::default().open("view-shares");
        let (user, session) = (hash("f1"), hash("f2"));
        let mut people = Vec::new();
        add_unlisted(&mut people, &[(&user, &session)], &lookup(&me, trust));
        let allow = |peer: Option<String>| RawEntry {
            layer: Layer::Workspace,
            kind: RawKind::Allow {
                pattern: "docs/**".to_string(),
                peer,
            },
        };
        let with = |entry| match share_rule_of(entry, &people).kind {
            ShareKind::Allow { with, .. } => with,
            other => panic!("not an allow: {other:?}"),
        };
        let rule = share_rule_of(allow(None), &people);
        assert_eq!(rule.layer, ShareLayer::Workspace);
        let session_id = SessionId::new(&session);
        let cases = [
            (None, ShareWith::EveryTrusted),
            (Some(user.clone()), ShareWith::User(UserId::new(&user))),
            (Some(session.clone()), ShareWith::Session(session_id)),
            (Some(hash("f3")), ShareWith::Unknown(hash("f3"))),
        ];
        for (peer, want) in cases {
            assert_eq!(with(allow(peer)), want);
        }
    }

    #[test]
    fn envoy_memory_maps_off_counts_and_unreadable() {
        assert_eq!(envoy_memory_of::<()>(None), EnvoyMemory::Off);
        let counted = EnvoyMemory::On {
            conversations: 7,
            users: 3,
        };
        assert_eq!(envoy_memory_of::<()>(Some(Ok((7, 3)))), counted);
        assert_eq!(envoy_memory_of(Some(Err(()))), EnvoyMemory::Unreadable);
    }

    #[test]
    fn every_session_a_list_names_is_in_people() {
        let me = hash("01");
        let (trust, _tmp) = TrustList::default().open("view-unlisted");
        let lookup = lookup(&me, trust);
        let (stranger, stranger_at, mine_at) = (hash("07"), hash("b7"), hash("b1"));
        let (known, known_at, none) = (hash("f1"), hash("f2"), String::new());
        let mut people = Vec::new();
        let mentioned = [
            (&known, &known_at),
            (&stranger, &stranger_at),
            (&stranger, &stranger_at),
            (&me, &mine_at),
            (&stranger, &none),
        ];
        add_unlisted(&mut people, &mentioned, &lookup);
        let view = MeshView {
            people,
            ..MeshView::default()
        };
        let (person, session) = view.session(&SessionId::new(&stranger_at)).unwrap();
        assert_eq!(person.id, UserId::new(&stranger));
        assert_eq!(person.sessions.len(), 1, "a session is filed once");
        let want = (Standing::Untrusted, Presence::Unheard);
        assert_eq!((session.standing, session.presence), want);
        let (_, mine) = view.session(&SessionId::new(&mine_at)).unwrap();
        assert_eq!(mine.standing, Standing::Me);
        assert_eq!(view.people.len(), 3);
    }

    #[test]
    fn only_pins_of_listed_sessions_show_and_an_unreadable_pin_file_pins_none() {
        let me = hash("01");
        let (trust, _tmp) = TrustList::default().open("view-pins");
        let lookup = lookup(&me, trust);
        let (peer, listed, gone) = (hash("07"), hash("c1"), hash("c2"));
        let mut people = Vec::new();
        lookup.file(&mut people, &peer, lookup.unheard(&peer, &listed));
        let missing = crate::utils::temp_file("view-pins", ".yaml");
        let mut store = MeshPinStore::load_from(missing).unwrap();
        store.toggle(&gone);
        store.toggle(&listed);

        let shown = pins_of(Ok(store), &people);
        assert_eq!(shown, (vec![SessionId::new(&listed)], None));

        let (pinned, refusal) = pins_of(Err(anyhow::anyhow!("unreadable")), &people);
        assert!(pinned.is_empty());
        assert!(refusal.is_some());
    }

    #[test]
    fn a_review_record_with_an_unreadable_time_is_left_out() {
        use crate::mesh::rfc3339_utc;
        use crate::mesh::steering::SteerHandle;
        use crate::mesh::steering::review::{Disposition, STEER_REVIEW_RECORD_VERSION};

        let record = |correlation_id: &str, answered_at: String| ReviewRecord {
            version: STEER_REVIEW_RECORD_VERSION,
            handle: SteerHandle::mint(&hash("ee"), &hash("07"), correlation_id).unwrap(),
            title: String::new(),
            question: format!("Question {correlation_id}?"),
            answered_by: AnsweredBy::Model,
            disposition: Disposition::Answered,
            answer: "Yes.".to_string(),
            answered_at,
            delivered_to: None,
        };
        let reviewed = vec![
            record("s-good", rfc3339_utc(at(1_700_000_000))),
            record("s-bad", "not a time".to_string()),
        ];

        let (rows, refusal) = settled_from(Ok(reviewed));

        assert_eq!(refusal, None);
        let [row] = rows.as_slice() else {
            panic!("{rows:?}");
        };
        assert_eq!(row.text, "Question s-good?");
        assert_eq!(row.settled_at, at(1_700_000_000));
    }

    #[test]
    fn settled_steers_are_listed_newest_first() {
        use crate::mesh::rfc3339_utc;
        use crate::mesh::steering::SteerHandle;
        use crate::mesh::steering::review::{Disposition, STEER_REVIEW_RECORD_VERSION};

        let record = |correlation_id: &str, secs: u64| ReviewRecord {
            version: STEER_REVIEW_RECORD_VERSION,
            handle: SteerHandle::mint(&hash("ee"), &hash("07"), correlation_id).unwrap(),
            title: String::new(),
            question: format!("Question {correlation_id}?"),
            answered_by: AnsweredBy::Model,
            disposition: Disposition::Answered,
            answer: "Yes.".to_string(),
            answered_at: rfc3339_utc(at(secs)),
            delivered_to: None,
        };
        let reviewed = vec![
            record("s-old", 1_700_000_000),
            record("s-new", 1_700_000_600),
        ];

        let (rows, _) = settled_from(Ok(reviewed));

        let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(texts, ["Question s-new?", "Question s-old?"]);
    }

    #[test]
    fn a_staged_file_maps_to_the_session_its_folder_is_named_for() {
        let destination = hash("a7");
        let staged = StagedFile {
            peer_dir: destination.clone(),
            path: "docs/notes.md".to_string(),
            size: 4_096,
            modified: Some(at(1_000)),
        };
        let undated = StagedFile {
            modified: None,
            ..staged.clone()
        };

        let file = downloaded_of(staged, at(2_000));

        assert_eq!(file.from, SessionId::new(&destination));
        assert_eq!(file.path, "docs/notes.md");
        assert_eq!(file.size, 4_096);
        assert_eq!(file.modified, at(1_000));
        assert_eq!(
            file.id,
            DownloadId::new(&format!("{destination}/docs/notes.md"))
        );
        assert_eq!(downloaded_of(undated, at(2_000)).modified, at(2_000));
    }

    #[test]
    fn the_download_folder_reads_whole_partial_or_unreadable() {
        let tmp = TempDir::new("view-downloads");
        let destination = hash("a7");
        let root = tmp.path.join("inbox");
        fs::create_dir_all(root.join(&destination).join("docs")).unwrap();
        fs::write(
            root.join(&destination).join("docs").join("notes.md"),
            "notes",
        )
        .unwrap();

        let (files, read) = downloaded_from(InboxStaging::new(root).staged_files(), at(2_000));

        assert_eq!(read, DownloadsRead::Whole);
        let listed: Vec<(&SessionId, &str, u64)> = files
            .iter()
            .map(|file| (&file.from, file.path.as_str(), file.size))
            .collect();
        assert_eq!(
            listed,
            [(&SessionId::new(&destination), "docs/notes.md", 5)]
        );

        let cut = StagedFiles {
            files: Vec::new(),
            truncated: true,
        };
        assert_eq!(
            downloaded_from(Ok(cut), at(2_000)).1,
            DownloadsRead::Partial
        );

        let not_a_folder = tmp.path.join("not-a-folder");
        fs::write(&not_a_folder, "a file where the folder should be").unwrap();
        let (files, read) =
            downloaded_from(InboxStaging::new(not_a_folder).staged_files(), at(2_000));
        assert_eq!(read, DownloadsRead::Unreadable);
        assert!(files.is_empty());
    }
}
