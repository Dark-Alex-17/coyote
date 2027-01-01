use crate::mesh::brief::{Digest, digest_objective_for};
use crate::mesh::decline::{DeclineKind, DeclineLog, PeerDecline};
use crate::mesh::node::{MeshRuntime, MeshSlot};
use crate::mesh::request::{
    AdmittedRequest, DispatchError, Handler, NAME_HASH_LEN, Reply, RequestError, RequestOptions,
    STATUS_PATH, request_remedy, short,
};
use crate::mesh::route::Route;
use crate::mesh::snapshot::{MeshSnapshot, TurnState};
use crate::mesh::steering::Policy;
use crate::mesh::trust::{Decision, TrustStore};
use crate::mesh::wire::{Dupes, MapBuilder, MapReader};
use crate::mesh::work::card::{WorkOffer, work_card_field};
use crate::mesh::work::fields::ProfileDescriptor;
use crate::mesh::work::grant::{Acceptance, work_acceptance};
use crate::mesh::work::profile::ProfileSet;
use crate::mesh::{destination_address, display_text, redact_hashes};

use async_trait::async_trait;
use rmpv::Value;
use rns_transport::destination::DestinationDesc;
use rns_transport::hash::AddressHash;
use rns_transport::identity::Identity;
use std::fmt;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The card's own schema version, evolving under the one mesh protocol version the
/// envelope carries.
pub(crate) const STATUS_CARD_VERSION: u64 = 1;

/// `state.code` values. A code point is never renumbered or reused; new ones are only
/// appended, and a reader keeps a code it does not know rather than refusing the card.
pub(crate) const STATE_UNKNOWN: u64 = 0;
pub(crate) const STATE_IDLE: u64 = 1;
pub(crate) const STATE_WORKING: u64 = 2;

/// The word a known state code is shown as. `STATE_UNKNOWN` has none, like any code this
/// reader does not know; each rendering decides what such a code shows. A new `STATE_*`
/// code needs a word here.
pub(crate) fn state_label(code: u64) -> Option<&'static str> {
    match code {
        STATE_IDLE => Some("idle"),
        STATE_WORKING => Some("working"),
        _ => None,
    }
}

/// Caps on the text the card carries, in characters, applied on the serving side.
/// `DISPLAY_NAME_MAX_CHARS` is the peer-facing cap; announces enforce a separate 64-byte
/// limit (`MAX_DISPLAY_NAME_BYTES`) at startup.
pub(crate) const DISPLAY_NAME_MAX_CHARS: usize = 64;
pub(crate) const OBJECTIVE_MAX_CHARS: usize = 280;
pub(crate) const REPO_NAME_MAX_CHARS: usize = 64;
pub(crate) const PLAN_TITLE_MAX_CHARS: usize = 120;
pub(crate) const BRANCH_MAX_CHARS: usize = 64;
pub(crate) const TODO_GOAL_MAX_CHARS: usize = 280;
pub(crate) const ABOUT_MAX_CHARS: usize = 200;
pub(crate) const CAPS_MAX_ENTRIES: usize = 16;
pub(crate) const CAP_MAX_CHARS: usize = 32;
/// Cap on a person's or a session's name, in characters after `display_text` cleaning:
/// the owner's alias and the `session` and `person_name` names a card advertises.
pub(crate) const NAME_MAX_CHARS: usize = 64;
/// Heads the line naming the session a card advertises, as against the bare `session`
/// key, which always holds your own name for it.
pub(crate) const ADVERTISED_SESSION_LABEL: &str = "advertised session: ";
/// Heads the line naming the user a card advertises, as against the bare `user` key.
pub(crate) const ADVERTISED_USER_LABEL: &str = "advertised user: ";
/// Most `/status` requests in flight at once from one caller: a `mesh__peers` listing
/// with its cards, or the background card fetches.
pub(crate) const STATUS_MAX_CONCURRENCY: usize = 4;
/// Every key `StatusCard` encodes, in the order it writes them. An extra field under
/// one of these is left out: peers read a repeated key differently.
const BASE_CARD_KEYS: [&str; 12] = [
    "v",
    "display_name",
    "session",
    "person_name",
    "objective",
    "state",
    "repo",
    "todo",
    "about",
    "caps",
    "snapshot_age_secs",
    "served_at_secs",
];
/// The cap a requester the session would take steers from is shown, after `fetch`.
const STEER_CAP: &str = "steer";

/// What a trusted peer learns about this session when it asks `/status`.
///
/// Wire form: a msgpack map with string keys. `v` (integer) and `served_at_secs` (integer)
/// are required, as is `state` (a map whose `code` is required and `since_secs` optional).
/// `display_name`, `session`, `person_name`, `objective`, `repo` (`name` required, `branch`
/// optional), `todo` (`goal` optional, `done`, `total`), `about`, `caps` and
/// `snapshot_age_secs` are optional and left out when absent; a reader treats a missing key
/// and nil alike, and an empty `caps` list is never emitted.
///
/// Keys a reader does not know are ignored, so a same-version peer may add fields without
/// breaking older readers; a state code or `caps` entry this Coyote does not define is kept
/// as it came for the same reason. A `v` above `STATUS_CARD_VERSION` is refused with an
/// error that names the upgrade.
///
/// The card never carries a path, the working directory, the model, the role, individual
/// todo items or brief text. `repo.name` is the last component of the repository root and
/// nothing more. `session` (the serving session's name, only while `mesh.share_session_name`
/// is on) and `person_name` (`mesh.person_name`, only when configured) are the two names a
/// card may carry; they reach trusted peers only, are never logged, and are never put in an
/// announce, a knock or a message.
///
/// A decoded card is peer-supplied data. Its text has been through `display_text`, so it is
/// clean and within the caps, but the numbers are not clamped. `state.code` is kept as
/// sent, and a code this reader does not know is rendered as unknown. `since_secs`,
/// `snapshot_age_secs` and `served_at_secs` are kept as sent too: clock skew between peers
/// is normal, so no value is refused as too large, and a consumer turning them into ages or
/// instants must use saturating arithmetic. `todo.done` and `todo.total` are the exception
/// and saturate to `u32::MAX` on read.
///
/// `work` is the profiles the peer offers this caller, read by `WorkOffer::from_value`; a
/// `work` value that is malformed or lists no profiles reads as absent and never refuses
/// the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusCard {
    pub display_name: Option<String>,
    pub session: Option<String>,
    pub person_name: Option<String>,
    pub objective: Option<String>,
    pub state: CardState,
    pub repo: Option<CardRepo>,
    pub todo: Option<CardTodo>,
    pub about: Option<String>,
    pub caps: Vec<String>,
    pub work: Option<WorkOffer>,
    pub snapshot_age_secs: Option<u64>,
    pub served_at_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardState {
    pub code: u64,
    pub since_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardRepo {
    pub name: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardTodo {
    pub goal: Option<String>,
    pub done: u32,
    pub total: u32,
}

impl StatusCard {
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Value {
        self.encode(&[])
    }

    /// The one card encoder. `extra_fields` go after `caps` and before
    /// `snapshot_age_secs`, in order; with none the bytes are the base card's. An extra
    /// field whose key the base card or an earlier extra field already uses is left out.
    fn encode(&self, extra_fields: &[(String, Value)]) -> Value {
        let mut card = MapBuilder::default();
        card.push("v", STATUS_CARD_VERSION);
        card.push_opt("display_name", self.display_name.as_deref());
        card.push_opt("session", self.session.as_deref());
        card.push_opt("person_name", self.person_name.as_deref());
        card.push_opt("objective", self.objective.as_deref());
        let mut state = MapBuilder::default();
        state.push("code", self.state.code);
        state.push_opt("since_secs", self.state.since_secs);
        card.push("state", state.finish());
        if let Some(repo) = &self.repo {
            let mut map = MapBuilder::default();
            map.push("name", repo.name.as_str());
            map.push_opt("branch", repo.branch.as_deref());
            card.push("repo", map.finish());
        }
        if let Some(todo) = &self.todo {
            let mut map = MapBuilder::default();
            map.push_opt("goal", todo.goal.as_deref());
            map.push("done", todo.done);
            map.push("total", todo.total);
            card.push("todo", map.finish());
        }
        card.push_opt("about", self.about.as_deref());
        if !self.caps.is_empty() {
            let caps = self.caps.iter().map(|cap| Value::from(cap.as_str()));
            card.push("caps", Value::Array(caps.collect()));
        }
        let mut extra_keys: Vec<&str> = Vec::new();
        for (key, value) in extra_fields {
            if BASE_CARD_KEYS.contains(&key.as_str()) || extra_keys.contains(&key.as_str()) {
                warn!(
                    "Mesh /status left out the extra card field `{key}`: the card already carries that key"
                );
                continue;
            }
            extra_keys.push(key);
            card.push(key, value.clone());
        }
        card.push_opt("snapshot_age_secs", self.snapshot_age_secs);
        card.push("served_at_secs", self.served_at_secs);
        card.finish()
    }

    /// Validates the version first, so a card from a newer Coyote is named as such rather
    /// than failing on whatever the newer layout changed. Every string is sanitised and
    /// capped as if this node had served it; a required string that comes out blank is
    /// malformed. A `plan` map is checked the same way and then dropped.
    pub(crate) fn from_value(value: &Value) -> Result<Self, StatusError> {
        let card = Fields::of(value).ok_or_else(|| malformed("the reply is not a map"))?;
        let version = card.u64("v")?.ok_or_else(|| malformed("`v` is missing"))?;
        if version < 1 {
            return Err(malformed("`v` is 0"));
        }
        if version > STATUS_CARD_VERSION {
            return Err(StatusError::UnsupportedVersion {
                found: version,
                supported: STATUS_CARD_VERSION,
            });
        }
        let state = card
            .map("state")?
            .ok_or_else(|| malformed("`state` is missing"))?;
        let code = state
            .u64("code")?
            .ok_or_else(|| malformed("`state.code` is missing"))?;
        let repo = match card.map("repo")? {
            Some(repo) => Some(CardRepo {
                name: repo
                    .text("name", REPO_NAME_MAX_CHARS)?
                    .ok_or_else(|| malformed("`repo.name` is missing or blank"))?,
                branch: repo.text("branch", BRANCH_MAX_CHARS)?,
            }),
            None => None,
        };
        if let Some(plan) = card.map("plan")? {
            plan.text("title", PLAN_TITLE_MAX_CHARS)?
                .ok_or_else(|| malformed("`plan.title` is missing or blank"))?;
        }
        let todo = match card.map("todo")? {
            Some(todo) => Some(CardTodo {
                goal: todo.text("goal", TODO_GOAL_MAX_CHARS)?,
                done: todo.u32("done")?,
                total: todo.u32("total")?,
            }),
            None => None,
        };
        Ok(Self {
            display_name: card.text("display_name", DISPLAY_NAME_MAX_CHARS)?,
            session: card.text_or_absent("session", NAME_MAX_CHARS),
            person_name: card.text_or_absent("person_name", NAME_MAX_CHARS),
            objective: card.text("objective", OBJECTIVE_MAX_CHARS)?,
            state: CardState {
                code,
                since_secs: state.u64("since_secs")?,
            },
            repo,
            todo,
            about: card.text_or_absent("about", ABOUT_MAX_CHARS),
            caps: card.text_list_or_empty("caps", CAPS_MAX_ENTRIES, CAP_MAX_CHARS),
            work: card.work_or_absent(),
            snapshot_age_secs: card.u64("snapshot_age_secs")?,
            served_at_secs: card
                .u64("served_at_secs")?
                .ok_or_else(|| malformed("`served_at_secs` is missing"))?,
        })
    }
}

fn malformed(reason: &str) -> StatusError {
    StatusError::Malformed(reason.to_string())
}

/// One msgpack map being read as a card or one of its sub-maps. A missing key and a nil
/// value both read as absent; a present value of the wrong type is malformed, except
/// under the `_or_absent` and `_or_empty` readers, which keep the rest of the card.
/// Of a key sent more than once, the first occurrence is the value.
struct Fields<'a>(MapReader<'a>);

impl<'a> Fields<'a> {
    fn of(value: &'a Value) -> Option<Self> {
        MapReader::of(value, Dupes::FirstWins).map(Self)
    }

    /// The string at `key` as `display_text` leaves it; `None` when absent or blank.
    fn text(&self, key: &str, max_chars: usize) -> Result<Option<String>, StatusError> {
        match self.0.str(key) {
            None => Ok(None),
            Some(text) => text
                .map(|text| display_text(text, max_chars))
                .map_err(|_| malformed(&format!("`{key}` is not a string"))),
        }
    }

    /// `text` for a key added after `v: 1` shipped: a value that is not a string reads as
    /// absent, since a reader from before the key would have accepted the card.
    fn text_or_absent(&self, key: &str, max_chars: usize) -> Option<String> {
        match self.0.str(key)? {
            Ok(text) => display_text(text, max_chars),
            Err(_) => {
                debug!("Mesh status card `{key}` is not a string; read as absent");
                None
            }
        }
    }

    /// The strings in the list at `key`, each as `display_text` leaves it, for a key added
    /// after `v: 1` shipped. A value that is not a list reads as no entries, an entry that
    /// is not a string or comes out blank is skipped, and entries past `max_entries` are
    /// dropped; nothing here refuses the card.
    fn text_list_or_empty(&self, key: &str, max_entries: usize, max_chars: usize) -> Vec<String> {
        let Some(entries) = self.0.array(key) else {
            return Vec::new();
        };
        let Ok(entries) = entries else {
            debug!("Mesh status card `{key}` is not a list; read as empty");
            return Vec::new();
        };
        entries
            .iter()
            .take(max_entries)
            .filter_map(|entry| match entry.as_str() {
                Some(text) => display_text(text, max_chars),
                None => {
                    debug!("Mesh status card `{key}` entry is not a string; skipped");
                    None
                }
            })
            .collect()
    }

    /// The `work` offer, absent when `WorkOffer::from_value` refuses it or it lists no
    /// profiles: a sender with none to offer leaves `work` out.
    fn work_or_absent(&self) -> Option<WorkOffer> {
        WorkOffer::from_value(self.0.get("work")?).filter(|offer| !offer.profiles.is_empty())
    }

    fn u64(&self, key: &str) -> Result<Option<u64>, StatusError> {
        self.0
            .u64(key)
            .map(|number| {
                number.map_err(|_| malformed(&format!("`{key}` is not a non-negative integer")))
            })
            .transpose()
    }

    /// The uint at `key`, saturated to `u32::MAX`; missing or nil is malformed.
    fn u32(&self, key: &str) -> Result<u32, StatusError> {
        let number = self
            .u64(key)?
            .ok_or_else(|| malformed(&format!("`{key}` is missing")))?;
        Ok(u32::try_from(number).unwrap_or(u32::MAX))
    }

    fn map(&self, key: &str) -> Result<Option<Fields<'a>>, StatusError> {
        self.0
            .map(key)
            .map(|map| {
                map.map(Fields)
                    .map_err(|_| malformed(&format!("`{key}` is not a map")))
            })
            .transpose()
    }
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn count(items: usize) -> u32 {
    u32::try_from(items).unwrap_or(u32::MAX)
}

/// The card as `.mesh status` shows it, ages in the `age_text` form the rest of `.mesh`
/// uses. Peer-supplied instants may be anything, clock skew included, so every age
/// saturates and an unknown state code is shown as such.
pub(crate) fn render_for_human(card: &StatusCard, now: SystemTime) -> String {
    let age = |then: u64| {
        let then = UNIX_EPOCH
            .checked_add(Duration::from_secs(then))
            .unwrap_or(now);
        crate::mesh::age_text(now, then)
    };
    let mut lines = vec![format!(
        "name: {}",
        card.display_name.as_deref().unwrap_or("(none)")
    )];
    if let Some(session) = &card.session {
        lines.push(format!("{ADVERTISED_SESSION_LABEL}{session}"));
    }
    if let Some(person_name) = &card.person_name {
        lines.push(format!("{ADVERTISED_USER_LABEL}{person_name}"));
    }
    lines.push(format!(
        "objective: {}",
        card.objective.as_deref().unwrap_or("(none)")
    ));
    if let Some(about) = &card.about {
        lines.push(format!("about: {about}"));
    }
    if !card.caps.is_empty() {
        lines.push(format!("caps: {}", card.caps.join(", ")));
    }
    let code = card.state.code;
    let state = match state_label(code) {
        Some(label) => label.to_string(),
        None if code == STATE_UNKNOWN => "unknown".to_string(),
        None => format!("unknown ({code})"),
    };
    lines.push(format!("state: {state}"));
    if let Some(since) = card.state.since_secs {
        lines.push(format!("since: {}", age(since)));
    }
    if let Some(repo) = &card.repo {
        lines.push(match &repo.branch {
            Some(branch) => format!("repo: {} ({branch})", repo.name),
            None => format!("repo: {}", repo.name),
        });
    }
    if let Some(todo) = &card.todo {
        lines.push(match &todo.goal {
            Some(goal) => format!("todo: {}/{} ({goal})", todo.done, todo.total),
            None => format!("todo: {}/{}", todo.done, todo.total),
        });
    }
    if let Some(snapshot_age) = card.snapshot_age_secs {
        lines.push(format!("snapshot: {snapshot_age}s old when served"));
    }
    lines.push(format!("served: {}", age(card.served_at_secs)));
    lines.join("\n")
}

/// The card for `snapshot` as of `now`. The objective is the first of `objective_override`,
/// the snapshot's own objective and `digest_objective` that has any text once sanitised.
/// No snapshot, as before the first turn boundary, still yields a card: state unknown,
/// no objective even when an override is set, and only the fields read from configuration,
/// since a trusted peer asking early is not refused.
/// `session` is the name the snapshot was published with; `person_name` and the
/// no-snapshot `session` come from configuration through `with_configured_names`.
pub(crate) fn build_card(
    snapshot: Option<&MeshSnapshot>,
    objective_override: Option<&str>,
    digest_objective: Option<&str>,
    display_name: Option<&str>,
    about: Option<&str>,
    caps: &[String],
    now: SystemTime,
) -> StatusCard {
    build_requester_card(
        snapshot,
        objective_override,
        digest_objective,
        display_name,
        about,
        RequesterCard {
            caps: caps.to_vec(),
            extra_fields: Vec::new(),
        },
        now,
    )
    .card
}

/// A peer asking for the card, as the dispatcher proved it on the link.
pub(crate) struct Requester {
    pub identity: Identity,
    pub destination: AddressHash,
}

/// `fetch` for every requester, then `steer` for one `policy` would take steers from.
/// The owner's own view (`None`) never shows `steer`, and the policy is loaded only for
/// a requester.
fn requester_caps(requester: Option<&Requester>, policy: impl FnOnce() -> Policy) -> Vec<String> {
    let mut caps = vec!["fetch".to_string()];
    if let Some(requester) = requester
        && policy().may_steer(
            &requester.identity.address_hash.to_hex_string(),
            &requester.destination.to_hex_string(),
        )
    {
        caps.push(STEER_CAP.to_string());
    }
    caps
}

/// Whether `card` advertises `cap`, the one check a requester makes before using a
/// feature an older peer may not serve.
pub(crate) fn has_cap(card: &StatusCard, cap: &str) -> bool {
    card.caps.iter().any(|advertised| advertised == cap)
}

pub(crate) struct RequesterCard {
    pub caps: Vec<String>,
    /// Written after `caps` and before `snapshot_age_secs`, in this order.
    pub extra_fields: Vec<(String, Value)>,
}

/// A card as served to one requester. The extra fields live beside `StatusCard` rather
/// than in it, since a decoded card never carries them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServedCard {
    pub card: StatusCard,
    pub extra_fields: Vec<(String, Value)>,
}

impl ServedCard {
    pub(crate) fn to_value(&self) -> Value {
        self.card.encode(&self.extra_fields)
    }
}

/// `build_card` with the caps and extra fields of one requester's view.
pub(crate) fn build_requester_card(
    snapshot: Option<&MeshSnapshot>,
    objective_override: Option<&str>,
    digest_objective: Option<&str>,
    display_name: Option<&str>,
    about: Option<&str>,
    view: RequesterCard,
    now: SystemTime,
) -> ServedCard {
    let objective = snapshot.and_then(|snapshot| {
        [
            objective_override,
            snapshot.objective.as_deref(),
            digest_objective,
        ]
        .into_iter()
        .flatten()
        .find_map(|text| display_text(text, OBJECTIVE_MAX_CHARS))
    });
    let state = match snapshot.map(|snapshot| snapshot.state) {
        None => CardState {
            code: STATE_UNKNOWN,
            since_secs: None,
        },
        Some(TurnState::Idle { since }) => CardState {
            code: STATE_IDLE,
            since_secs: Some(unix_secs(since)),
        },
        Some(TurnState::Working { since }) => CardState {
            code: STATE_WORKING,
            since_secs: Some(unix_secs(since)),
        },
    };
    let repo = snapshot
        .and_then(|snapshot| snapshot.repo.as_ref())
        .and_then(|repo| {
            let name = repo.root.file_name()?.to_string_lossy();
            Some(CardRepo {
                name: display_text(&name, REPO_NAME_MAX_CHARS)?,
                branch: repo
                    .branch
                    .as_deref()
                    .and_then(|branch| display_text(branch, BRANCH_MAX_CHARS)),
            })
        });
    let todo = snapshot.and_then(|snapshot| {
        let goal = display_text(&snapshot.todo.goal, TODO_GOAL_MAX_CHARS);
        let total = snapshot.todo.total_count();
        if total == 0 && goal.is_none() {
            return None;
        }
        Some(CardTodo {
            goal,
            done: count(snapshot.todo.completed_count()),
            total: count(total),
        })
    });
    let card = StatusCard {
        display_name: display_name.and_then(|name| display_text(name, DISPLAY_NAME_MAX_CHARS)),
        session: snapshot
            .and_then(|snapshot| snapshot.session.as_deref())
            .and_then(card_name),
        person_name: None,
        objective,
        state,
        repo,
        todo,
        about: about.and_then(|about| display_text(about, ABOUT_MAX_CHARS)),
        caps: view.caps,
        work: None,
        snapshot_age_secs: snapshot.map(|snapshot| snapshot.age(now).as_secs()),
        served_at_secs: unix_secs(now),
    };
    ServedCard {
        card,
        extra_fields: view.extra_fields,
    }
}

/// A `session` or `person_name` as the card carries it, on either side.
fn card_name(name: &str) -> Option<String> {
    display_text(name, NAME_MAX_CHARS)
}

impl StatusCard {
    /// The card with the names read from configuration: `person_name` always, and
    /// `unpublished_session`, the shared session name, only when `published` is false,
    /// since a published snapshot carries the session name it was captured with.
    pub(crate) fn with_configured_names(
        mut self,
        person_name: Option<&str>,
        unpublished_session: Option<&str>,
        published: bool,
    ) -> Self {
        self.person_name = person_name.and_then(card_name);
        if !published {
            self.session = unpublished_session.and_then(card_name);
        }
        self
    }

    /// The label this session's owner gave it, which goes on the card in place of the
    /// session name whether or not a snapshot is published.
    pub(crate) fn with_session_label(mut self, label: Option<&str>) -> Self {
        if let Some(label) = label.and_then(card_name) {
            self.session = Some(label);
        }
        self
    }
}

/// Where the status provider reads the session from: the published snapshot and the live
/// values overlaid on it. Everything is owned data, so serving never waits on a turn.
pub(crate) trait CardSource: Send + Sync {
    fn snapshot(&self) -> Option<Arc<MeshSnapshot>>;
    fn objective_override(&self) -> Option<Arc<String>>;
    fn digest(&self) -> Option<Arc<Digest>>;
    fn display_name(&self) -> Option<String>;
    fn about(&self) -> Option<String>;
    /// `mesh.person_name`, when configured.
    fn person_name(&self) -> Option<String>;
    /// The session's name while `mesh.share_session_name` is on, for the card served
    /// before a snapshot is published; `None` while sharing is off.
    fn shared_session(&self) -> Option<String>;
    /// The label this session's owner gave it, read live, while `mesh.share_session_name`
    /// is on; `None` while sharing is off or no label is set.
    fn session_label(&self) -> Option<String> {
        None
    }
    /// What `requester` is shown beyond the shared card. `None` is the owner's own view,
    /// and a requester the source grants nothing extra must get exactly that.
    fn view(&self, requester: Option<&Requester>) -> RequesterCard;
    fn caps(&self) -> Vec<String> {
        self.view(None).caps
    }
}

/// What the slot shows `requester`: `caps`, and the work cap and field to a requester
/// `trust` accepts work from while `offer`, the profiles this node offers, is set. The
/// owner's own view never carries work.
fn slot_view(
    requester: Option<&Requester>,
    caps: Vec<String>,
    trust: Option<&TrustStore>,
    offer: Option<&ProfileSet>,
) -> RequesterCard {
    let base = RequesterCard {
        caps,
        extra_fields: Vec::new(),
    };
    let (Some(requester), Some(trust), Some(offer)) = (requester, trust, offer) else {
        return base;
    };
    let verdict = work_acceptance(
        trust,
        &requester.identity.address_hash.to_hex_string(),
        &requester.destination.to_hex_string(),
        true,
    );
    work_view(base, verdict, &offer.descriptors())
}

/// `base` with `work` appended to its caps and the `work` field to its extra fields when
/// `verdict` accepts, listing only the `offered` profiles the grant covers; any other
/// verdict returns `base` untouched. Only the first covered default stays a default,
/// since a receiver reads several as none.
pub(crate) fn work_view(
    mut base: RequesterCard,
    verdict: Acceptance,
    offered: &[ProfileDescriptor],
) -> RequesterCard {
    let Acceptance::Accept(grant) = verdict else {
        return base;
    };
    let mut default_seen = false;
    let covered: Vec<ProfileDescriptor> = offered
        .iter()
        .filter(|profile| grant.covers(&profile.name))
        .cloned()
        .map(|mut profile| {
            profile.default &= !default_seen;
            default_seen |= profile.default;
            profile
        })
        .collect();
    base.caps.push("work".to_string());
    base.extra_fields.extend(work_card_field(&covered));
    base
}

impl CardSource for MeshSlot {
    fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
        MeshSlot::snapshot(self)
    }

    fn objective_override(&self) -> Option<Arc<String>> {
        MeshSlot::objective_override(self)
    }

    fn digest(&self) -> Option<Arc<Digest>> {
        MeshSlot::digest(self)
    }

    fn display_name(&self) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.display_name().map(str::to_string))
    }

    fn about(&self) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.about().map(str::to_string))
    }

    fn person_name(&self) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.person_name().map(str::to_string))
    }

    fn shared_session(&self) -> Option<String> {
        self.get().and_then(|runtime| runtime.shared_session_name())
    }

    fn session_label(&self) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.shared_session_label())
    }

    fn view(&self, requester: Option<&Requester>) -> RequesterCard {
        let trust = self.get().map(|runtime| runtime.trust());
        let caps = requester_caps(requester, || Policy::load(self));
        slot_view(
            requester,
            caps,
            trust.as_deref(),
            self.work_offer().as_deref(),
        )
    }
}

/// Serves `/status` to whoever the dispatcher has already let through. The request body
/// is ignored: a status request carries nothing. The source is held weakly because the
/// slot owns the runtime that owns the dispatcher that owns this handler; a source that
/// is gone is served the minimal card.
pub(crate) struct StatusHandler {
    source: Weak<dyn CardSource>,
}

impl StatusHandler {
    pub(crate) fn new(source: Weak<dyn CardSource>) -> Self {
        Self { source }
    }

    pub(crate) fn card(&self, now: SystemTime) -> StatusCard {
        self.serve(None, now).card
    }

    pub(crate) fn card_for(&self, requester: Requester, now: SystemTime) -> ServedCard {
        self.serve(Some(&requester), now)
    }

    /// The digest's objective is judged against the one snapshot this card is built from,
    /// so a mode change between two reads of the slot cannot mix them.
    fn serve(&self, requester: Option<&Requester>, now: SystemTime) -> ServedCard {
        let Some(source) = self.source.upgrade() else {
            debug!(
                "Mesh /status served the minimal card: the session slot behind the provider is gone"
            );
            return ServedCard {
                card: build_card(None, None, None, None, None, &[], now),
                extra_fields: Vec::new(),
            };
        };
        let snapshot = source.snapshot();
        let objective_override = source.objective_override();
        let digest = source.digest();
        let digest_objective = snapshot
            .as_deref()
            .and_then(|snapshot| digest_objective_for(snapshot, digest.as_deref()));
        let display_name = source.display_name();
        let about = source.about();
        let view = source.view(requester);
        let served = build_requester_card(
            snapshot.as_deref(),
            objective_override.as_deref().map(String::as_str),
            digest_objective.as_deref(),
            display_name.as_deref(),
            about.as_deref(),
            view,
            now,
        );
        ServedCard {
            card: served
                .card
                .with_configured_names(
                    source.person_name().as_deref(),
                    source.shared_session().as_deref(),
                    snapshot.is_some(),
                )
                .with_session_label(source.session_label().as_deref()),
            extra_fields: served.extra_fields,
        }
    }
}

#[async_trait]
impl Handler for StatusHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let requester = Requester {
            identity: request.identity,
            destination: request.destination_hash,
        };
        Reply::Value(self.card_for(requester, SystemTime::now()).to_value())
    }
}

/// Why a status request did not yield a card. Callers match on this, so it is a closed set
/// rather than `anyhow`; `?` into an `anyhow::Result` still works through `std::error::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StatusError {
    /// The request itself failed: no link, refused with a code other than `NoAccess`, or
    /// this node is not running. A status request is answered live or not at all; nothing
    /// queues it.
    Transport(RequestError),
    /// The peer refused (it answered `NoAccess`: this node trusts it, but it has not
    /// trusted this instance) or the link came up and it did not answer in time. Either
    /// way the remedy is on the peer's side.
    Declined(PeerDecline),
    /// The peer let the request through but nothing there serves `/status`.
    NotServed(DispatchError),
    /// The reply is not a card: not a map, or a required key is missing or the wrong type.
    Malformed(String),
    /// The card was written by a newer Coyote than this one reads. This is the card's
    /// schema version; a mesh protocol mismatch fails as `Transport(UnsupportedVersion)`.
    UnsupportedVersion { found: u64, supported: u64 },
}

impl StatusError {
    /// The sentence as a log line carries it, as `SendError::log_text` writes it.
    pub(crate) fn log_text(&self) -> String {
        self.decline_log_text()
    }
}

impl DeclineLog for StatusError {
    fn declined(&self) -> Option<&PeerDecline> {
        match self {
            Self::Declined(d) => Some(d),
            _ => None,
        }
    }

    fn with_decline(&self, decline: PeerDecline) -> Self {
        Self::Declined(decline)
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err)
                if err.is_retryable_wait() || matches!(err, RequestError::LinkNotOpened(_)) =>
            {
                write!(
                    f,
                    "{err}. {}. A status request is answered live or not at all; nothing queues it for later.",
                    request_remedy(err)
                )
            }
            Self::Transport(err) => write!(
                f,
                "{err}. A status request is answered live or not at all; nothing queues it for later."
            ),
            Self::Declined(d) => write!(
                f,
                "{d} A status request is answered live or not at all; nothing queues it for later."
            ),
            Self::NotServed(DispatchError::NoProvider { path }) => write!(
                f,
                "The session accepted the request but serves nothing at {path}; it may be running an older Coyote without a status provider. mesh__peers --with_status shows its last card; at the prompt .mesh people info <session> does; ask that session's user to upgrade, then try again"
            ),
            Self::NotServed(DispatchError::UnknownPath { path_hash }) => write!(
                f,
                "The session answered unknown_path for path hash {path_hash}, an answer only an older Coyote sends, so it runs a different Coyote from yours; ask that session's user which Coyote they run, and upgrade the older side"
            ),
            Self::Malformed(reason) => write!(
                f,
                "That session's status card could not be read: {reason}. Try again; if it repeats, that session may run a different Coyote"
            ),
            Self::UnsupportedVersion { found, supported } => write!(
                f,
                "That session's status card is a version {found} record but this Coyote reads version {supported}. Upgrade Coyote if that session runs a newer Coyote."
            ),
        }
    }
}

impl std::error::Error for StatusError {}

impl MeshRuntime {
    /// Asks the peer `route` leads to for its status card over a live link with the
    /// default timeouts, raised by the configured ones.
    pub(crate) async fn request_status(&self, route: Route) -> Result<StatusCard, StatusError> {
        let options = route.options(self.request_timeouts().raise(RequestOptions::default()));
        self.request_status_with(&route.desc, options).await
    }

    /// `request_status` with the caller's timeouts. The request goes to the peer directly
    /// and fails typed when it cannot be answered now; it is never held for later. A card
    /// that was read is remembered for `last_card`. Asking by hand lifts the stop a
    /// refusal put on the background card fetch to this destination.
    pub(crate) async fn request_status_with(
        &self,
        destination: &DestinationDesc,
        options: RequestOptions,
    ) -> Result<StatusCard, StatusError> {
        self.card_cadence()
            .lift(&destination.address_hash.to_hex_string());
        self.fetch_status(destination, options).await
    }

    /// The status request itself, for a caller and for the background fetch alike. A
    /// refusal, or no answer at all, stops the background fetch to the destination; a
    /// card read marks the destination as having served this node and keeps the names
    /// it advertises.
    pub(crate) async fn fetch_status(
        &self,
        destination: &DestinationDesc,
        options: RequestOptions,
    ) -> Result<StatusCard, StatusError> {
        let destination_hex = destination.address_hash.to_hex_string();
        let reply = self
            .request(destination, STATUS_PATH, Value::Nil, options)
            .await
            .map_err(|err| match err {
                err if err.is_access_refusal() => {
                    StatusError::Declined(self.decline(DeclineKind::Refused, &destination_hex))
                }
                RequestError::Timeout { .. } => {
                    StatusError::Declined(self.decline(DeclineKind::Silent, &destination_hex))
                }
                err => StatusError::Transport(err),
            })
            .inspect_err(|err| {
                if matches!(err, StatusError::Declined(_)) {
                    self.card_cadence().refused(&destination_hex);
                }
            })?;
        if let Some(error) = DispatchError::from_value(&reply) {
            return Err(StatusError::NotServed(error));
        }
        let card = StatusCard::from_value(&reply)?;
        self.card_memory()
            .remember_card(&destination_hex, card.clone());
        self.peers().mark_served(&destination_hex);
        self.card_cadence().note_heard(&destination_hex);
        self.keep_advertised_names(destination, &card);
        Ok(card)
    }

    /// `keep_card_names` against this node's trust list, saying why at debug when
    /// nothing was kept. Nothing here logs a name.
    fn keep_advertised_names(&self, destination: &DestinationDesc, card: &StatusCard) {
        let destination_hex = destination.address_hash.to_hex_string();
        let dest8 = short(&destination_hex);
        match keep_card_names(&self.trust(), destination, card) {
            Ok(NamesKept::Written | NamesKept::Unchanged) => {}
            Ok(NamesKept::NotDerived) => debug!(
                "Mesh status card from {dest8}: its destination does not derive from the identity that served it; its names are not kept"
            ),
            Ok(NamesKept::NotTrusted) => debug!(
                "Mesh status card from {dest8}: the session is not trusted here; its names are not kept"
            ),
            Err(err) => debug!(
                "Mesh status card from {dest8}: its names could not be kept: {}",
                redact_hashes(&format!("{err:#}"))
            ),
        }
    }
}

/// What `keep_card_names` did with a card's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamesKept {
    Written,
    Unchanged,
    NotDerived,
    NotTrusted,
}

/// Keeps the names `card` advertises as the aliases of the session and person it came
/// from, but only when that pair is proven and trusted: `destination` must derive from
/// its identity, which the link that carried the card proved the peer holds, and the
/// trust list must allow that identity at that destination, judged under the lock the
/// write takes. Anything else keeps nothing, so a card never grows the people section
/// for a stranger.
fn keep_card_names(
    trust: &TrustStore,
    destination: &DestinationDesc,
    card: &StatusCard,
) -> anyhow::Result<NamesKept> {
    let identity = destination.identity.address_hash;
    let derives = <[u8; NAME_HASH_LEN]>::try_from(destination.name.as_name_hash_slice()).is_ok_and(
        |name_hash| destination_address(&name_hash, &identity) == destination.address_hash,
    );
    if !derives {
        return Ok(NamesKept::NotDerived);
    }
    let identity_hex = identity.to_hex_string();
    let destination_hex = destination.address_hash.to_hex_string();
    if trust.authorize(&identity_hex, &destination_hex).decision != Decision::Allow {
        return Ok(NamesKept::NotTrusted);
    }
    let written = trust.record_advertised_if_trusted(
        &identity_hex,
        &destination_hex,
        card.person_name.as_deref(),
        card.session.as_deref(),
    )?;
    Ok(if written {
        NamesKept::Written
    } else {
        NamesKept::Unchanged
    })
}

#[cfg(test)]
mod no_answer_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// The link came up and the peer said nothing to `/status`: the error names the
    /// silence and the remedy on the peer's side, not the request's raw timeout.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_peer_is_reported_as_no_answer() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("status-no-answer").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let options = RequestOptions {
            request_timeout: Duration::from_secs(2),
            link_timeout: Duration::from_secs(2),
            path_requested: false,
            foreground: false,
            first_contact: false,
        };

        let err = runtime
            .request_status_with(&desc, options)
            .await
            .unwrap_err();

        let own = runtime.current_destination_hash();
        let who = runtime
            .owner_namer()
            .who(runtime.identity_at(&to).as_deref(), &to)
            .to_string();
        assert_eq!(
            err,
            StatusError::Declined(PeerDecline::silent(&to, own.clone()).named(Some(&who)))
        );
        assert_eq!(
            err.to_string(),
            format!(
                "no answer from \"{who}\": most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). A status request is answered live or not at all; nothing queues it for later.",
            )
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{
        MeshBrief, ParamConfig, ParamType as ConfigType, ProfileConfig, WorkerConfig,
    };
    use crate::config::todo::{TodoItem, TodoList};
    use crate::mesh::announce::is_control_or_invisible;
    use crate::mesh::snapshot::RepoInfo;
    use crate::mesh::test_support::{
        TrustList, contains_bytes, rust_sources, snapshot_fixture, t_epoch,
    };
    use crate::mesh::work::card::card_preview;
    use crate::mesh::work::constants::WORK_CARD_MAX_BYTES;
    use crate::mesh::work::fields::{ParamDescriptor, ParamType};
    use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, Why, WorkGrant};
    use indexmap::IndexMap;
    use rns_transport::resource::LINK_PACKET_MDU;
    use std::fs;
    use std::path::PathBuf;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_790_000_000)
    }

    fn encoded(card: &StatusCard) -> Vec<u8> {
        packed(&card.to_value())
    }

    fn packed(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    /// Every string the card puts on the wire.
    fn texts(card: &StatusCard) -> Vec<&str> {
        [
            card.display_name.as_deref(),
            card.session.as_deref(),
            card.person_name.as_deref(),
            card.objective.as_deref(),
            card.repo.as_ref().map(|repo| repo.name.as_str()),
            card.repo.as_ref().and_then(|repo| repo.branch.as_deref()),
            card.todo.as_ref().and_then(|todo| todo.goal.as_deref()),
            card.about.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(card.caps.iter().map(String::as_str))
        .collect()
    }

    /// A snapshot with a distinctive literal in every field the card must not carry.
    fn adversarial_snapshot() -> MeshSnapshot {
        let mut todo = TodoList {
            goal: "goal \u{1b}[31mred\u{1b}]0;title\u{07} with\r\nbreaks".into(),
            todos: Vec::new(),
        };
        todo.todos.push(TodoItem {
            id: 1,
            desc: "ITEM-SECRET-1".into(),
            done: true,
            ..TodoItem::default()
        });
        todo.todos.push(TodoItem {
            id: 2,
            desc: "ITEM-SECRET-2".into(),
            ..TodoItem::default()
        });
        MeshSnapshot {
            objective: Some("x".repeat(10 * 1024)),
            state: TurnState::Working { since: now() },
            repo: Some(RepoInfo {
                root: PathBuf::from("/home/u/SECRET-DIR/proj"),
                branch: Some("\u{200B}feat/\u{202E}spoof\u{2060}".into()),
            }),
            todo,
            brief: crate::mesh::snapshot::BriefState {
                mode: crate::config::mesh_config::MeshBrief::Auto,
                text: Some("BRIEF-SECRET".into()),
                digest_generated_at: Some(now() - Duration::from_secs(9)),
            },
            session: Some(format!(
                "\u{1b}[31mreview\u{202E} work\u{2060}{}",
                "s".repeat(100)
            )),
            cwd: PathBuf::from("/home/u/SECRET-DIR/proj/sub"),
            steering: crate::mesh::snapshot::SteeringView::default(),
            captured_at: now() - Duration::from_secs(7),
        }
    }

    #[test]
    fn card_todo_counts_come_from_the_model_view() {
        let mut snapshot = snapshot_fixture();
        snapshot.todo = TodoList::new("ship it");
        snapshot.todo.add("design", None).unwrap();
        snapshot.todo.add("build", None).unwrap();
        snapshot.todo.add("old approach", None).unwrap();
        snapshot.todo.add("prototype", Some(3)).unwrap();
        snapshot.todo.mark_done(1).unwrap();
        snapshot.todo.mark_done(4).unwrap();
        snapshot.todo.remove(3, "switched designs").unwrap();

        let card = build_card(Some(&snapshot), None, None, None, None, &[], now());

        let todo = card.todo.unwrap();
        assert_eq!((todo.done, todo.total), (1, 2));
    }

    #[test]
    fn a_session_without_repo_or_todo_still_yields_a_card_that_round_trips() {
        let mut snapshot = snapshot_fixture();
        snapshot.captured_at = now();
        let card = build_card(Some(&snapshot), None, None, Some("Alex"), None, &[], now());
        assert_eq!(card.display_name.as_deref(), Some("Alex"));
        assert_eq!(card.objective.as_deref(), Some("ship it"));
        assert_eq!(card.state.code, STATE_IDLE);
        assert!(card.state.since_secs.is_some());
        assert_eq!(card.repo, None);
        assert_eq!(card.todo, None);
        assert_eq!(card.about, None);
        assert!(card.caps.is_empty());
        assert_eq!(card.snapshot_age_secs, Some(0));
        assert_eq!(card.served_at_secs, unix_secs(now()));
        assert_eq!(StatusCard::from_value(&card.to_value()), Ok(card));

        let minimal = build_card(None, None, None, None, None, &[], now());
        assert_eq!(
            minimal,
            StatusCard {
                display_name: None,
                session: None,
                person_name: None,
                objective: None,
                state: CardState {
                    code: STATE_UNKNOWN,
                    since_secs: None,
                },
                repo: None,
                todo: None,
                about: None,
                caps: Vec::new(),
                work: None,
                snapshot_age_secs: None,
                served_at_secs: unix_secs(now()),
            }
        );
        assert_eq!(StatusCard::from_value(&minimal.to_value()), Ok(minimal));
    }

    #[test]
    fn has_cap_matches_a_whole_advertised_cap_only() {
        let card = build_card(None, None, None, None, None, &["fetch".to_string()], now());
        assert!(has_cap(&card, "fetch"));
        assert!(!has_cap(&card, "fetc"));
        assert!(!has_cap(&card, STEER_CAP));
    }

    #[test]
    fn a_dropped_source_is_served_the_minimal_card() {
        let source = Arc::new(FixtureSource {
            snapshot: snapshot_fixture(),
            digest: None,
        });
        let handler = StatusHandler::new(Arc::downgrade(&source) as Weak<dyn CardSource>);
        assert_eq!(handler.card(now()).objective.as_deref(), Some("ship it"));

        drop(source);
        assert_eq!(
            handler.card(now()),
            build_card(None, None, None, None, None, &[], now())
        );
    }

    struct FixtureSource {
        snapshot: MeshSnapshot,
        digest: Option<Digest>,
    }

    impl CardSource for FixtureSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            Some(Arc::new(self.snapshot.clone()))
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            None
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            self.digest.clone().map(Arc::new)
        }

        fn display_name(&self) -> Option<String> {
            None
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            None
        }

        fn shared_session(&self) -> Option<String> {
            None
        }

        fn view(&self, _requester: Option<&Requester>) -> RequesterCard {
            RequesterCard {
                caps: Vec::new(),
                extra_fields: Vec::new(),
            }
        }
    }

    /// A source with both names configured and the snapshot, if any, published with
    /// `published_session`.
    struct NamedSource {
        snapshot: Option<MeshSnapshot>,
    }

    impl NamedSource {
        fn published(session: Option<&str>) -> Self {
            let mut snapshot = snapshot_fixture();
            snapshot.session = session.map(str::to_string);
            Self {
                snapshot: Some(snapshot),
            }
        }
    }

    impl CardSource for NamedSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            self.snapshot.clone().map(Arc::new)
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            None
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            None
        }

        fn display_name(&self) -> Option<String> {
            Some("Alex".into())
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            Some(format!("  Alexandra\u{1b}[1m\u{200B} {}", "x".repeat(80)))
        }

        fn shared_session(&self) -> Option<String> {
            Some("configured-session".into())
        }

        fn view(&self, _requester: Option<&Requester>) -> RequesterCard {
            RequesterCard {
                caps: vec!["fetch".to_string()],
                extra_fields: Vec::new(),
            }
        }
    }

    #[test]
    fn the_session_comes_from_the_snapshot_and_the_names_from_configuration_before_one() {
        let minimal = Arc::new(NamedSource { snapshot: None });
        let handler = StatusHandler::new(Arc::downgrade(&minimal) as Weak<dyn CardSource>);
        let card = handler.card(now());
        assert_eq!(card.state.code, STATE_UNKNOWN);
        assert_eq!(card.session.as_deref(), Some("configured-session"));
        let person = card.person_name.as_deref().unwrap();
        assert_eq!(person.chars().count(), NAME_MAX_CHARS);
        assert!(person.starts_with("Alexandra xx"), "{person:?}");
        assert!(!person.chars().any(is_control_or_invisible), "{person:?}");

        let published = Arc::new(NamedSource::published(Some("published-session")));
        let handler = StatusHandler::new(Arc::downgrade(&published) as Weak<dyn CardSource>);
        let card = handler.card(now());
        assert_eq!(card.session.as_deref(), Some("published-session"));
        assert_eq!(card.person_name.as_deref(), Some(person));

        let unshared = Arc::new(NamedSource::published(None));
        let handler = StatusHandler::new(Arc::downgrade(&unshared) as Weak<dyn CardSource>);
        assert_eq!(
            handler.card(now()).session,
            None,
            "a snapshot published while sharing was off carries no session, whatever the source says"
        );
        let keys: Vec<String> = match handler.card(now()).to_value() {
            Value::Map(entries) => entries
                .iter()
                .map(|(key, _)| key.as_str().unwrap().to_string())
                .collect(),
            _ => unreachable!("a card encodes as a map"),
        };
        assert_eq!(&keys[..3], ["v", "display_name", "person_name"]);
    }

    #[test]
    fn a_slot_without_a_runtime_serves_no_names() {
        let slot = Arc::new(MeshSlot::default());
        assert_eq!(CardSource::person_name(slot.as_ref()), None);
        assert_eq!(CardSource::shared_session(slot.as_ref()), None);
        let handler = StatusHandler::new(Arc::downgrade(&slot) as Weak<dyn CardSource>);
        let card = handler.card(now());
        assert_eq!((card.session, card.person_name), (None, None));
    }

    /// A card's names are kept only from a destination that derives from the identity
    /// that served it, and only while the trust list allows that pair; a stranger's card
    /// and a card whose destination is not its identity's keep nothing.
    #[test]
    fn card_names_are_kept_only_from_a_proven_trusted_session() {
        use crate::mesh::session_destination_name;
        use crate::mesh::test_support::TrustList;
        use rns_transport::destination::SingleInputDestination;
        use rns_transport::identity::PrivateIdentity;
        use rns_transport::rand_core::OsRng;

        let desc = |aspect: &str| {
            SingleInputDestination::new(
                PrivateIdentity::new_from_rand(OsRng),
                session_destination_name(aspect),
            )
            .desc
        };
        let trusted = desc("card-names-trusted");
        let stranger = desc("card-names-stranger");
        let mut forged = desc("card-names-forged");
        forged.address_hash = trusted.address_hash;
        let pair = |desc: &DestinationDesc| {
            (
                desc.identity.address_hash.to_hex_string(),
                desc.address_hash.to_hex_string(),
            )
        };
        let (trusted_id, trusted_dest) = pair(&trusted);
        let (forged_id, _) = pair(&forged);
        let (stranger_id, stranger_dest) = pair(&stranger);
        let (trust, _tmp) = TrustList::default()
            .destination(&trusted_dest, &trusted_id)
            .identity(&forged_id, true)
            .open("card-names-kept");
        let mut card = build_card(None, None, None, None, None, &[], now());
        card.person_name = Some("Beatrice".into());
        card.session = Some("review".into());
        let names = |identity: &str, destination: &str| {
            let people = trust.people(&[]);
            (
                people.person(identity).map(|alias| alias.text.clone()),
                people
                    .session(identity, destination)
                    .map(|alias| alias.text.clone()),
            )
        };

        assert_eq!(
            keep_card_names(&trust, &stranger, &card).unwrap(),
            NamesKept::NotTrusted
        );
        assert_eq!(names(&stranger_id, &stranger_dest), (None, None));
        assert_eq!(
            keep_card_names(&trust, &forged, &card).unwrap(),
            NamesKept::NotDerived,
            "an identity trusted everywhere still cannot claim a destination that is not its own"
        );
        assert_eq!(names(&forged_id, &trusted_dest), (None, None));
        assert_eq!(names(&trusted_id, &trusted_dest), (None, None));

        assert_eq!(
            keep_card_names(&trust, &trusted, &card).unwrap(),
            NamesKept::Written
        );
        assert_eq!(
            names(&trusted_id, &trusted_dest),
            (Some("Beatrice".into()), Some("review".into()))
        );
        assert_eq!(
            keep_card_names(&trust, &trusted, &card).unwrap(),
            NamesKept::Unchanged
        );
    }

    #[test]
    fn names_of_the_wrong_type_read_as_absent_and_long_ones_are_cut() {
        let mut card = build_card(None, None, None, None, None, &[], now());
        let base = card.to_value();
        for (key, wrong) in [
            ("session", Value::from(7)),
            ("person_name", Value::Array(vec![Value::from("x")])),
            ("session", Value::Binary(b"bin".to_vec())),
            ("person_name", Value::Boolean(true)),
        ] {
            let mut value = base.clone();
            if let Value::Map(entries) = &mut value {
                entries.push((Value::from(key), wrong));
            }
            assert_eq!(
                StatusCard::from_value(&value),
                Ok(card.clone()),
                "a `{key}` that is not a string is treated as absent"
            );
        }
        let long = format!("\u{1b}[2J{}", "\u{e9}".repeat(NAME_MAX_CHARS + 1));
        let mut value = base;
        if let Value::Map(entries) = &mut value {
            entries.push((Value::from("session"), Value::from(long.as_str())));
            entries.push((Value::from("person_name"), Value::from("  \u{200B} ")));
        }
        card.session = Some("\u{e9}".repeat(NAME_MAX_CHARS));
        assert_eq!(
            StatusCard::from_value(&value),
            Ok(card),
            "a long name is cleaned and cut to NAME_MAX_CHARS, a blank one is absent"
        );
    }

    #[test]
    fn a_slot_without_a_runtime_has_no_about() {
        let slot = Arc::new(MeshSlot::default());
        slot.publish(snapshot_fixture());
        assert_eq!(CardSource::about(slot.as_ref()), None);
        let handler = StatusHandler::new(Arc::downgrade(&slot) as Weak<dyn CardSource>);
        let card = handler.card(now());
        assert_eq!(card.objective.as_deref(), Some("ship it"));
        assert_eq!(card.about, None);
    }

    #[test]
    fn the_status_card_always_advertises_the_fetch_capability() {
        let slot = Arc::new(MeshSlot::default());
        assert_eq!(CardSource::caps(slot.as_ref()), ["fetch"]);
        let handler = StatusHandler::new(Arc::downgrade(&slot) as Weak<dyn CardSource>);
        assert_eq!(handler.card(now()).caps, ["fetch"]);

        slot.publish(snapshot_fixture());
        assert_eq!(handler.card(now()).caps, ["fetch"]);
    }

    /// Shows `x` only to the one requester whose identity and destination it names.
    struct GrantingSource {
        favoured: Requester,
    }

    impl CardSource for GrantingSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            Some(Arc::new(snapshot_fixture()))
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            None
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            None
        }

        fn display_name(&self) -> Option<String> {
            None
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            None
        }

        fn shared_session(&self) -> Option<String> {
            None
        }

        fn view(&self, requester: Option<&Requester>) -> RequesterCard {
            let favoured = requester.is_some_and(|requester| {
                requester.identity.address_hash == self.favoured.identity.address_hash
                    && requester.destination == self.favoured.destination
            });
            RequesterCard {
                caps: vec!["fetch".to_string()],
                extra_fields: if favoured {
                    vec![("x".to_string(), Value::from(1))]
                } else {
                    Vec::new()
                },
            }
        }
    }

    fn keys(value: &Value) -> Vec<&str> {
        match value {
            Value::Map(entries) => entries
                .iter()
                .map(|(key, _)| key.as_str().unwrap())
                .collect(),
            _ => unreachable!("a card encodes as a map"),
        }
    }

    #[tokio::test]
    async fn extra_fields_reach_only_the_requester_they_are_for_right_after_caps() {
        use crate::mesh::request::{PathHash, RequestId};
        use rns_transport::identity::PrivateIdentity;
        use rns_transport::rand_core::OsRng;

        let favoured = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let other = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let destination = AddressHash::new([0x22; 16]);
        let source = Arc::new(GrantingSource {
            favoured: Requester {
                identity: favoured,
                destination,
            },
        });
        let handler = StatusHandler::new(Arc::downgrade(&source) as Weak<dyn CardSource>);

        let reply = handler
            .handle(AdmittedRequest {
                link_id: AddressHash::new([0x11; 16]),
                identity: favoured,
                destination_hash: destination,
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(STATUS_PATH),
                body: Value::Nil,
                body_bytes: Vec::new(),
            })
            .await;
        let Reply::Value(value) = reply else {
            panic!("/status answers with a card");
        };
        let order = keys(&value);
        let caps = order.iter().position(|key| *key == "caps").unwrap();
        assert_eq!(
            order[caps..caps + 3],
            ["caps", "x", "snapshot_age_secs"],
            "{order:?}"
        );

        let base = encoded(&handler.card(now()));
        let favoured_card = handler
            .card_for(
                Requester {
                    identity: favoured,
                    destination,
                },
                now(),
            )
            .to_value();
        assert_ne!(packed(&favoured_card), base);
        let Value::Map(entries) = &favoured_card else {
            unreachable!("a card encodes as a map");
        };
        let without_x: Vec<_> = entries
            .iter()
            .filter(|(key, _)| key.as_str() != Some("x"))
            .cloned()
            .collect();
        assert_eq!(
            packed(&Value::Map(without_x)),
            base,
            "the extra field is the only difference"
        );

        for stranger in [
            Requester {
                identity: other,
                destination,
            },
            Requester {
                identity: favoured,
                destination: AddressHash::new([0x33; 16]),
            },
        ] {
            assert_eq!(packed(&handler.card_for(stranger, now()).to_value()), base);
        }
    }

    /// `coding`, the default, with a str param `repo`, and `review` with none.
    fn offered_profiles() -> ProfileSet {
        let profile = |name: &str, line: &str, params: Vec<(&str, ParamConfig)>| ProfileConfig {
            name: name.to_string(),
            macro_lines: vec![line.to_string()],
            params: params
                .into_iter()
                .map(|(name, config)| (name.to_string(), config))
                .collect::<IndexMap<_, _>>(),
            run_timeout_secs: None,
            outputs: Vec::new(),
            restartable: false,
        };
        let repo = ParamConfig {
            kind: ConfigType::Str,
            required: true,
            max_chars: Some(200),
            values: None,
            pattern: None,
            path: false,
        };
        ProfileSet::compile(&WorkerConfig {
            profiles: vec![
                profile("coding", "review {{repo}}", vec![("repo", repo)]),
                profile("review", "say hi", Vec::new()),
            ],
            default_profile: Some("coding".to_string()),
            ..WorkerConfig::default()
        })
        .unwrap()
    }

    fn grant(profiles: ProfileScope) -> WorkGrant {
        WorkGrant::new(profiles, BudgetOverrides::default(), None, None, t_epoch(1))
    }

    fn new_requester(destination: AddressHash) -> Requester {
        use rns_transport::identity::PrivateIdentity;
        use rns_transport::rand_core::OsRng;

        Requester {
            identity: *PrivateIdentity::new_from_rand(OsRng).as_identity(),
            destination,
        }
    }

    fn hexes(requester: &Requester) -> (String, String) {
        (
            requester.identity.address_hash.to_hex_string(),
            requester.destination.to_hex_string(),
        )
    }

    fn copy_of(requester: &Requester) -> Requester {
        Requester {
            identity: requester.identity,
            destination: requester.destination,
        }
    }

    /// The slot's view over a trust list and an optional work offer, without a runtime.
    struct WorkSource {
        trust: TrustStore,
        offer: Option<ProfileSet>,
    }

    impl CardSource for WorkSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            Some(Arc::new(snapshot_fixture()))
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            None
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            None
        }

        fn display_name(&self) -> Option<String> {
            None
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            None
        }

        fn shared_session(&self) -> Option<String> {
            None
        }

        fn view(&self, requester: Option<&Requester>) -> RequesterCard {
            slot_view(
                requester,
                vec!["fetch".to_string()],
                Some(&self.trust),
                self.offer.as_ref(),
            )
        }
    }

    fn descriptor(profiles: &ProfileSet, name: &str) -> ProfileDescriptor {
        profiles.get(name).unwrap().descriptor()
    }

    #[test]
    fn only_a_granted_requester_is_served_work_and_every_other_card_is_unchanged() {
        let granted = new_requester(AddressHash::new([0x21; 16]));
        let ungranted = new_requester(AddressHash::new([0x22; 16]));
        let stranger = new_requester(AddressHash::new([0x23; 16]));
        let (granted_id, granted_dest) = hexes(&granted);
        let (ungranted_id, ungranted_dest) = hexes(&ungranted);
        let (writer, tmp) = TrustList::default()
            .destination(&granted_dest, &granted_id)
            .destination(&ungranted_dest, &ungranted_id)
            .open("card-work-granted");
        writer
            .set_work_grant(
                &granted_id,
                grant(ProfileScope::Named(vec!["coding".to_string()])),
            )
            .unwrap();
        let offering = Arc::new(WorkSource {
            trust: TrustStore::open(&tmp.path).unwrap(),
            offer: Some(offered_profiles()),
        });
        let not_offering = Arc::new(WorkSource {
            trust: TrustStore::open(&tmp.path).unwrap(),
            offer: None,
        });
        let handler = StatusHandler::new(Arc::downgrade(&offering) as Weak<dyn CardSource>);
        let without = StatusHandler::new(Arc::downgrade(&not_offering) as Weak<dyn CardSource>);
        let base = encoded(&without.card(now()));

        let served = handler.card_for(copy_of(&granted), now());
        assert_eq!(served.card.caps, ["fetch", "work"]);
        assert_eq!(
            served.extra_fields,
            [work_card_field(&[descriptor(&offered_profiles(), "coding")]).unwrap()]
        );
        let value = served.to_value();
        let order = keys(&value);
        let caps = order.iter().position(|key| *key == "caps").unwrap();
        assert_eq!(
            order[caps..caps + 3],
            ["caps", "work", "snapshot_age_secs"],
            "{order:?}"
        );
        let unworked = ServedCard {
            card: StatusCard {
                caps: vec!["fetch".to_string()],
                ..served.card
            },
            extra_fields: Vec::new(),
        };
        assert_eq!(
            packed(&unworked.to_value()),
            base,
            "work is the only difference"
        );

        let granted_elsewhere = Requester {
            identity: granted.identity,
            destination: stranger.destination,
        };
        for requester in [ungranted, stranger, granted_elsewhere] {
            let card = handler.card_for(copy_of(&requester), now());
            assert_eq!(packed(&card.to_value()), base);
            assert_eq!(packed(&without.card_for(requester, now()).to_value()), base);
        }
        assert_eq!(packed(&without.card_for(granted, now()).to_value()), base);
        assert_eq!(encoded(&handler.card(now())), base);
    }

    #[test]
    fn a_grant_another_handle_writes_or_removes_changes_the_next_card() {
        let requester = new_requester(AddressHash::new([0x24; 16]));
        let (identity, destination) = hexes(&requester);
        let (writer, tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("card-work-live");
        let source = Arc::new(WorkSource {
            trust: TrustStore::open(&tmp.path).unwrap(),
            offer: Some(offered_profiles()),
        });
        let handler = StatusHandler::new(Arc::downgrade(&source) as Weak<dyn CardSource>);
        let base = encoded(&handler.card(now()));
        let served = || handler.card_for(copy_of(&requester), now());
        assert_eq!(packed(&served().to_value()), base);

        writer
            .set_work_grant(&identity, grant(ProfileScope::All))
            .unwrap();
        let card = served();
        assert_eq!(card.card.caps, ["fetch", "work"]);
        assert_eq!(
            card.extra_fields,
            [work_card_field(&offered_profiles().descriptors()).unwrap()]
        );

        writer.remove_work_grant(&identity).unwrap();
        assert_eq!(packed(&served().to_value()), base);
    }

    #[test]
    fn a_slot_offering_work_without_a_runtime_serves_only_fetch() {
        let slot = Arc::new(MeshSlot::default());
        slot.offer_work(Arc::new(offered_profiles()));
        let handler = StatusHandler::new(Arc::downgrade(&slot) as Weak<dyn CardSource>);
        let served = handler.card_for(new_requester(AddressHash::new([0x25; 16])), now());
        assert_eq!(served.card.caps, ["fetch"]);
        assert!(served.extra_fields.is_empty());
    }

    #[test]
    fn work_is_appended_after_the_caps_and_fields_the_view_already_has() {
        let view = || RequesterCard {
            caps: vec!["fetch".to_string(), "steer".to_string()],
            extra_fields: vec![("x".to_string(), Value::from(1))],
        };
        let offered = offered_profiles().descriptors();
        let card = work_view(
            view(),
            Acceptance::Accept(grant(ProfileScope::All)),
            &offered,
        );
        assert_eq!(card.caps, ["fetch", "steer", "work"]);
        assert_eq!(
            card.extra_fields,
            [
                ("x".to_string(), Value::from(1)),
                work_card_field(&offered).unwrap()
            ]
        );

        for why in [Why::WorkOff, Why::DestinationNotTrusted, Why::NoGrant] {
            let card = work_view(view(), Acceptance::NotAccepting(why), &offered);
            assert_eq!(card.caps, view().caps, "{why:?}");
            assert_eq!(card.extra_fields, view().extra_fields, "{why:?}");
        }
    }

    #[test]
    fn a_grant_covering_no_offered_profile_gets_the_cap_and_no_field() {
        let card = work_view(
            RequesterCard {
                caps: vec!["fetch".to_string()],
                extra_fields: Vec::new(),
            },
            Acceptance::Accept(grant(ProfileScope::Named(vec!["gone".to_string()]))),
            &offered_profiles().descriptors(),
        );
        assert_eq!(card.caps, ["fetch", "work"]);
        assert!(card.extra_fields.is_empty());
    }

    fn bare_profile(name: &str, default: bool) -> ProfileDescriptor {
        ProfileDescriptor {
            name: name.to_string(),
            default,
            params: Some(Vec::new()),
        }
    }

    fn served_work(offered: &[ProfileDescriptor], scope: ProfileScope) -> Value {
        let card = work_view(
            RequesterCard {
                caps: vec!["fetch".to_string()],
                extra_fields: Vec::new(),
            },
            Acceptance::Accept(grant(scope)),
            offered,
        );
        let [(key, work)] = <[(String, Value); 1]>::try_from(card.extra_fields).unwrap();
        assert_eq!(key, "work");
        work
    }

    #[test]
    fn only_the_first_covered_default_is_served_as_a_default() {
        let offered = [
            bare_profile("hidden", true),
            bare_profile("a", true),
            bare_profile("b", true),
        ];
        let work = served_work(
            &offered,
            ProfileScope::Named(vec!["a".to_string(), "b".to_string()]),
        );
        let offer = WorkOffer::from_value(&work).unwrap();
        assert_eq!(
            offer.profiles,
            [bare_profile("a", true), bare_profile("b", false)]
        );
    }

    #[test]
    fn a_work_field_too_big_for_the_cap_drops_params_and_never_misdescribes_them() {
        let big_param = |at: usize| ParamDescriptor {
            name: format!("{at}{}", "p".repeat(30)),
            kind: ParamType::Str,
            required: true,
            max_chars: None,
            values: Some((0..8).map(|v| format!("{v}{}", "v".repeat(31))).collect()),
            pattern: false,
        };
        let mut offered: Vec<ProfileDescriptor> = (0..15)
            .map(|at| ProfileDescriptor {
                name: format!("profile{at}"),
                default: at == 0,
                params: Some((0..8).map(big_param).collect()),
            })
            .collect();
        offered.push(ProfileDescriptor {
            name: "undescribed".to_string(),
            default: false,
            params: None,
        });
        let preview = card_preview(&offered);
        assert!(!preview.params_dropped.is_empty());

        let work = served_work(&offered, ProfileScope::All);
        assert!(packed(&work).len() <= WORK_CARD_MAX_BYTES);
        let offer = WorkOffer::from_value(&work).unwrap();
        assert_eq!(offer.profiles.len(), offered.len());
        for (read, sent) in offer.profiles.iter().zip(&offered) {
            assert_eq!((&read.name, read.default), (&sent.name, sent.default));
            match &read.params {
                Some(params) => assert_eq!(Some(params), sent.params.as_ref()),
                None => assert!(
                    preview.params_dropped.contains(&sent.name) || sent.params.is_none(),
                    "{}",
                    sent.name
                ),
            }
        }
        assert!(!preview.params_dropped.contains(&"undescribed".to_string()));
    }

    /// An extra field never repeats a key: one the base card writes, `display_name`
    /// included though this card leaves it out, or one an earlier extra field took.
    #[test]
    fn an_extra_field_under_a_key_already_written_is_left_out() {
        let card = build_card(
            Some(&snapshot_fixture()),
            None,
            None,
            None,
            None,
            &["fetch".to_string()],
            now(),
        );
        let extra = |key: &str, value: Value| (key.to_string(), value);
        let served = ServedCard {
            card: card.clone(),
            extra_fields: vec![
                extra("v", Value::from(9)),
                extra("caps", Value::Array(vec![Value::from("steer")])),
                extra("snapshot_age_secs", Value::from(0)),
                extra("x", Value::from(1)),
                extra("x", Value::from(2)),
                extra("served_at_secs", Value::from(0)),
                extra("display_name", Value::from("spoof")),
            ],
        };
        let value = served.to_value();
        let mut unique = keys(&value);
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys(&value).len(), "{:?}", keys(&value));

        let Value::Map(entries) = &value else {
            unreachable!("a card encodes as a map");
        };
        let x: Vec<&Value> = entries
            .iter()
            .filter(|(key, _)| key.as_str() == Some("x"))
            .map(|(_, value)| value)
            .collect();
        assert_eq!(x, [&Value::from(1)]);
        let without_x: Vec<_> = entries
            .iter()
            .filter(|(key, _)| key.as_str() != Some("x"))
            .cloned()
            .collect();
        assert_eq!(packed(&Value::Map(without_x)), encoded(&card));
    }

    /// Serves the card under a steering policy built from parts, through the same caps
    /// the slot's view computes under the policy it loads.
    struct SteeringSource {
        snapshot: Arc<MeshSnapshot>,
        policy: Policy,
    }

    impl CardSource for SteeringSource {
        fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
            Some(self.snapshot.clone())
        }

        fn objective_override(&self) -> Option<Arc<String>> {
            None
        }

        fn digest(&self) -> Option<Arc<Digest>> {
            None
        }

        fn display_name(&self) -> Option<String> {
            None
        }

        fn about(&self) -> Option<String> {
            None
        }

        fn person_name(&self) -> Option<String> {
            None
        }

        fn shared_session(&self) -> Option<String> {
            None
        }

        fn view(&self, requester: Option<&Requester>) -> RequesterCard {
            RequesterCard {
                caps: requester_caps(requester, || self.policy.clone()),
                extra_fields: Vec::new(),
            }
        }
    }

    /// A granted identity with two trusted destinations and one it is not trusted at,
    /// and an identity without a grant trusted at one destination of its own.
    struct SteeringPeers {
        granted: Identity,
        plain: Identity,
        home: AddressHash,
        other: AddressHash,
        stray: AddressHash,
        plain_home: AddressHash,
        trust: Arc<TrustStore>,
        _tmp: crate::mesh::test_support::TempDir,
    }

    impl SteeringPeers {
        fn new(tag: &str) -> Self {
            use crate::mesh::test_support::TrustList;
            use rns_transport::identity::PrivateIdentity;
            use rns_transport::rand_core::OsRng;

            let granted = *PrivateIdentity::new_from_rand(OsRng).as_identity();
            let plain = *PrivateIdentity::new_from_rand(OsRng).as_identity();
            let (home, other, stray, plain_home) = (
                AddressHash::new([0x22; 16]),
                AddressHash::new([0x33; 16]),
                AddressHash::new([0x44; 16]),
                AddressHash::new([0x55; 16]),
            );
            let granted_hex = granted.address_hash.to_hex_string();
            let (trust, tmp) = TrustList::default()
                .destination(&home.to_hex_string(), &granted_hex)
                .destination(&other.to_hex_string(), &granted_hex)
                .destination(
                    &plain_home.to_hex_string(),
                    &plain.address_hash.to_hex_string(),
                )
                .open(tag);
            trust.grant_steering(&granted_hex, None, now()).unwrap();
            Self {
                granted,
                plain,
                home,
                other,
                stray,
                plain_home,
                trust,
                _tmp: tmp,
            }
        }

        fn policy(&self, opt_in: bool, switch_on: bool, capable: bool) -> Policy {
            self.excluding(opt_in, switch_on, capable, &[])
        }

        fn excluding(
            &self,
            opt_in: bool,
            switch_on: bool,
            capable: bool,
            excluded: &[AddressHash],
        ) -> Policy {
            let steering = crate::mesh::snapshot::SteeringView {
                switch_on,
                capable,
                autonomous: false,
                session_exclusions: excluded.iter().map(AddressHash::to_hex_string).collect(),
            };
            Policy::from_parts(opt_in, steering, Some(self.trust.clone()))
        }
    }

    fn steering_handler(policy: Policy) -> (Arc<SteeringSource>, StatusHandler) {
        let source = Arc::new(SteeringSource {
            snapshot: Arc::new(snapshot_fixture()),
            policy,
        });
        let handler = StatusHandler::new(Arc::downgrade(&source) as Weak<dyn CardSource>);
        (source, handler)
    }

    fn requester(identity: Identity, destination: AddressHash) -> Requester {
        Requester {
            identity,
            destination,
        }
    }

    #[test]
    fn steer_follows_fetch_for_an_eligible_requester_and_is_the_only_difference() {
        let peers = SteeringPeers::new("card-steer-eligible");
        let (_source, handler) = steering_handler(peers.policy(true, true, true));
        let base = encoded(&handler.card(now()));

        let served = handler.card_for(requester(peers.granted, peers.home), now());
        assert_eq!(served.card.caps, ["fetch", "steer"]);
        let mut without_steer = served.card.clone();
        without_steer.caps = vec!["fetch".to_string()];
        assert_eq!(encoded(&without_steer), base);

        for (identity, destination) in [
            (peers.plain, peers.plain_home),
            (peers.granted, peers.stray),
            (peers.plain, peers.home),
        ] {
            let card = handler.card_for(requester(identity, destination), now());
            assert_eq!(packed(&card.to_value()), base, "{destination:?}");
        }
    }

    #[test]
    fn steer_needs_the_opt_in_the_switch_and_a_capable_model() {
        let peers = SteeringPeers::new("card-steer-switches");
        for policy in [
            peers.policy(false, true, true),
            peers.policy(true, false, true),
            peers.policy(true, true, false),
        ] {
            let (_source, handler) = steering_handler(policy);
            let base = encoded(&handler.card(now()));
            let card = handler.card_for(requester(peers.granted, peers.home), now());
            assert_eq!(packed(&card.to_value()), base);
        }
    }

    /// A session-scoped exclusion comes from the snapshot and an all-sessions one from
    /// the trust file; each takes `steer` from the destination it names alone.
    #[test]
    fn an_exclusion_takes_steer_from_its_destination_only() {
        let peers = SteeringPeers::new("card-steer-excluded");
        let caps = |policy: Policy, destination: AddressHash| {
            let (_source, handler) = steering_handler(policy);
            handler
                .card_for(requester(peers.granted, destination), now())
                .card
                .caps
        };
        let this_session = || peers.excluding(true, true, true, &[peers.home]);
        assert_eq!(caps(this_session(), peers.home), ["fetch"]);
        assert_eq!(caps(this_session(), peers.other), ["fetch", "steer"]);

        assert!(
            peers
                .trust
                .exclude_destination(
                    &peers.granted.address_hash.to_hex_string(),
                    &peers.other.to_hex_string()
                )
                .unwrap()
        );
        assert_eq!(caps(peers.policy(true, true, true), peers.other), ["fetch"]);
        assert_eq!(
            caps(peers.policy(true, true, true), peers.home),
            ["fetch", "steer"]
        );
    }

    /// With no node there is no opt-in, so a published snapshot that would take steers
    /// still shows no requester `steer`.
    #[test]
    fn a_slot_without_a_runtime_shows_no_requester_steer() {
        let peers = SteeringPeers::new("card-steer-no-node");
        let slot = Arc::new(MeshSlot::default());
        let mut snapshot = snapshot_fixture();
        snapshot.steering.switch_on = true;
        snapshot.steering.capable = true;
        slot.publish(snapshot);
        let view = CardSource::view(slot.as_ref(), Some(&requester(peers.granted, peers.home)));
        assert_eq!(view.caps, ["fetch"]);
        assert!(view.extra_fields.is_empty());
    }

    #[test]
    fn status_handler_serves_the_digest_objective_when_nothing_else_names_one() {
        let mut snapshot = snapshot_fixture();
        snapshot.objective = None;
        snapshot.todo = TodoList::default();
        snapshot.brief.mode = MeshBrief::Auto;
        let source = Arc::new(FixtureSource {
            snapshot,
            digest: Some(Digest {
                text: "- from the digest".into(),
                generated_at: now(),
                covered_messages: 4,
            }),
        });
        let handler = StatusHandler::new(Arc::downgrade(&source) as Weak<dyn CardSource>);
        assert_eq!(
            handler.card(now()).objective.as_deref(),
            Some("from the digest")
        );
    }

    #[test]
    fn the_slot_serves_a_digest_objective_under_auto_only() {
        for (mode, expected) in [
            (MeshBrief::Manual, None),
            (MeshBrief::Off, None),
            (MeshBrief::Auto, Some("from the digest")),
        ] {
            let slot = Arc::new(MeshSlot::default());
            let mut snapshot = snapshot_fixture();
            snapshot.objective = None;
            snapshot.todo = TodoList::default();
            snapshot.brief.mode = mode;
            slot.publish(snapshot);
            slot.publish_digest(Some(Digest {
                text: "- from the digest".into(),
                generated_at: now(),
                covered_messages: 4,
            }));
            let handler = StatusHandler::new(Arc::downgrade(&slot) as Weak<dyn CardSource>);
            assert_eq!(
                handler.card(now()).objective.as_deref(),
                expected,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn objective_prefers_the_override_then_the_snapshot_then_the_digest() {
        let mut snapshot = snapshot_fixture();
        snapshot.objective = Some("from the todo goal".into());
        let card = build_card(
            Some(&snapshot),
            Some("from the override"),
            Some("from the digest"),
            None,
            None,
            &[],
            now(),
        );
        assert_eq!(card.objective.as_deref(), Some("from the override"));

        let card = build_card(
            Some(&snapshot),
            None,
            Some("from the digest"),
            None,
            None,
            &[],
            now(),
        );
        assert_eq!(card.objective.as_deref(), Some("from the todo goal"));

        snapshot.objective = None;
        let card = build_card(
            Some(&snapshot),
            None,
            Some("from the digest"),
            None,
            None,
            &[],
            now(),
        );
        assert_eq!(card.objective.as_deref(), Some("from the digest"));

        let card = build_card(Some(&snapshot), Some("  "), None, None, None, &[], now());
        assert_eq!(card.objective, None);
    }

    #[test]
    fn a_card_without_a_snapshot_carries_no_objective() {
        let card = build_card(
            None,
            Some("from the override"),
            Some("from the digest"),
            Some("Alex"),
            Some("Ask me about the mesh"),
            &["fetch".to_string()],
            now(),
        );
        assert_eq!(card.objective, None);
        assert_eq!(card.state.code, STATE_UNKNOWN);
        assert_eq!(card.display_name.as_deref(), Some("Alex"));
        assert_eq!(card.about.as_deref(), Some("Ask me about the mesh"));
        assert_eq!(card.caps, ["fetch".to_string()]);
        let Value::Map(entries) = card.to_value() else {
            unreachable!("a card encodes as a map");
        };
        assert!(
            !entries
                .iter()
                .any(|(key, _)| key.as_str() == Some("objective")),
            "{entries:?}"
        );
    }

    fn with_version(card: &StatusCard, version: Value) -> Value {
        let Value::Map(entries) = card.to_value() else {
            unreachable!("a card encodes as a map");
        };
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| {
                    if key.as_str() == Some("v") {
                        (key, version.clone())
                    } else {
                        (key, value)
                    }
                })
                .collect(),
        )
    }

    #[test]
    fn version_is_one_and_newer_or_missing_versions_are_refused_by_name() {
        let card = build_card(None, None, None, None, None, &[], now());
        let Value::Map(entries) = card.to_value() else {
            unreachable!("a card encodes as a map");
        };
        assert_eq!(entries[0], (Value::from("v"), Value::from(1u64)));

        let err = StatusCard::from_value(&with_version(&card, Value::from(2u64))).unwrap_err();
        assert_eq!(
            err,
            StatusError::UnsupportedVersion {
                found: 2,
                supported: 1,
            }
        );
        let text = err.to_string();
        assert!(text.contains("version 2"), "{text}");
        assert!(text.contains("Upgrade Coyote"), "{text}");

        assert!(matches!(
            StatusCard::from_value(&with_version(&card, Value::from(0u64))),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&with_version(&card, Value::Nil)),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&with_version(&card, Value::from("1"))),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&Value::from("not a map")),
            Err(StatusError::Malformed(_))
        ));
    }

    #[test]
    fn unknown_keys_are_ignored_and_unknown_state_codes_are_kept() {
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("future"),
                Value::from("from a later same-major peer"),
            ),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("code"), Value::from(9u8)),
                    (Value::from("later"), Value::Boolean(true)),
                ]),
            ),
            (Value::from("objective"), Value::Nil),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ]);
        let card = StatusCard::from_value(&value).unwrap();
        assert_eq!(card.state.code, 9);
        assert_eq!(card.state.since_secs, None);
        assert_eq!(card.objective, None);
        assert_eq!(card.served_at_secs, 5);
        assert_eq!(card.about, None, "a card from before `about` reads as none");
        assert!(
            card.caps.is_empty(),
            "a card from before `caps` reads as none"
        );
    }

    #[test]
    fn a_valid_plan_is_dropped_with_every_other_field_intact() {
        let mut entries = vec![
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("code"), Value::from(STATE_WORKING)),
                    (Value::from("since_secs"), Value::from(40u64)),
                ]),
            ),
            (Value::from("objective"), Value::from("ship it")),
            (
                Value::from("repo"),
                Value::Map(vec![
                    (Value::from("name"), Value::from("proj")),
                    (Value::from("branch"), Value::from("main")),
                ]),
            ),
            (
                Value::from("todo"),
                Value::Map(vec![
                    (Value::from("goal"), Value::from("land it")),
                    (Value::from("done"), Value::from(1u32)),
                    (Value::from("total"), Value::from(3u32)),
                ]),
            ),
            (Value::from("about"), Value::from("helps with the mesh")),
            (
                Value::from("caps"),
                Value::Array(vec![Value::from("status"), Value::from("list")]),
            ),
            (Value::from("snapshot_age_secs"), Value::from(2u64)),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ];
        let without_plan = StatusCard::from_value(&Value::Map(entries.clone())).unwrap();
        assert_eq!(without_plan.repo.as_ref().unwrap().name, "proj");
        assert_eq!(without_plan.todo.as_ref().unwrap().total, 3);

        entries.push((
            Value::from("plan"),
            Value::Map(vec![
                (Value::from("title"), Value::from("Ship")),
                (Value::from("owner"), Value::from("ada")),
            ]),
        ));
        let with_plan = StatusCard::from_value(&Value::Map(entries)).unwrap();
        assert_eq!(with_plan, without_plan);
    }

    fn card_with(key: &str, value: Value) -> Value {
        Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("state"),
                Value::Map(vec![(Value::from("code"), Value::from(STATE_IDLE))]),
            ),
            (Value::from(key), value),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ])
    }

    #[test]
    fn a_plan_that_is_not_a_map_is_malformed() {
        for plan in [Value::from("Ship"), Value::from(1)] {
            assert_eq!(
                StatusCard::from_value(&card_with("plan", plan)).unwrap_err(),
                StatusError::Malformed("`plan` is not a map".into())
            );
        }
    }

    #[test]
    fn a_plan_without_a_usable_title_is_malformed() {
        for title in [None, Some(Value::Nil), Some(Value::from(" \u{200B} "))] {
            let plan = Value::Map(
                title
                    .map(|title| (Value::from("title"), title))
                    .into_iter()
                    .collect(),
            );
            assert_eq!(
                StatusCard::from_value(&card_with("plan", plan)).unwrap_err(),
                StatusError::Malformed("`plan.title` is missing or blank".into())
            );
        }
        let plan = Value::Map(vec![(Value::from("title"), Value::from(7))]);
        assert_eq!(
            StatusCard::from_value(&card_with("plan", plan)).unwrap_err(),
            StatusError::Malformed("`title` is not a string".into())
        );
    }

    fn card_with_state(state: Vec<(Value, Value)>) -> Value {
        Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (Value::from("state"), Value::Map(state)),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ])
    }

    #[test]
    fn state_codes_above_a_byte_are_kept_and_rendered_as_unknown() {
        for code in [256u64, 1u64 << 40, u64::MAX] {
            let value = card_with_state(vec![(Value::from("code"), Value::from(code))]);
            let card = StatusCard::from_value(&value).unwrap();
            assert_eq!(card.state.code, code);
            let text = render_for_human(&card, now());
            assert!(text.contains(&format!("state: unknown ({code})")), "{text}");
        }
        assert!(matches!(
            StatusCard::from_value(&card_with_state(vec![(
                Value::from("code"),
                Value::from("x")
            )])),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&card_with_state(vec![(Value::from("code"), Value::Nil)])),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&card_with_state(Vec::new())),
            Err(StatusError::Malformed(_))
        ));
    }

    fn todo_map(done: Value, total: Value) -> Value {
        Value::Map(vec![
            (Value::from("done"), done),
            (Value::from("total"), total),
        ])
    }

    #[test]
    fn todo_counts_above_u32_saturate_on_read() {
        let card = StatusCard::from_value(&card_with(
            "todo",
            todo_map(Value::from(1u64 << 33), Value::from(u64::MAX)),
        ))
        .unwrap();
        let todo = card.todo.unwrap();
        assert_eq!(todo.done, u32::MAX);
        assert_eq!(todo.total, u32::MAX);

        let card = StatusCard::from_value(&card_with(
            "todo",
            todo_map(Value::from(u64::from(u32::MAX)), Value::from(3u64)),
        ))
        .unwrap();
        assert_eq!(card.todo.unwrap().done, u32::MAX);

        assert!(matches!(
            StatusCard::from_value(&card_with(
                "todo",
                todo_map(Value::from("1"), Value::from(2u64))
            )),
            Err(StatusError::Malformed(_))
        ));
        assert!(matches!(
            StatusCard::from_value(&card_with("todo", todo_map(Value::Nil, Value::from(2u64)))),
            Err(StatusError::Malformed(_))
        ));
    }

    /// A hand-packed card so the test controls the msgpack *format family* of each
    /// number, which `Value::from` would normalise away.
    fn packed_card(code: &[u8], done: &[u8], total: &[u8]) -> Vec<u8> {
        fn fixstr(text: &str) -> Vec<u8> {
            let mut out = vec![0xa0 | u8::try_from(text.len()).unwrap()];
            out.extend_from_slice(text.as_bytes());
            out
        }
        let mut bytes = vec![0x84];
        bytes.extend(fixstr("v"));
        bytes.push(0x01);
        bytes.extend(fixstr("state"));
        bytes.push(0x82);
        bytes.extend(fixstr("code"));
        bytes.extend_from_slice(code);
        bytes.extend(fixstr("extra"));
        bytes.push(0xc0);
        bytes.extend(fixstr("todo"));
        bytes.push(0x82);
        bytes.extend(fixstr("done"));
        bytes.extend_from_slice(done);
        bytes.extend(fixstr("total"));
        bytes.extend_from_slice(total);
        bytes.extend(fixstr("served_at_secs"));
        bytes.push(0x05);
        bytes
    }

    fn read_packed(bytes: &[u8]) -> Result<StatusCard, StatusError> {
        let value = rmpv::decode::read_value(&mut &bytes[..]).unwrap();
        StatusCard::from_value(&value)
    }

    #[test]
    fn a_uint_is_accepted_from_every_non_negative_msgpack_int_format() {
        // `uint` means a non-negative integer, whichever int format family the encoder
        // picked: positive values in the signed formats are kept, negatives and floats are
        // not, and an unknown `state` sub-key alongside is ignored.
        let int16_256 = [0xd1, 0x01, 0x00];
        let int64_2_pow_33 = {
            let mut out = vec![0xd3];
            out.extend_from_slice(&(1i64 << 33).to_be_bytes());
            out
        };
        let uint64_2_pow_40 = {
            let mut out = vec![0xcf];
            out.extend_from_slice(&(1u64 << 40).to_be_bytes());
            out
        };
        let card = read_packed(&packed_card(&int16_256, &int64_2_pow_33, &uint64_2_pow_40))
            .expect("positive signed-format ints are uints");
        assert_eq!(card.state.code, 256);
        let todo = card.todo.clone().unwrap();
        assert_eq!((todo.done, todo.total), (u32::MAX, u32::MAX));
        assert!(
            render_for_human(&card, now()).contains("state: unknown (256)"),
            "{}",
            render_for_human(&card, now())
        );

        let card = read_packed(&packed_card(&uint64_2_pow_40, &[0x01], &[0x02])).unwrap();
        assert_eq!(card.state.code, 1 << 40);
        assert_eq!(card.todo.map(|todo| (todo.done, todo.total)), Some((1, 2)));

        let int8_1 = [0xd0, 0x01];
        let card = read_packed(&packed_card(&int8_1, &int8_1, &int8_1)).unwrap();
        assert_eq!(card.state.code, STATE_IDLE);
        assert!(render_for_human(&card, now()).contains("state: idle"));

        let negative_fixint = [0xff];
        let float64_one = {
            let mut out = vec![0xcb];
            out.extend_from_slice(&1.0f64.to_be_bytes());
            out
        };
        for wrong in [&negative_fixint[..], &float64_one[..]] {
            for (label, bytes) in [
                ("code", packed_card(wrong, &[0x01], &[0x02])),
                ("done", packed_card(&[0x01], wrong, &[0x02])),
                ("total", packed_card(&[0x01], &[0x01], wrong)),
            ] {
                match read_packed(&bytes) {
                    Err(StatusError::Malformed(message)) => assert!(
                        message.contains(label) && message.contains("non-negative integer"),
                        "{label}: {message}"
                    ),
                    other => panic!("{label} = {wrong:?} must be Malformed, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn saturated_counts_and_wide_codes_are_a_decode_encode_fixed_point() {
        // Reading saturates `todo.*`; what a consumer then re-emits is the saturated
        // count, and reading that back changes nothing. The code is re-emitted verbatim.
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("code"), Value::from(u64::MAX)),
                    (Value::from("since_secs"), Value::from(7u64)),
                ]),
            ),
            (
                Value::from("todo"),
                todo_map(Value::from(1u64 << 33), Value::from(u64::MAX)),
            ),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ]);
        let card = StatusCard::from_value(&value).unwrap();
        assert_eq!(card.state.since_secs, Some(7));

        let reencoded = card.to_value();
        let fields = Fields::of(&reencoded).unwrap();
        let state = fields.map("state").unwrap().unwrap();
        assert_eq!(state.u64("code").unwrap(), Some(u64::MAX));
        let todo = fields.map("todo").unwrap().unwrap();
        assert_eq!(todo.u64("done").unwrap(), Some(u64::from(u32::MAX)));
        assert_eq!(todo.u64("total").unwrap(), Some(u64::from(u32::MAX)));

        assert_eq!(StatusCard::from_value(&reencoded), Ok(card.clone()));
        let twice = StatusCard::from_value(&reencoded).unwrap().to_value();
        assert_eq!(encoded(&card), {
            let mut bytes = Vec::new();
            rmpv::encode::write_value(&mut bytes, &twice).unwrap();
            bytes
        });
    }

    #[test]
    fn a_wire_card_at_every_numeric_extreme_renders_both_counts_verbatim() {
        // Saturation can leave `done` past `total`; the human rendering prints the two
        // counts as read and computes nothing from them, an unknown code is named with its
        // value, and the ages at `u64::MAX` are kept as sent and rendered at either end of
        // the clock without arithmetic overflow.
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("code"), Value::from(1u64 << 40)),
                    (Value::from("since_secs"), Value::from(u64::MAX)),
                ]),
            ),
            (
                Value::from("todo"),
                todo_map(Value::from(1u64 << 33), Value::from(5u64)),
            ),
            (Value::from("snapshot_age_secs"), Value::from(u64::MAX)),
            (Value::from("served_at_secs"), Value::from(u64::MAX)),
        ]);
        let card = StatusCard::from_value(&value).expect("every number is a uint");
        assert_eq!(card.state.since_secs, Some(u64::MAX));
        assert_eq!(card.snapshot_age_secs, Some(u64::MAX));
        assert_eq!(card.served_at_secs, u64::MAX);
        let (done, total) = card.todo.as_ref().map(|t| (t.done, t.total)).unwrap();
        assert_eq!((done, total), (u32::MAX, 5));

        // The far end is the last second RFC 3339 can spell (9999-12-31T23:59:59Z): a
        // `SystemTime` on every platform, where Windows' clock, i64 100-ns ticks ending in
        // the year 30828, cannot hold `UNIX_EPOCH + u64::MAX / 2` seconds.
        for at in [
            UNIX_EPOCH,
            now(),
            UNIX_EPOCH + Duration::from_secs(253_402_300_799),
        ] {
            let text = render_for_human(&card, at);
            assert!(
                text.contains("\nstate: unknown (1099511627776)\n"),
                "{text}"
            );
            assert!(text.contains("\ntodo: 4294967295/5\n"), "{text}");
            assert!(text.contains("\nsince: "), "{text}");
            assert!(
                text.contains(&format!("\nsnapshot: {}s old when served\n", u64::MAX)),
                "{text}"
            );
            assert!(
                text.lines().last().unwrap().starts_with("served: "),
                "{text}"
            );
        }
    }

    #[test]
    fn about_is_sanitised_and_cut_on_a_character_boundary() {
        let about = format!("\u{1b}[31m{}\u{202E}", "\u{e9}".repeat(ABOUT_MAX_CHARS + 5));
        let card = StatusCard::from_value(&card_with("about", Value::from(about))).unwrap();
        let about = card.about.as_deref().unwrap();
        assert_eq!(about.chars().count(), ABOUT_MAX_CHARS);
        assert_eq!(about.len(), ABOUT_MAX_CHARS * 2);
        assert!(about.chars().all(|c| c == '\u{e9}'), "{about:?}");

        let numeric = StatusCard::from_value(&card_with("about", Value::from(7u64))).unwrap();
        assert_eq!(
            numeric.about, None,
            "an `about` that is not a string reads as absent, not as a malformed card"
        );
        let blank = StatusCard::from_value(&card_with("about", Value::from(" \u{200B} "))).unwrap();
        assert_eq!(blank.about, None);
    }

    #[test]
    fn caps_skips_entries_that_are_not_text_and_drops_those_past_the_cap() {
        let mut entries: Vec<Value> = (0..20).map(|i| Value::from(format!("cap-{i}"))).collect();
        entries[3] = Value::from(3u64);
        entries[5] = Value::from("\u{1b}[2J");
        entries[7] = Value::from(format!("fetch{}", "x".repeat(CAP_MAX_CHARS)));
        let card = StatusCard::from_value(&card_with("caps", Value::Array(entries))).unwrap();
        assert_eq!(card.caps.len(), CAPS_MAX_ENTRIES - 2);
        assert!(
            card.caps
                .iter()
                .all(|cap| cap.chars().count() <= CAP_MAX_CHARS)
        );
        assert_eq!(card.caps[0], "cap-0");
        assert_eq!(card.caps[3], "cap-4");
        assert_eq!(card.caps[4], "cap-6");
        assert_eq!(
            card.caps[5],
            format!("fetch{}", "x".repeat(CAP_MAX_CHARS - 5)),
            "an over-long entry is cut, not dropped"
        );
        assert_eq!(card.caps[6], "cap-8");
        assert_eq!(card.caps.last().map(String::as_str), Some("cap-15"));
        assert!(!card.caps.iter().any(|cap| cap.contains("cap-16")));

        let empty = StatusCard::from_value(&card_with("caps", Value::Array(vec![]))).unwrap();
        assert!(empty.caps.is_empty());
        let nil = StatusCard::from_value(&card_with("caps", Value::Nil)).unwrap();
        assert!(nil.caps.is_empty());
    }

    fn string_map(entries: Vec<(&str, Value)>) -> Value {
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (Value::from(key), value))
                .collect(),
        )
    }

    /// The `work` example of the spec's Appendix D.
    fn appendix_d_work() -> Value {
        string_map(vec![(
            "profiles",
            Value::Array(vec![string_map(vec![
                ("name", Value::from("coding")),
                ("default", Value::from(true)),
                (
                    "params",
                    Value::Array(vec![
                        string_map(vec![
                            ("name", Value::from("repo")),
                            ("type", Value::from("str")),
                            ("required", Value::from(true)),
                            ("max_chars", Value::from(200u64)),
                            ("pattern", Value::from(true)),
                        ]),
                        string_map(vec![
                            ("name", Value::from("ref")),
                            ("type", Value::from("str")),
                            ("max_chars", Value::from(64u64)),
                        ]),
                    ]),
                ),
            ])]),
        )])
    }

    fn card_with_work(work: Value) -> Result<StatusCard, StatusError> {
        StatusCard::from_value(&maximal_card().encode(&[("work".to_string(), work)]))
    }

    fn assert_work_reads_as_absent(work: Value) {
        let without = StatusCard::from_value(&maximal_card().to_value()).unwrap();
        assert_eq!(card_with_work(work.clone()), Ok(without), "{work}");
    }

    fn appendix_d_profiles() -> Vec<ProfileDescriptor> {
        let repo = ParamDescriptor {
            name: "repo".to_string(),
            kind: ParamType::Str,
            required: true,
            max_chars: Some(200),
            values: None,
            pattern: true,
        };
        let reference = ParamDescriptor {
            name: "ref".to_string(),
            required: false,
            max_chars: Some(64),
            pattern: false,
            ..repo.clone()
        };
        vec![ProfileDescriptor {
            name: "coding".to_string(),
            default: true,
            params: Some(vec![repo, reference]),
        }]
    }

    #[test]
    fn the_appendix_d_work_parses_to_its_descriptors() {
        let card = card_with_work(appendix_d_work()).unwrap();
        assert_eq!(
            card.work,
            Some(WorkOffer {
                profiles: appendix_d_profiles()
            })
        );
        assert_eq!(
            StatusCard { work: None, ..card },
            StatusCard::from_value(&maximal_card().to_value()).unwrap()
        );
    }

    #[test]
    fn a_served_card_carrying_the_appendix_d_work_reads_back_and_re_emits_it_unchanged() {
        let served = ServedCard {
            card: build_card(
                Some(&snapshot_fixture()),
                None,
                None,
                None,
                None,
                &[],
                now(),
            ),
            extra_fields: vec![("work".to_string(), appendix_d_work())],
        };
        let card = StatusCard::from_value(&served.to_value()).unwrap();
        let work = card.work.expect("the work field reads back");
        assert_eq!(work.profiles, appendix_d_profiles());
        assert_eq!(
            work_card_field(&work.profiles),
            Some(("work".to_string(), appendix_d_work()))
        );
    }

    #[test]
    fn the_work_key_is_not_a_base_card_key() {
        let (key, _) = work_card_field(&appendix_d_profiles()).unwrap();
        assert_eq!(key, "work");
        for base in [
            maximal_card(),
            build_card(
                Some(&snapshot_fixture()),
                None,
                None,
                None,
                None,
                &[],
                now(),
            ),
        ] {
            let value = base.to_value();
            assert!(!keys(&value).contains(&key.as_str()), "{value}");
        }
    }

    #[test]
    fn work_that_is_not_a_map_reads_as_absent() {
        for work in [
            Value::from("coding"),
            Value::from(7u64),
            Value::Array(vec![appendix_d_work()]),
            Value::from(true),
        ] {
            assert_work_reads_as_absent(work);
        }
    }

    #[test]
    fn a_nil_work_reads_as_absent() {
        assert_work_reads_as_absent(Value::Nil);
    }

    #[test]
    fn work_over_the_byte_cap_reads_as_absent() {
        let Value::Map(mut entries) = appendix_d_work() else {
            unreachable!("the example is a map");
        };
        entries.push((
            Value::from("pad"),
            Value::from("x".repeat(WORK_CARD_MAX_BYTES)),
        ));
        assert_work_reads_as_absent(Value::Map(entries));
    }

    #[test]
    fn work_whose_profiles_is_not_a_list_reads_as_absent() {
        assert_work_reads_as_absent(string_map(vec![("profiles", Value::from("coding"))]));
    }

    #[test]
    fn work_with_no_valid_profile_reads_as_absent() {
        assert_work_reads_as_absent(string_map(vec![(
            "profiles",
            Value::Array(vec![
                Value::from(1u64),
                Value::from("coding"),
                string_map(vec![("default", Value::from(true))]),
                string_map(vec![("name", Value::from(" "))]),
            ]),
        )]));
        assert_work_reads_as_absent(string_map(vec![("profiles", Value::Array(vec![]))]));
        assert_work_reads_as_absent(string_map(vec![]));
    }

    #[test]
    fn a_card_without_work_has_none() {
        let card = StatusCard::from_value(&maximal_card().to_value()).unwrap();
        assert_eq!(card.work, None);
        assert_eq!(card, maximal_card());
    }

    #[test]
    fn caps_that_are_not_a_list_read_as_no_caps() {
        for wrong in [
            Value::Map(vec![(Value::from("fetch"), Value::Boolean(true))]),
            Value::from("fetch"),
            Value::from(1u64),
        ] {
            let card = StatusCard::from_value(&card_with("caps", wrong)).unwrap();
            assert!(card.caps.is_empty(), "{:?}", card.caps);
        }
    }

    /// A key sent twice reads as its first occurrence, in the card and in its sub-maps,
    /// and a nil first occurrence hides a later value rather than falling through to it.
    #[test]
    fn a_repeated_card_key_reads_as_its_first_occurrence_even_when_that_is_nil() {
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(STATUS_CARD_VERSION)),
            (Value::from("v"), Value::from(STATUS_CARD_VERSION + 1)),
            (Value::from("objective"), Value::from("first")),
            (Value::from("objective"), Value::from("second")),
            (Value::from("display_name"), Value::Nil),
            (Value::from("display_name"), Value::from("hidden")),
            (Value::from("about"), Value::Nil),
            (Value::from("about"), Value::from("hidden")),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from("code"), Value::from(STATE_IDLE)),
                    (Value::from("code"), Value::from(STATE_WORKING)),
                    (Value::from("since_secs"), Value::Nil),
                    (Value::from("since_secs"), Value::from(9u64)),
                ]),
            ),
            (Value::from("state"), Value::from("not a map")),
            (
                Value::from("todo"),
                Value::Map(vec![
                    (Value::from("done"), Value::from(1u64)),
                    (Value::from("done"), Value::from(2u64)),
                    (Value::from("total"), Value::from(3u64)),
                ]),
            ),
            (Value::from("caps"), Value::Nil),
            (
                Value::from("caps"),
                Value::Array(vec![Value::from("fetch")]),
            ),
            (Value::from("served_at_secs"), Value::from(5u64)),
            (Value::from("served_at_secs"), Value::from("late")),
        ]);
        let card = StatusCard::from_value(&value).unwrap();
        assert_eq!(card.objective.as_deref(), Some("first"));
        assert_eq!(card.display_name, None);
        assert_eq!(card.about, None);
        assert_eq!(card.state.code, STATE_IDLE);
        assert_eq!(card.state.since_secs, None);
        assert_eq!(card.todo.map(|todo| todo.done), Some(1));
        assert!(card.caps.is_empty(), "{:?}", card.caps);
        assert_eq!(card.served_at_secs, 5);

        let hidden_required = Value::Map(vec![
            (Value::from("v"), Value::Nil),
            (Value::from("v"), Value::from(STATUS_CARD_VERSION)),
        ]);
        assert_eq!(
            StatusCard::from_value(&hidden_required),
            Err(malformed("`v` is missing"))
        );
    }

    /// Of two `work` keys only the first is read: a valid one ahead of a malformed one is
    /// the offer, and a malformed one ahead of a valid one leaves the card without work.
    #[test]
    fn a_repeated_work_key_reads_as_its_first_occurrence() {
        let twice = |first: Value, second: Value| {
            StatusCard::from_value(
                &maximal_card()
                    .encode(&[("work".to_string(), first), ("work".to_string(), second)]),
            )
            .unwrap()
        };

        let valid_first = twice(appendix_d_work(), Value::from("coding"));
        assert_eq!(
            valid_first.work,
            Some(WorkOffer {
                profiles: appendix_d_profiles()
            })
        );

        let malformed_first = twice(Value::from("coding"), appendix_d_work());
        assert_eq!(malformed_first, maximal_card());
    }

    /// The whole card of the spec's worked example, `caps` naming `work` and the `work`
    /// sub-map after it, decodes and re-encodes to the identical msgpack value. The
    /// encoder writes `work` as an extra field of a served card, so the re-encoding goes
    /// through `ServedCard` the way the status provider serves it; the example's keys are
    /// laid out in the encoder's order, so key order is part of what is compared.
    #[test]
    fn the_appendix_d_card_round_trips_to_the_identical_value() {
        let original = string_map(vec![
            ("v", Value::from(STATUS_CARD_VERSION)),
            ("display_name", Value::from("Alex")),
            (
                "state",
                string_map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::from(1_789_999_000u64)),
                ]),
            ),
            (
                "caps",
                Value::Array(vec![Value::from("fetch"), Value::from("work")]),
            ),
            ("work", appendix_d_work()),
            ("served_at_secs", Value::from(1_790_000_000u64)),
        ]);

        let card = StatusCard::from_value(&original).unwrap();
        let offer = card.work.clone().expect("the example offers work");
        assert_eq!(offer.profiles, appendix_d_profiles());
        assert_eq!(card.caps, vec!["fetch".to_string(), "work".to_string()]);
        let served = ServedCard {
            card: StatusCard { work: None, ..card },
            extra_fields: work_card_field(&offer.profiles).into_iter().collect(),
        };

        let reencoded = served.to_value();
        assert_eq!(reencoded, original);
        assert_eq!(packed(&reencoded), packed(&original));
    }

    /// A card string is a msgpack `str` holding UTF-8 and nothing else: `bin`, or a `str`
    /// whose bytes are not UTF-8, is not a string to a required-type key.
    #[test]
    fn card_text_is_a_utf8_str_only() {
        use crate::mesh::test_support::non_utf8_str;

        for wrong in [
            Value::Binary(b"objective".to_vec()),
            non_utf8_str(&[0xff, b'o', b'k']),
        ] {
            assert_eq!(
                StatusCard::from_value(&card_with("objective", wrong.clone())),
                Err(malformed("`objective` is not a string")),
                "{wrong:?}"
            );
            let repo = Value::Map(vec![(Value::from("name"), wrong.clone())]);
            assert_eq!(
                StatusCard::from_value(&card_with("repo", repo)),
                Err(malformed("`name` is not a string")),
                "{wrong:?}"
            );
            let card = StatusCard::from_value(&card_with("session", wrong.clone())).unwrap();
            assert_eq!(card.session, None, "{wrong:?}");
        }
    }

    /// Only string keys name a field; an integer key is skipped whatever it holds.
    #[test]
    fn integer_card_keys_name_nothing() {
        let value = Value::Map(vec![
            (Value::from(0u64), Value::from("objective")),
            (Value::from("v"), Value::from(1u64)),
            (
                Value::from("state"),
                Value::Map(vec![
                    (Value::from(1u64), Value::from(STATE_WORKING)),
                    (Value::from("code"), Value::from(STATE_IDLE)),
                ]),
            ),
            (Value::from(2u64), Value::from(5u64)),
        ]);
        assert_eq!(
            StatusCard::from_value(&value),
            Err(malformed("`served_at_secs` is missing"))
        );
        let Value::Map(mut entries) = value else {
            unreachable!("the fixture is a map");
        };
        entries.push((Value::from("served_at_secs"), Value::from(5u64)));
        let card = StatusCard::from_value(&Value::Map(entries)).unwrap();
        assert_eq!(card.objective, None);
        assert_eq!(card.state.code, STATE_IDLE);
    }

    /// A count is an unsigned integer: a negative one or a float is malformed, and one
    /// past `u32::MAX` saturates. `v` is read the same way.
    #[test]
    fn card_numbers_are_unsigned_integers_and_todo_counts_saturate() {
        for wrong in [Value::from(-1i64), Value::F64(1.0), Value::from("1")] {
            assert_eq!(
                StatusCard::from_value(&with_version(
                    &build_card(None, None, None, None, None, &[], now()),
                    wrong.clone()
                )),
                Err(malformed("`v` is not a non-negative integer")),
                "{wrong:?}"
            );
        }
        let card = StatusCard::from_value(&card_with(
            "todo",
            todo_map(Value::from(u64::from(u32::MAX) + 1), Value::from(0u64)),
        ))
        .unwrap();
        assert_eq!(
            card.todo.map(|todo| (todo.done, todo.total)),
            Some((u32::MAX, 0))
        );
    }

    /// A `v: 1` reader that did not know `about` and `caps` would have ignored them, so a
    /// malformed one may not refuse the card now; the rest reads as if they were absent.
    #[test]
    fn a_card_with_a_malformed_about_and_caps_still_reads_the_rest_intact() {
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (Value::from("display_name"), Value::from("Alex")),
            (
                Value::from("state"),
                Value::Map(vec![(Value::from("code"), Value::from(STATE_IDLE))]),
            ),
            (Value::from("about"), Value::Array(vec![Value::from("x")])),
            (Value::from("caps"), Value::from("fetch")),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ]);

        let card = StatusCard::from_value(&value).unwrap();

        assert_eq!(card.display_name.as_deref(), Some("Alex"));
        assert_eq!(card.state.code, STATE_IDLE);
        assert_eq!(card.served_at_secs, 5);
        assert_eq!(card.about, None);
        assert!(card.caps.is_empty());
        assert_eq!(StatusCard::from_value(&card.to_value()), Ok(card));
    }

    /// Ignore-on-receipt for the card: the lenient readers must hold
    /// for the shapes a non-Rust peer can put on the wire that are not `rmpv` strings
    /// (msgpack `bin` and a `str` holding bytes that are not UTF-8) and must hold after a
    /// real encode then decode, not only on a hand-built `Value`. A wrong-typed `about` is
    /// absent, every non-text `caps` entry is skipped, and the card's required keys read
    /// as served.
    #[test]
    fn binary_and_invalid_utf8_about_and_caps_read_as_absent_through_msgpack_bytes() {
        // `rmpv` only builds a `Utf8String` from valid text, so the invalid `str` is made
        // the way a peer would make it: a 3-byte fixstr whose bytes are not UTF-8,
        // patched over a 3-byte marker after encoding.
        const MARKER: &str = "QQQ";
        fn patch_marker(bytes: &mut [u8]) {
            let needle = [0xa3, b'Q', b'Q', b'Q'];
            let at = bytes.windows(4).position(|w| w == needle).unwrap();
            bytes[at + 1..at + 4].copy_from_slice(&[0xff, 0xfe, 0x41]);
            assert!(!bytes.windows(4).any(|w| w == needle));
        }
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (Value::from("display_name"), Value::from("Alex")),
            (
                Value::from("state"),
                Value::Map(vec![(Value::from("code"), Value::from(STATE_IDLE))]),
            ),
            (
                Value::from("about"),
                Value::Binary(b"about as bytes".to_vec()),
            ),
            (
                Value::from("caps"),
                Value::Array(vec![
                    Value::Binary(b"fetch".to_vec()),
                    Value::from(MARKER),
                    Value::Boolean(true),
                    Value::from("fetch"),
                    Value::Nil,
                    Value::Array(vec![Value::from("nested")]),
                    Value::from("sync"),
                ]),
            ),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ]);
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &value).unwrap();
        patch_marker(&mut bytes);
        let decoded = rmpv::decode::read_value(&mut bytes.as_slice()).unwrap();

        let card = StatusCard::from_value(&decoded).unwrap();

        assert_eq!(card.about, None, "msgpack bin is not a string");
        assert_eq!(card.caps, vec!["fetch".to_string(), "sync".to_string()]);
        assert_eq!(card.display_name.as_deref(), Some("Alex"));
        assert_eq!(card.state.code, STATE_IDLE);
        assert_eq!(card.served_at_secs, 5);
        assert_eq!(StatusCard::from_value(&card.to_value()), Ok(card));

        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &card_with("about", Value::from(MARKER))).unwrap();
        patch_marker(&mut bytes);
        let decoded = rmpv::decode::read_value(&mut bytes.as_slice()).unwrap();
        let card = StatusCard::from_value(&decoded).unwrap();
        assert_eq!(card.about, None, "a str that is not UTF-8 reads as absent");
    }

    #[test]
    fn unknown_caps_are_kept_and_the_maximal_card_round_trips_about_and_caps() {
        let card = StatusCard::from_value(&card_with(
            "caps",
            Value::Array(vec![Value::from("fetch"), Value::from("teleport")]),
        ))
        .unwrap();
        assert_eq!(card.caps, vec!["fetch".to_string(), "teleport".to_string()]);

        let card = maximal_card();
        let decoded = StatusCard::from_value(&card.to_value()).unwrap();
        assert_eq!(decoded.about, card.about);
        assert_eq!(decoded.caps, card.caps);
        assert_eq!(decoded, card);
    }

    #[test]
    fn build_card_sanitises_about_and_copies_caps_as_given() {
        let caps = vec!["fetch".to_string()];
        let card = build_card(
            None,
            None,
            None,
            None,
            Some("  Ask me about the \u{1b}[31mmesh\u{1b}[0m  "),
            &caps,
            now(),
        );
        assert_eq!(card.about.as_deref(), Some("Ask me about the mesh"));
        assert_eq!(card.caps, caps);

        let blank = build_card(None, None, None, None, Some(" \t "), &[], now());
        assert_eq!(blank.about, None);
        assert!(blank.caps.is_empty());
    }

    #[test]
    fn decoding_sanitises_and_caps_peer_text_and_refuses_a_blank_required_string() {
        let objective = format!("\u{1b}[31m{}\u{202E}", "y".repeat(10 * 1024));
        let value = Value::Map(vec![
            (Value::from("v"), Value::from(1u64)),
            (Value::from("objective"), Value::from(objective)),
            (
                Value::from("state"),
                Value::Map(vec![(Value::from("code"), Value::from(STATE_IDLE))]),
            ),
            (Value::from("served_at_secs"), Value::from(5u64)),
        ]);
        let card = StatusCard::from_value(&value).unwrap();
        let objective = card.objective.as_deref().unwrap();
        assert_eq!(objective.chars().count(), OBJECTIVE_MAX_CHARS);
        assert!(objective.chars().all(|c| c == 'y'), "{objective:?}");

        let Value::Map(mut entries) = value else {
            unreachable!("the fixture is a map");
        };
        entries.push((
            Value::from("repo"),
            Value::Map(vec![(Value::from("name"), Value::from("\u{1b}[2J"))]),
        ));
        let err = StatusCard::from_value(&Value::Map(entries)).unwrap_err();
        assert_eq!(
            err,
            StatusError::Malformed("`repo.name` is missing or blank".into())
        );
    }

    #[test]
    fn card_text_goes_through_display_text_and_never_leaks_paths_or_session_data() {
        let snapshot = adversarial_snapshot();
        let display_name = format!("Zed\u{1b}[2J Quill{}", "\u{1f600}".repeat(70));
        let about = format!("help\u{1b}[31m with\u{200B} the mesh {}", "a".repeat(300));
        let caps = vec!["fetch".to_string()];
        let card = build_card(
            Some(&snapshot),
            None,
            None,
            Some(&display_name),
            Some(&about),
            &caps,
            now(),
        );

        let objective = card.objective.as_deref().unwrap();
        assert_eq!(objective.chars().count(), OBJECTIVE_MAX_CHARS);
        assert!(objective.chars().all(|c| c == 'x'));

        let name = card.display_name.as_deref().unwrap();
        assert_eq!(name.chars().count(), DISPLAY_NAME_MAX_CHARS);
        assert!(name.starts_with("Zed Quill"), "{name:?}");
        assert!(name.ends_with('\u{1f600}'), "{name:?}");

        let about = card.about.as_deref().unwrap();
        assert_eq!(about.chars().count(), ABOUT_MAX_CHARS);
        assert!(about.starts_with("help with the mesh aaa"), "{about:?}");
        assert_eq!(card.caps, caps);

        let repo = card.repo.as_ref().unwrap();
        assert_eq!(repo.name, "proj");
        assert_eq!(repo.branch.as_deref(), Some("feat/spoof"));

        let todo = card.todo.as_ref().unwrap();
        assert_eq!(todo.goal.as_deref(), Some("goal red with  breaks"));
        assert_eq!((todo.done, todo.total), (1, 2));

        let session = card.session.as_deref().unwrap();
        assert_eq!(session.chars().count(), NAME_MAX_CHARS);
        assert!(session.starts_with("review workss"), "{session:?}");
        assert_eq!(
            card.person_name, None,
            "build_card reads no configured name"
        );

        assert_eq!(card.state.code, STATE_WORKING);
        assert_eq!(card.snapshot_age_secs, Some(7));

        for text in texts(&card) {
            assert!(
                !text.chars().any(is_control_or_invisible),
                "a control or invisible character survived in {text:?}"
            );
        }
        let bytes = encoded(&card);
        for secret in [
            "SECRET-DIR",
            "/home/u",
            "ITEM-SECRET-1",
            "ITEM-SECRET-2",
            "BRIEF-SECRET",
            "\u{200B}",
            "\u{202E}",
            "\u{2060}",
        ] {
            assert!(!contains_bytes(&bytes, secret), "{secret:?} leaked");
        }
        assert_eq!(StatusCard::from_value(&card.to_value()), Ok(card));
    }

    #[test]
    fn display_text_caps_on_a_character_boundary() {
        let sixty_five_accents = "\u{e9}".repeat(65);
        let capped = display_text(&sixty_five_accents, 64).unwrap();
        assert_eq!(capped.chars().count(), 64);
        assert_eq!(capped.len(), 128);
        assert_eq!(capped, "\u{e9}".repeat(64));

        let emoji_at_the_cap = format!("{}\u{1f600}\u{1f600}", "a".repeat(63));
        let capped = display_text(&emoji_at_the_cap, 64).unwrap();
        assert_eq!(capped.chars().count(), 64);
        assert!(capped.ends_with('\u{1f600}'));
        assert_eq!(capped.len(), 63 + 4);

        let space_at_the_cap = format!("{} {}", "a".repeat(63), "b".repeat(5));
        let capped = display_text(&space_at_the_cap, 64).unwrap();
        assert_eq!(capped, "a".repeat(63));

        assert_eq!(display_text("  \u{1b}[31m \r\n\t ", 64), None);
        assert_eq!(display_text("\u{200B}\u{FEFF}", 64), None);
        assert_eq!(display_text("  keep  ", 64).as_deref(), Some("keep"));
    }

    #[test]
    fn repo_name_is_the_root_basename_or_nothing() {
        let mut snapshot = snapshot_fixture();
        snapshot.repo = Some(RepoInfo {
            root: PathBuf::from("/home/u/proj"),
            branch: None,
        });
        let card = build_card(Some(&snapshot), None, None, None, None, &[], now());
        assert_eq!(
            card.repo,
            Some(CardRepo {
                name: "proj".into(),
                branch: None,
            })
        );

        snapshot.repo = Some(RepoInfo {
            root: PathBuf::from("/"),
            branch: Some("main".into()),
        });
        let card = build_card(Some(&snapshot), None, None, None, None, &[], now());
        assert_eq!(card.repo, None);
    }

    #[test]
    fn todo_is_absent_when_empty_and_counts_done_items() {
        let mut snapshot = snapshot_fixture();
        snapshot.todo = TodoList::default();
        assert_eq!(
            build_card(Some(&snapshot), None, None, None, None, &[], now()).todo,
            None
        );

        snapshot.todo.goal = "  finish  ".into();
        let card = build_card(Some(&snapshot), None, None, None, None, &[], now());
        assert_eq!(
            card.todo,
            Some(CardTodo {
                goal: Some("finish".into()),
                done: 0,
                total: 0,
            })
        );
    }

    #[test]
    fn card_module_never_names_store_and_forward() {
        let needle = ["propag", "at"].concat();
        let card_rs = rust_sources()
            .into_iter()
            .find(|path| path.file_name().is_some_and(|file| file == "card.rs"))
            .expect("card.rs is among the mesh sources");
        let source = fs::read_to_string(&card_rs).unwrap();
        assert!(
            !source.contains(&needle),
            "{} must not reference {needle}",
            card_rs.display()
        );
    }

    fn maximal_card() -> StatusCard {
        StatusCard {
            display_name: Some("n".repeat(DISPLAY_NAME_MAX_CHARS)),
            session: Some("s".repeat(NAME_MAX_CHARS)),
            person_name: Some("p".repeat(NAME_MAX_CHARS)),
            objective: Some("o".repeat(OBJECTIVE_MAX_CHARS)),
            state: CardState {
                code: STATE_WORKING,
                since_secs: Some(u64::MAX),
            },
            repo: Some(CardRepo {
                name: "r".repeat(REPO_NAME_MAX_CHARS),
                branch: Some("b".repeat(BRANCH_MAX_CHARS)),
            }),
            todo: Some(CardTodo {
                goal: Some("g".repeat(TODO_GOAL_MAX_CHARS)),
                done: u32::MAX,
                total: u32::MAX,
            }),
            about: Some("a".repeat(ABOUT_MAX_CHARS)),
            caps: (0..CAPS_MAX_ENTRIES)
                .map(|_| "c".repeat(CAP_MAX_CHARS))
                .collect(),
            work: None,
            snapshot_age_secs: Some(u64::MAX),
            served_at_secs: u64::MAX,
        }
    }

    #[test]
    fn encoded_keys_are_only_the_documented_ones() {
        let card = maximal_card();
        let Value::Map(entries) = card.to_value() else {
            unreachable!("a card encodes as a map");
        };
        let keys: Vec<&str> = entries
            .iter()
            .map(|(key, _)| key.as_str().unwrap())
            .collect();
        assert_eq!(
            keys, BASE_CARD_KEYS,
            "a maximal card carries every documented key once"
        );
        assert_eq!(StatusCard::from_value(&card.to_value()), Ok(card));
    }

    #[test]
    fn maximal_card_exceeds_the_link_mdu_and_the_minimal_card_is_small() {
        assert!(encoded(&maximal_card()).len() > LINK_PACKET_MDU);
        assert!(encoded(&build_card(None, None, None, None, None, &[], now())).len() < 100);
    }

    #[test]
    fn human_rendering_keeps_unknown_state_codes() {
        let mut card = build_card(None, None, None, None, None, &[], now());
        card.state.code = 7;
        let text = render_for_human(&card, now());
        assert!(text.contains("state: unknown (7)"), "{text}");
        assert!(text.contains("name: (none)"), "{text}");
        assert!(text.contains("objective: (none)"), "{text}");
        assert!(!text.contains("about:"), "{text}");
        assert!(!text.contains("caps:"), "{text}");
        assert!(!text.contains("since:"), "{text}");
        assert!(!text.contains("repo:"), "{text}");
        assert!(text.contains("served: 0s ago"), "{text}");
    }

    #[test]
    fn human_rendering_labels_each_state_code_on_its_own_line() {
        for (code, line) in [
            (STATE_UNKNOWN, "state: unknown"),
            (STATE_IDLE, "state: idle"),
            (STATE_WORKING, "state: working"),
            (7, "state: unknown (7)"),
        ] {
            let mut card = build_card(None, None, None, None, None, &[], now());
            card.state.code = code;
            let text = render_for_human(&card, now());
            assert!(text.lines().any(|shown| shown == line), "{code}: {text}");
        }
    }

    /// The session and user a card advertises read as advertised, never as the bare
    /// `session` and `user` your own names for a session go by.
    #[test]
    fn human_rendering_labels_the_advertised_session_and_user() {
        let mut card = build_card(None, None, None, None, None, &[], now());
        card.session = Some("review".to_string());
        card.person_name = Some("Bea".to_string());
        let text = render_for_human(&card, now());
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"advertised session: review"), "{text}");
        assert!(lines.contains(&"advertised user: Bea"), "{text}");
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("session:") || line.starts_with("user:")),
            "{text}"
        );
    }

    #[test]
    fn human_rendering_saturates_every_peer_supplied_instant() {
        let text = render_for_human(&maximal_card(), now());
        assert!(text.contains("state: working"), "{text}");
        assert!(
            text.contains("since: 0s ago"),
            "an instant past the end of time reads as now: {text}"
        );
        assert!(text.contains("served: 0s ago"), "{text}");
        assert!(
            text.contains(&format!("todo: {}/{}", u32::MAX, u32::MAX)),
            "{text}"
        );
        let early = render_for_human(&maximal_card(), UNIX_EPOCH);
        assert!(early.contains("since: 0s ago"), "{early}");
        let mut aged = build_card(
            Some(&snapshot_fixture()),
            None,
            None,
            None,
            None,
            &[],
            now(),
        );
        aged.state.since_secs = Some(unix_secs(now()) - 3 * 3600);
        let text = render_for_human(&aged, now() + Duration::from_secs(90));
        assert!(text.contains("since: 3h ago"), "{text}");
        assert!(text.contains("served: 1m ago"), "{text}");
    }

    #[test]
    fn human_rendering_shows_the_repo_and_todo_when_present() {
        let text = render_for_human(&maximal_card(), now());
        let repo = "r".repeat(REPO_NAME_MAX_CHARS);
        let branch = "b".repeat(BRANCH_MAX_CHARS);
        assert!(text.contains("\nstate: working\n"), "{text}");
        assert!(
            text.contains(&format!("\nrepo: {repo} ({branch})\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "\ntodo: {}/{} ({})\n",
                u32::MAX,
                u32::MAX,
                "g".repeat(TODO_GOAL_MAX_CHARS)
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!("\nsnapshot: {}s old when served\n", u64::MAX)),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "\nobjective: {}\nabout: {}\ncaps: {}\nstate: working\n",
                "o".repeat(OBJECTIVE_MAX_CHARS),
                "a".repeat(ABOUT_MAX_CHARS),
                vec!["c".repeat(CAP_MAX_CHARS); CAPS_MAX_ENTRIES].join(", ")
            )),
            "{text}"
        );

        let card = build_card(
            Some(&snapshot_fixture()),
            None,
            None,
            Some("Ann"),
            None,
            &[],
            now(),
        );
        let text = render_for_human(&card, now() + Duration::from_secs(5));
        assert!(
            text.starts_with("name: Ann\nobjective: ship it\nstate: idle\n"),
            "{text}"
        );
        assert!(text.contains("served: 5s ago"), "{text}");

        let text = render_for_human(&build_card(None, None, None, None, None, &[], now()), now());
        assert!(text.contains("\nstate: unknown\n"), "{text}");
        let odd = StatusCard {
            state: CardState {
                code: 7,
                since_secs: None,
            },
            ..build_card(None, None, None, None, None, &[], now())
        };
        assert!(
            render_for_human(&odd, now()).contains("\nstate: unknown (7)\n"),
            "{text}"
        );
    }

    #[test]
    fn status_error_display_teaches_the_remedy() {
        let not_served = StatusError::NotServed(DispatchError::NoProvider {
            path: STATUS_PATH.to_string(),
        })
        .to_string();
        assert!(not_served.contains("/status"), "{not_served}");
        assert!(not_served.contains("older Coyote"), "{not_served}");
        assert_eq!(
            not_served,
            format!(
                "The session accepted the request but serves nothing at {STATUS_PATH}; it may be running an older Coyote without a status provider. mesh__peers --with_status shows its last card; at the prompt .mesh people info <session> does; ask that session's user to upgrade, then try again"
            )
        );
        let unknown_path = StatusError::NotServed(DispatchError::UnknownPath {
            path_hash: "0a0b".to_string(),
        })
        .to_string();
        assert_eq!(
            unknown_path,
            "The session answered unknown_path for path hash 0a0b, an answer only an older Coyote sends, so it runs a different Coyote from yours; ask that session's user which Coyote they run, and upgrade the older side"
        );
        let transport = StatusError::Transport(RequestError::NotRunning).to_string();
        assert!(
            transport.starts_with(&RequestError::NotRunning.to_string()),
            "{transport}"
        );
        assert!(
            transport.contains("answered live or not at all"),
            "{transport}"
        );
        let unopened = StatusError::Transport(RequestError::LinkNotOpened(
            "session abababab is not reachable".to_string(),
        ))
        .to_string();
        assert_eq!(
            unopened,
            "The mesh connection failed: session abababab is not reachable. Try again in a minute; `.mesh people list` shows when that session was last seen. A status request is answered live or not at all; nothing queues it for later."
        );
        let malformed = StatusError::Malformed("`v` is 0".into()).to_string();
        assert!(malformed.contains("status card"), "{malformed}");
        assert_eq!(
            malformed,
            "That session's status card could not be read: `v` is 0. Try again; if it repeats, that session may run a different Coyote"
        );
    }

    /// What a status request shows and logs for a peer that refused it and for one that
    /// stayed silent, word for word; the log line names the peer by its short hash alone.
    #[test]
    fn a_refused_and_a_silent_status_request_show_and_log_their_sentences_word_for_word() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let refused = StatusError::Declined(PeerDecline::refused(
            &destination,
            Some("Ann / laptop"),
            own.clone(),
        ));
        let silent = StatusError::Declined(
            PeerDecline::silent(&destination, own.clone()).named(Some("Ann / laptop")),
        );

        assert_eq!(
            refused.to_string(),
            format!(
                "\"Ann / laptop\" (abababab) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.) A status request is answered live or not at all; nothing queues it for later."
            )
        );
        assert_eq!(
            refused.log_text(),
            format!(
                "abababab refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.) A status request is answered live or not at all; nothing queues it for later."
            )
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"Ann / laptop\" (abababab): most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). A status request is answered live or not at all; nothing queues it for later."
            )
        );
        assert_eq!(
            silent.log_text(),
            format!(
                "no answer from abababab: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). A status request is answered live or not at all; nothing queues it for later."
            )
        );
    }

    /// A peer's `NoAccess` is live-only too, so its text carries the same tail as a
    /// transport failure after the sentence that names which side has not trusted whom.
    #[test]
    fn status_error_from_a_peer_that_has_not_trusted_this_instance_is_live_only_too() {
        let text = StatusError::Declined(PeerDecline::refused(
            &"b".repeat(32),
            Some("Bea"),
            "a".repeat(32),
        ))
        .to_string();
        assert!(
            text.starts_with(&format!(
                "\"Bea\" (bbbbbbbb) refused the request: it has not trusted this session ({}). ",
                "a".repeat(32)
            )),
            "{text}"
        );
        assert!(text.ends_with(". (You do trust them.) A status request is answered live or not at all; nothing queues it for later."), "{text}");
        assert!(!text.contains("0xf1"), "{text}");
    }

    /// `.mesh status <dest>` surfaces `StatusError` through `?`, so
    /// the five causes (transport, the peer's refusal, not served, unsupported card
    /// version, malformed) must read as five DISTINCT texts, each naming its own cause
    /// and remedy; the two live-only causes are the transport's and the peer's.
    #[test]
    fn status_error_texts_are_distinct_per_cause() {
        let transport = StatusError::Transport(RequestError::NotRunning).to_string();
        let refused =
            StatusError::Declined(PeerDecline::refused(&"b".repeat(32), None, "a".repeat(32)))
                .to_string();
        let not_served = StatusError::NotServed(DispatchError::NoProvider {
            path: STATUS_PATH.to_string(),
        })
        .to_string();
        let unsupported = StatusError::UnsupportedVersion {
            found: 9,
            supported: 1,
        }
        .to_string();
        let malformed = StatusError::Malformed("`v` is 0".into()).to_string();

        let texts = [&transport, &refused, &not_served, &unsupported, &malformed];
        for (i, a) in texts.iter().enumerate() {
            for b in texts.iter().skip(i + 1) {
                assert_ne!(a, b);
            }
        }
        assert!(
            transport.contains("live or not at all"),
            "transport is live-only: {transport}"
        );
        assert!(
            refused.contains("live or not at all") && refused.contains(".mesh access trust"),
            "the peer's refusal is live-only and names the remedy: {refused}"
        );
        assert!(
            !not_served.contains("live or not at all")
                && !unsupported.contains("live or not at all")
                && !malformed.contains("live or not at all"),
            "only the two live-only causes talk about live delivery"
        );
        assert!(not_served.contains(STATUS_PATH), "{not_served}");
        assert!(
            unsupported.contains("version 9") && unsupported.contains("version 1"),
            "both versions are named: {unsupported}"
        );
        assert!(
            unsupported.to_lowercase().contains("upgrade"),
            "the remedy is named: {unsupported}"
        );
        assert!(malformed.contains("`v` is 0"), "{malformed}");
        assert!(malformed.contains("could not be read"), "{malformed}");
        assert!(
            !malformed.contains("version 9") && !not_served.contains("version 9"),
            "no cause borrows another's detail"
        );
    }
}
