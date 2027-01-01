use super::paths;
use crate::mesh::LocalEndpoint;
use crate::mesh::card::{ABOUT_MAX_CHARS, NAME_MAX_CHARS};
use crate::mesh::mesh_cache_dir;
use crate::mesh::message::PEER_REQUEST_TIMEOUT;
use crate::mesh::request::DEFAULT_LINK_TIMEOUT;
use crate::mesh::work::constants::{
    SECS_PER_DAY, WORK_ARTIFACT_GRANT_TTL_SECS, WORK_ARTIFACT_GRANT_USES,
    WORK_MAX_COST_PER_WINDOW_DEFAULT, WORK_MAX_QUEUED_PER_IDENTITY_DEFAULT,
    WORK_MAX_TOKENS_PER_WINDOW_DEFAULT, WORK_QUEUE_MAX, WORK_RUN_TIMEOUT_DEFAULT_SECS,
    WORK_SESSION_TTL_SECS,
};
use anyhow::{Result, bail};
use indexmap::IndexMap;
use rns_transport::hash::AddressHash;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_KNOCK_RETENTION_HOURS: u64 = 24;
pub const DEFAULT_PEER_MAX_CONCURRENT: u32 = 1;
pub const DEFAULT_PEER_MAX_MESSAGES_PER_HOUR: u32 = 60;
pub const DEFAULT_PEER_MAX_TOKENS_PER_HOUR: u64 = 100_000;
pub const DEFAULT_PEER_MAX_COST_USD_PER_HOUR: f64 = 0.0;
pub const DEFAULT_PROPAGATION_SYNC_INTERVAL_SECS: u64 = 300;
/// One year: the longest automatic sync interval `validate` accepts.
pub const MAX_PROPAGATION_SYNC_INTERVAL_SECS: u64 = 31_536_000;
/// The longest request or link timer `validate` accepts; `Instant` cannot hold a deadline
/// anywhere near `u64::MAX` seconds away.
pub const MAX_TIMEOUT_SECS: u64 = MAX_PROPAGATION_SYNC_INTERVAL_SECS;
pub const DEFAULT_INLINE_MAX_BYTES: u64 = 64 * 1024;
/// Inline file bytes one message may carry in total; `inline_max_bytes` cannot exceed it.
pub const MAX_INLINE_FILE_TOTAL: u64 = 96 * 1024;
pub const DEFAULT_FETCH_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Largest file a fetch may serve; `max_bytes` cannot exceed it.
pub const MAX_FETCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_ARTIFACT_LEND_DAYS: u32 = 30;
/// One year: the longest a lent artifact may stay readable.
pub const MAX_ARTIFACT_LEND_DAYS: u32 = 365;
pub const DEFAULT_ENVOY_MEMORY_MAX_SESSIONS: u64 = 256;
pub const DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY: u64 = 16;
pub const DEFAULT_ENVOY_MEMORY_MAX_TURNS: u64 = 40;
pub const DEFAULT_ENVOY_MEMORY_MAX_BYTES: u64 = 65536;
pub const DEFAULT_ENVOY_MEMORY_TTL_HOURS: u64 = 168;
pub const DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY: u32 = WORK_MAX_QUEUED_PER_IDENTITY_DEFAULT as u32;
pub const DEFAULT_WORKER_QUEUE_MAX: u32 = WORK_QUEUE_MAX as u32;
pub const DEFAULT_WORKER_MAX_TOKENS_PER_DAY: u64 = WORK_MAX_TOKENS_PER_WINDOW_DEFAULT;
pub const DEFAULT_WORKER_MAX_COST_USD_PER_DAY: f64 = WORK_MAX_COST_PER_WINDOW_DEFAULT;
pub const DEFAULT_WORKER_RUN_TIMEOUT_SECS: u64 = WORK_RUN_TIMEOUT_DEFAULT_SECS;
pub const DEFAULT_WORKER_ARTIFACT_RETENTION_DAYS: u64 = WORK_ARTIFACT_GRANT_TTL_SECS / SECS_PER_DAY;
pub const DEFAULT_WORKER_ARTIFACT_GRANT_USES: u32 = WORK_ARTIFACT_GRANT_USES as u32;
pub const DEFAULT_WORKER_SESSION_TTL_DAYS: u64 = WORK_SESSION_TTL_SECS / SECS_PER_DAY;
pub const WORKER_PROFILES_MAX: usize = 16;
pub const WORKER_PROFILE_NAME_MAX_CHARS: usize = 32;
pub const WORKER_PROFILE_PARAMS_MAX: usize = 8;
pub const WORKER_PARAM_NAME_MAX_CHARS: usize = 32;
pub const WORKER_PARAM_VALUES_MAX: usize = 8;
pub const WORKER_PARAM_VALUE_MAX_CHARS: usize = 32;
/// Param names a profile may not declare.
pub const WORKER_RESERVED_PARAM_NAMES: [&str; 2] = ["prompt", "work_dir"];
pub const DEFAULT_STEERING_MAX_PER_HOUR: u32 = 6;
/// The loopback TCP port rnsd's shared instance listens on where there are no abstract
/// sockets and `mesh.rnsd.port` is unset.
pub const DEFAULT_LOCAL_RNSD_PORT: u16 = 37428;
/// The rnsd instance the node joins when `mesh.rnsd.instance` is unset.
pub const DEFAULT_LOCAL_RNSD_INSTANCE: &str = "default";
/// The refusal for a blank `mesh.rnsd.instance`.
pub(crate) const LOCAL_EMPTY_INSTANCE: &str =
    "mesh.rnsd.instance is blank; name the mesh service instance or leave it unset for the default";
/// The refusal for `mesh.rnsd.port: 0`.
pub(crate) const RNSD_PORT_ZERO: &str = "mesh.rnsd.port 0 is out of range; use 1-65535";
/// Width of the label column in the `mesh:` section of `.info`: the longest key,
/// `envoy_memory.prune_unused_after_days`, and the two spaces after it, so every value
/// starts in one column.
const MESH_INFO_LABEL_WIDTH: usize = 38;

/// A macro rather than only a const because `concat!` takes literals, and the digest
/// prompt must stay a `const &str`.
macro_rules! omit_other_sessions_rule {
    () => {
        "Omit messages from other sessions, steer proposals, answers or replies given to other sessions, and steering grants or steering state, including anything proposed to this session that it has not adopted (dismissed, declined or unanswered), which is never presented as this session's own open question or undecided item."
    };
}

/// The omission rule the digest prompt and the `mesh__envoy_note` description share.
pub(crate) const OMIT_OTHER_SESSIONS_RULE: &str = omit_other_sessions_rule!();

pub(crate) const MESH_DIGEST_PROMPT: &str = concat!(
    r#"The session above may be shared with a trusted collaborator's Coyote instance. Write a digest of it that lets that collaborator understand what is happening here without reading the transcript.

Cover, when present:
- What is being worked on and its current state.
- Decisions made and the reasons behind them.
- Names and interfaces that were chosen: types, functions, commands, config keys, endpoints, file paths.
- Open questions and anything a collaborator is likely to ask about.

Omit secrets, credentials, tokens, API keys, file contents, and anything the user marked private or asked not to share. Refer to files by path only. "#,
    omit_other_sessions_rule!(),
    r#"

Be dense and factual; prefer bullet points; no preamble or commentary before or after the digest. Keep it under roughly 200 words."#
);

/// The `mesh:` block of config.yaml: how this Coyote joins and behaves on the Coyote Mesh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshConfig {
    pub enabled: bool,
    pub announce: bool,
    pub display_name: Option<String>,
    /// One human-written line on what this node's envoy can help with; carried on the
    /// status card to trusted peers, never in the announce.
    pub about: Option<String>,
    /// Whether the status card carries the name of the session serving it, to trusted
    /// peers only; never in an announce, a knock or a message, and never logged. On by
    /// default in Coyote, a deliberate departure from the SCOPE spec, whose default is
    /// off: a session name is often a project or customer codename, so turn it off where
    /// that matters.
    pub share_session_name: bool,
    /// The name you prefer to be called, carried on the status card to trusted peers
    /// only; never derived from `display_name`, never in an announce, a knock or a
    /// message, and never logged. Unset, the card carries no `person_name`.
    pub person_name: Option<String>,
    pub rnsd: MeshRnsd,
    pub brief: MeshBrief,
    pub digest_prompt: Option<String>,
    pub brief_model: Option<String>,
    pub envoy_model: Option<String>,
    /// Seconds the envoy holds a peer's question open for the human before handing it
    /// off; 0 = hand off at once, the question stays open for `.mesh answer`.
    pub envoy_escalation_timeout: u64,
    pub knock_retention_hours: u64,
    /// Whether a name-hash collision refuses an identity trusted for all destinations.
    /// Off, the collision rung is judged after identity allow and such an identity is
    /// served with a warning to the human. On, it is judged before and the identity is
    /// refused with an error until the human trusts its new destination, whether the
    /// instance is recorded under another identity or only heard in the peer table under
    /// one trusted for all destinations; a refusal from the peer table is remembered for
    /// the node's lifetime, the instance's first-heard holder never refused. A destination
    /// allow admits in either mode. The rung judges what the node serves (requests, knocks,
    /// stored messages and stored access requests); what it sends or broadcasts is
    /// unchanged.
    pub collision_protection: bool,
    /// Envoy runs one sending identity may have queued or running at once; 0 = unlimited.
    /// On a live link a message that would start a run while the sender already has that
    /// many is refused before it is acknowledged with the bare throttled code, which names
    /// no reason, and is not filed; by store-and-forward it is filed in the inbox for the
    /// human without an envoy run and the peer gets one typed reply per identity, per
    /// reason, per hour. The other peer ceilings refuse the same way.
    pub peer_max_concurrent: u32,
    /// Messages accepted from one sending identity per hour; 0 = unlimited. Windows are
    /// fixed hours kept in memory, so a restart opens a fresh window. Further messages are
    /// refused as for `peer_max_concurrent`, plus one folded REPL line per identity, per
    /// reason, per hour, the folded count reported the next time that peer is heard from
    /// after the hour rolls over.
    pub peer_max_messages_per_hour: u32,
    /// Model tokens one sending identity may cost per hour; 0 = unlimited. Counted after
    /// each envoy run, so the runs in flight may overshoot the ceiling by at most
    /// `peer_max_concurrent` runs. A message that would start a run after the hour's
    /// ceiling is spent is refused as for `peer_max_concurrent`; one acknowledged before
    /// the ceiling was reached and refused when its turn comes is filed in the inbox and
    /// answered with the typed `budget_exhausted` reply.
    pub peer_max_tokens_per_hour: u64,
    /// USD one sending identity may cost per hour, counted and refused like the token
    /// ceiling; 0 = no cost ceiling. Enforced only when the envoy model's prices are known.
    pub peer_max_cost_usd_per_hour: f64,
    /// Seconds to wait for a peer's answer on `/message`, `/knock`, `/list`, `/access`
    /// and `/status`; unset keeps each path's built-in deadline (15 s, 30 s for
    /// `/status`). Set, it raises a path's deadline to this and never lowers one, so a
    /// value under the shortest built-in deadline is out of range. `/fetch` keeps its
    /// own 120 s.
    pub request_timeout_secs: Option<u64>,
    /// Seconds to wait for the link to open and identify before a request on the same
    /// five paths; unset keeps the built-in 10 s. Set, it raises the deadline and never
    /// lowers it, so a value under 10 is out of range.
    pub link_timeout_secs: Option<u64>,
    /// Seconds between automatic fetches of the messages a propagation node holds for
    /// this node, the first running once a propagation node is heard after the node
    /// joins; 0 = fetch only on `.mesh sync`; off while `announce` is false, since a
    /// fetch identifies this node to the propagation node.
    /// Sideband's `lxmf_sync_interval` defaults to 43200 s with periodic sync off and
    /// NomadNet's to 21600 s; neither fits an interactive REPL, so 300 s is used.
    pub propagation_sync_interval_secs: u64,
    /// Destination hashes of propagation nodes this node asks the mesh for by path request
    /// at join, and every 30 s while one is not filed, so it need not wait
    /// for their next announce: a team relay that is also a propagation node, or a first
    /// run before the node's hourly announce. These are pinned: never evicted from the
    /// node table and not counted against its cap of 32 other nodes, and while one is
    /// filed the only nodes posted to and fetched from.
    /// Read in lower case.
    pub propagation_nodes: Vec<String>,
    pub fetch: MeshFetch,
    pub artifacts: MeshArtifacts,
    pub envoy_memory: EnvoyMemoryConfig,
    /// Worker mode: the profiles this machine's worker runs as tasks for users granted work.
    pub worker: WorkerConfig,
    /// Whether and how often trusted peers may steer this node's sessions.
    pub steering: SteeringConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshFetch {
    /// Largest file a peer may attach inline to a message; the receiver drops larger ones.
    pub inline_max_bytes: u64,
    /// Largest file this node serves to a peer that fetches it; a larger one is refused.
    pub max_bytes: u64,
    /// Where fetched files are staged, under `<inbox_dir>/<instance id>`; unset stages them
    /// under the cache dir.
    pub inbox_dir: Option<PathBuf>,
}

impl Default for MeshFetch {
    fn default() -> Self {
        Self {
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
            max_bytes: DEFAULT_FETCH_MAX_BYTES,
            inbox_dir: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshArtifacts {
    /// Lets every trusted peer list and fetch the artifacts marked published.
    pub share: bool,
    /// How long an artifact lent to one peer stays readable by it.
    pub lend_days: u32,
}

impl Default for MeshArtifacts {
    fn default() -> Self {
        Self {
            share: false,
            lend_days: DEFAULT_ARTIFACT_LEND_DAYS,
        }
    }
}

/// The local rnsd shared instance the node joins, its only way onto the mesh.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshRnsd {
    /// The rnsd instance name; unset joins `default`.
    pub instance: Option<String>,
    /// The shared instance's loopback TCP port. Set, the node dials TCP on every
    /// platform; unset, it dials the instance's abstract socket where there are abstract
    /// sockets and `DEFAULT_LOCAL_RNSD_PORT` elsewhere.
    pub port: Option<u16>,
}

impl MeshRnsd {
    pub fn instance(&self) -> &str {
        self.instance
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_LOCAL_RNSD_INSTANCE)
    }

    pub fn endpoint(&self) -> LocalEndpoint {
        LocalEndpoint::of(self.port, Some(self.instance()))
    }
}

/// What the envoy remembers of a trusted peer's thread between messages: the peer's turns
/// and the envoy's answers, keyed by the proved sender identity, the proved sending
/// destination and the thread, never the owner's own transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvoyMemoryConfig {
    /// On by default. `false` keeps no context across runs and creates no store
    /// directory; messages are still filed in the inbox either way.
    pub enabled: bool,
    /// Most threads remembered across all peers; past it the least recently used go.
    pub max_sessions: u64,
    /// Most threads remembered for one peer identity; past it that identity's least
    /// recently used go, other identities' threads untouched.
    pub max_per_identity: u64,
    /// Most turns kept per thread; past it the oldest exchange goes, cut at the next
    /// turn the peer spoke so a reply is never kept without what it answered.
    pub max_turns: u64,
    /// Most bytes of turn text kept per thread, cut the same way as `max_turns`. Kept
    /// turns that do not fit the envoy model's context are left out of the run, oldest
    /// first, and stay remembered.
    pub max_bytes: u64,
    /// Hours a thread is remembered after its last written exchange.
    pub ttl_hours: u64,
    /// Days a whole store may go without its envoy loading or saving a thread before
    /// any joined session deletes it, whether or not memory is enabled. `None` leaves
    /// each session pruning only its own store.
    pub prune_unused_after_days: Option<u64>,
}

impl Default for EnvoyMemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_sessions: DEFAULT_ENVOY_MEMORY_MAX_SESSIONS,
            max_per_identity: DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY,
            max_turns: DEFAULT_ENVOY_MEMORY_MAX_TURNS,
            max_bytes: DEFAULT_ENVOY_MEMORY_MAX_BYTES,
            ttl_hours: DEFAULT_ENVOY_MEMORY_TTL_HOURS,
            prune_unused_after_days: None,
        }
    }
}

/// The `mesh.worker:` block: whether this machine's worker runs tasks for other users,
/// and the profiles those tasks name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerConfig {
    /// Whether `--worker` may start; it refuses to while this is false.
    pub enabled: bool,
    /// Where task sessions and artifacts live; unset puts them under the mesh cache dir.
    pub work_root: Option<PathBuf>,
    /// The profile a task naming none runs; unset refuses such a task.
    pub default_profile: Option<String>,
    /// Tasks one requester user may have queued; 0 = unlimited.
    pub max_queued_per_identity: u32,
    /// Tasks queued across all requesters; 0 = unlimited.
    pub queue_max: u32,
    /// Model tokens one requester user may cost per day; 0 = unlimited.
    pub max_tokens_per_day: u64,
    /// USD one requester user may cost per day; 0 = unlimited.
    pub max_cost_usd_per_day: f64,
    /// Seconds a task's run may take before it is stopped; 0 = unlimited.
    pub run_timeout_secs: u64,
    /// Days a finished task's artifacts stay fetchable.
    pub artifact_retention_days: u64,
    /// Fetches each grant made for a task's artifacts allows; at least 1.
    pub artifact_grant_uses: u32,
    /// Days a task session is kept after its last task.
    pub session_ttl_days: u64,
    /// The profiles a task may name, each name used once.
    pub profiles: Vec<ProfileConfig>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            work_root: None,
            default_profile: None,
            max_queued_per_identity: DEFAULT_WORKER_MAX_QUEUED_PER_IDENTITY,
            queue_max: DEFAULT_WORKER_QUEUE_MAX,
            max_tokens_per_day: DEFAULT_WORKER_MAX_TOKENS_PER_DAY,
            max_cost_usd_per_day: DEFAULT_WORKER_MAX_COST_USD_PER_DAY,
            run_timeout_secs: DEFAULT_WORKER_RUN_TIMEOUT_SECS,
            artifact_retention_days: DEFAULT_WORKER_ARTIFACT_RETENTION_DAYS,
            artifact_grant_uses: DEFAULT_WORKER_ARTIFACT_GRANT_USES,
            session_ttl_days: DEFAULT_WORKER_SESSION_TTL_DAYS,
            profiles: Vec::new(),
        }
    }
}

/// One kind of task the worker runs: a macro and the params a requester may fill in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// What a task names to run this profile, 1 to 32 characters.
    pub name: String,
    /// The macro lines the task runs, in order.
    #[serde(rename = "macro")]
    pub macro_lines: Vec<String>,
    /// The params a requester may pass, keyed by name.
    #[serde(default)]
    pub params: IndexMap<String, ParamConfig>,
    /// Seconds this profile's run may take; unset uses the worker's `run_timeout_secs`.
    pub run_timeout_secs: Option<u64>,
    /// Globs, relative to the session dir, naming the files returned as artifacts.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Whether a run interrupted by a worker restart is run again rather than failed.
    #[serde(default)]
    pub restartable: bool,
}

/// A value a requester passes to a profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamConfig {
    /// What kind of value the param takes: `str`, `uint` or `bool`.
    #[serde(rename = "type")]
    pub kind: ParamType,
    /// Whether a task must pass this param.
    #[serde(default)]
    pub required: bool,
    /// Longest value accepted, in Unicode scalar values; `str` only.
    pub max_chars: Option<u64>,
    /// The complete set of values accepted; `str` only.
    pub values: Option<Vec<String>>,
    /// A regex the value must match; `str` only.
    pub pattern: Option<String>,
    /// Whether the value is a path confined to the requester's work area; `str` only.
    #[serde(default)]
    pub path: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    Str,
    Uint,
    Bool,
}

impl fmt::Display for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Str => "str",
            Self::Uint => "uint",
            Self::Bool => "bool",
        })
    }
}

/// A `mesh.worker` setting out of bounds, naming the profile and param it sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerConfigError {
    TooManyProfiles {
        count: usize,
    },
    DuplicateProfileName {
        name: String,
    },
    ProfileNameLength {
        name: String,
        chars: usize,
    },
    EmptyMacro {
        profile: String,
    },
    TooManyParams {
        profile: String,
        count: usize,
    },
    ParamNameLength {
        profile: String,
        param: String,
        chars: usize,
    },
    ReservedParamName {
        profile: String,
        param: String,
    },
    EmptyValues {
        profile: String,
        param: String,
    },
    TooManyValues {
        profile: String,
        param: String,
        count: usize,
    },
    ValueLength {
        profile: String,
        param: String,
        value: String,
        chars: usize,
    },
    /// A key only a `str` param takes, set on a param of another type.
    StrOnlyKey {
        profile: String,
        param: String,
        key: &'static str,
        kind: ParamType,
    },
    /// The cost rendered as text, since a raw `f64` would cost the enum its `Eq`.
    MaxCostOutOfRange {
        cost: String,
    },
    ArtifactGrantUsesZero,
    WorkRootNotAbsolute {
        path: PathBuf,
    },
}

impl fmt::Display for WorkerConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyProfiles { count } => write!(
                f,
                "mesh.worker.profiles is {count} entries, which is over the cap; use {WORKER_PROFILES_MAX} or fewer"
            ),
            Self::DuplicateProfileName { name } => write!(
                f,
                "mesh.worker.profiles[{name}].name is used by more than one profile; use a distinct name for each"
            ),
            Self::ProfileNameLength { name, chars } => write!(
                f,
                "mesh.worker.profiles[{name}].name is {chars} characters, which is out of range; use 1 to {WORKER_PROFILE_NAME_MAX_CHARS}"
            ),
            Self::EmptyMacro { profile } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro is empty; use at least one line"
            ),
            Self::TooManyParams { profile, count } => write!(
                f,
                "mesh.worker.profiles[{profile}].params is {count} entries, which is over the cap; use {WORKER_PROFILE_PARAMS_MAX} or fewer"
            ),
            Self::ParamNameLength {
                profile,
                param,
                chars,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}] has a name of {chars} characters, which is out of range; use 1 to {WORKER_PARAM_NAME_MAX_CHARS}"
            ),
            Self::ReservedParamName { profile, param } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}] is a reserved name; use a name other than {}",
                WORKER_RESERVED_PARAM_NAMES.join(" or ")
            ),
            Self::EmptyValues { profile, param } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].values is empty; use 1 to {WORKER_PARAM_VALUES_MAX} entries, or drop values to accept any string"
            ),
            Self::TooManyValues {
                profile,
                param,
                count,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].values is {count} entries, which is over the cap; use {WORKER_PARAM_VALUES_MAX} or fewer"
            ),
            Self::ValueLength {
                profile,
                param,
                value,
                chars,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].values entry '{value}' is {chars} characters, which is out of range; use 1 to {WORKER_PARAM_VALUE_MAX_CHARS}"
            ),
            Self::StrOnlyKey {
                profile,
                param,
                key,
                kind,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].{key} is set on a {kind} param; use type: str, or drop {key}"
            ),
            Self::MaxCostOutOfRange { cost } => write!(
                f,
                "mesh.worker.max_cost_usd_per_day is {cost}, which is out of range; use 0 (no ceiling) or a positive amount"
            ),
            Self::ArtifactGrantUsesZero => f.write_str(
                "mesh.worker.artifact_grant_uses is 0, which is out of range; use 1 or more",
            ),
            Self::WorkRootNotAbsolute { path } => write!(
                f,
                "mesh.worker.work_root is '{}', which is not absolute; use an absolute path",
                path.display()
            ),
        }
    }
}

impl Error for WorkerConfigError {}

impl WorkerConfig {
    /// `work_root` as configured, or `work` under the mesh dir of `cache_dir` when unset.
    pub fn work_root_in(&self, cache_dir: &Path) -> PathBuf {
        self.work_root
            .clone()
            .unwrap_or_else(|| mesh_cache_dir(cache_dir).join("work"))
    }

    /// Checks types and bounds only; macro steps and `pattern` regexes are compiled later.
    pub fn validate(&self) -> Result<(), WorkerConfigError> {
        let cost = self.max_cost_usd_per_day;
        if !cost.is_finite() || cost < 0.0 {
            return Err(WorkerConfigError::MaxCostOutOfRange {
                cost: cost.to_string(),
            });
        }
        if self.artifact_grant_uses == 0 {
            return Err(WorkerConfigError::ArtifactGrantUsesZero);
        }
        if let Some(path) = &self.work_root
            && !path.is_absolute()
        {
            return Err(WorkerConfigError::WorkRootNotAbsolute { path: path.clone() });
        }
        let count = self.profiles.len();
        if count > WORKER_PROFILES_MAX {
            return Err(WorkerConfigError::TooManyProfiles { count });
        }
        let mut seen = HashSet::new();
        for profile in &self.profiles {
            let name = &profile.name;
            let chars = name.chars().count();
            if !(1..=WORKER_PROFILE_NAME_MAX_CHARS).contains(&chars) {
                return Err(WorkerConfigError::ProfileNameLength {
                    name: name.clone(),
                    chars,
                });
            }
            if !seen.insert(name.as_str()) {
                return Err(WorkerConfigError::DuplicateProfileName { name: name.clone() });
            }
            if profile.macro_lines.is_empty() {
                return Err(WorkerConfigError::EmptyMacro {
                    profile: name.clone(),
                });
            }
            let count = profile.params.len();
            if count > WORKER_PROFILE_PARAMS_MAX {
                return Err(WorkerConfigError::TooManyParams {
                    profile: name.clone(),
                    count,
                });
            }
            for (param_name, param) in &profile.params {
                param.validate(name, param_name)?;
            }
        }
        Ok(())
    }
}

impl ParamConfig {
    fn validate(&self, profile: &str, name: &str) -> Result<(), WorkerConfigError> {
        let at = || (profile.to_string(), name.to_string());
        let chars = name.chars().count();
        if !(1..=WORKER_PARAM_NAME_MAX_CHARS).contains(&chars) {
            let (profile, param) = at();
            return Err(WorkerConfigError::ParamNameLength {
                profile,
                param,
                chars,
            });
        }
        if WORKER_RESERVED_PARAM_NAMES.contains(&name) {
            let (profile, param) = at();
            return Err(WorkerConfigError::ReservedParamName { profile, param });
        }
        if self.kind != ParamType::Str {
            for (key, set) in [
                ("max_chars", self.max_chars.is_some()),
                ("values", self.values.is_some()),
                ("pattern", self.pattern.is_some()),
                ("path", self.path),
            ] {
                if set {
                    let (profile, param) = at();
                    return Err(WorkerConfigError::StrOnlyKey {
                        profile,
                        param,
                        key,
                        kind: self.kind,
                    });
                }
            }
        }
        if let Some(values) = &self.values {
            let count = values.len();
            if count == 0 {
                let (profile, param) = at();
                return Err(WorkerConfigError::EmptyValues { profile, param });
            }
            if count > WORKER_PARAM_VALUES_MAX {
                let (profile, param) = at();
                return Err(WorkerConfigError::TooManyValues {
                    profile,
                    param,
                    count,
                });
            }
            for value in values {
                let chars = value.chars().count();
                if !(1..=WORKER_PARAM_VALUE_MAX_CHARS).contains(&chars) {
                    let (profile, param) = at();
                    return Err(WorkerConfigError::ValueLength {
                        profile,
                        param,
                        value: value.clone(),
                        chars,
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SteeringConfig {
    /// The node opt-in for peers steering this node's sessions; only the config file
    /// changes it, no command or tool flips it.
    pub enabled: bool,
    /// Steers accepted from one sending identity per hour; 0 = unlimited.
    pub max_per_hour: u32,
    /// Whether a steer may start a turn on its own in a session that has no setting
    /// of its own; a session's own setting always wins.
    pub autonomous_turns: bool,
}

impl Default for SteeringConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_per_hour: DEFAULT_STEERING_MAX_PER_HOUR,
            autonomous_turns: false,
        }
    }
}

impl MeshFetch {
    /// `inbox_dir` as configured, or its sandboxed-home translation when the configured
    /// directory does not exist and the translation does. Repeatable, and logs at debug
    /// only, so callers may resolve as often as they like; the node announces the
    /// translation once, when it starts.
    pub fn inbox_dir(&self) -> Option<PathBuf> {
        self.inbox_dir_with(paths::translate_sandboxed_home_dir)
    }

    /// `inbox_dir` with `translate` standing in for the sandboxed-home translation, so a
    /// node start can be exercised against a translation of the caller's choosing.
    pub(crate) fn inbox_dir_with(
        &self,
        translate: impl Fn(&Path) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        self.inbox_dir
            .as_deref()
            .map(|configured| resolve_inbox_dir(configured, translate))
    }
}

fn resolve_inbox_dir(configured: &Path, translate: impl Fn(&Path) -> Option<PathBuf>) -> PathBuf {
    if configured.exists() {
        return configured.to_path_buf();
    }
    if let Some(translated) = translate(configured)
        && translated.exists()
    {
        debug!(
            "mesh.fetch.inbox_dir '{}' not found; resolved to sandboxed path '{}'",
            configured.display(),
            translated.display()
        );
        return translated;
    }
    configured.to_path_buf()
}

/// `interval_secs` of 0, or a node that does not announce, turns the automatic
/// propagation sync off: a fetch identifies this node to the propagation node, which an
/// `announce: false` operator chose not to have happen on its own.
pub(crate) fn propagation_sync_every(interval_secs: u64, announce: bool) -> Option<Duration> {
    (announce && interval_secs > 0).then(|| Duration::from_secs(interval_secs))
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            announce: true,
            display_name: None,
            about: None,
            share_session_name: true,
            person_name: None,
            rnsd: MeshRnsd::default(),
            brief: MeshBrief::default(),
            digest_prompt: None,
            brief_model: None,
            envoy_model: None,
            envoy_escalation_timeout: 0,
            knock_retention_hours: DEFAULT_KNOCK_RETENTION_HOURS,
            collision_protection: false,
            peer_max_concurrent: DEFAULT_PEER_MAX_CONCURRENT,
            peer_max_messages_per_hour: DEFAULT_PEER_MAX_MESSAGES_PER_HOUR,
            peer_max_tokens_per_hour: DEFAULT_PEER_MAX_TOKENS_PER_HOUR,
            peer_max_cost_usd_per_hour: DEFAULT_PEER_MAX_COST_USD_PER_HOUR,
            request_timeout_secs: None,
            link_timeout_secs: None,
            propagation_sync_interval_secs: DEFAULT_PROPAGATION_SYNC_INTERVAL_SECS,
            propagation_nodes: Vec::new(),
            fetch: MeshFetch::default(),
            artifacts: MeshArtifacts::default(),
            envoy_memory: EnvoyMemoryConfig::default(),
            worker: WorkerConfig::default(),
            steering: SteeringConfig::default(),
        }
    }
}

impl MeshConfig {
    /// How often the automatic propagation sync runs, `None` while it is off.
    pub(crate) fn propagation_sync_every(&self) -> Option<Duration> {
        propagation_sync_every(self.propagation_sync_interval_secs, self.announce)
    }

    /// `propagation_nodes` in lower case, as the propagation node table keys them, each
    /// once in the order first listed: the same hash in two cases is one node, which
    /// a sync must not ask twice.
    pub(crate) fn propagation_node_hashes(&self) -> Vec<String> {
        let mut hashes: Vec<String> = Vec::with_capacity(self.propagation_nodes.len());
        for hash in self
            .propagation_nodes
            .iter()
            .map(|hash| hash.to_ascii_lowercase())
        {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
        hashes
    }

    /// `propagation_node_hashes` as addresses, in the same order. An entry that is not a
    /// hash is skipped: validation refuses such a config before a node reads this.
    pub(crate) fn propagation_node_addresses(&self) -> Vec<AddressHash> {
        self.propagation_node_hashes()
            .iter()
            .filter_map(|hash| AddressHash::new_from_hex_string(hash).ok())
            .collect()
    }

    /// Blank counts as unset and yields the built-in prompt.
    pub fn digest_prompt(&self) -> &str {
        self.digest_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .unwrap_or(MESH_DIGEST_PROMPT)
    }

    pub fn validate(&self, function_calling_support: bool) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !function_calling_support {
            bail!(
                "mesh.enabled is true but function_calling_support is false: the mesh sends and receives messages through tools, so it needs function calling. Set function_calling_support: true in config.yaml, or run .set function_calling_support true in the REPL. Function calling can only be enabled when at least one tool is installed, so install tools first if you have none."
            );
        }
        if self.rnsd.port == Some(0) {
            bail!(RNSD_PORT_ZERO);
        }
        if self
            .rnsd
            .instance
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            bail!(LOCAL_EMPTY_INSTANCE);
        }
        if let Some(about) = &self.about {
            let n = about.chars().count();
            if n > ABOUT_MAX_CHARS {
                bail!(
                    "mesh.about is {n} characters, which is over the cap; use {ABOUT_MAX_CHARS} or fewer"
                );
            }
        }
        if let Some(person_name) = &self.person_name {
            let n = person_name.chars().count();
            if n > NAME_MAX_CHARS {
                bail!(
                    "mesh.person_name is {n} characters, which is over the cap; use {NAME_MAX_CHARS} or fewer"
                );
            }
        }
        if self.knock_retention_hours == 0 {
            bail!("mesh.knock_retention_hours is 0, which is out of range; use 1 or more");
        }
        let cost = self.peer_max_cost_usd_per_hour;
        if !cost.is_finite() || cost < 0.0 {
            bail!(
                "mesh.peer_max_cost_usd_per_hour is {cost}, which is out of range; use 0 (no ceiling) or a positive amount"
            );
        }
        for (name, value, floor) in [
            (
                "request_timeout_secs",
                self.request_timeout_secs,
                PEER_REQUEST_TIMEOUT,
            ),
            (
                "link_timeout_secs",
                self.link_timeout_secs,
                DEFAULT_LINK_TIMEOUT,
            ),
        ] {
            let floor = floor.as_secs();
            if let Some(value) = value
                && !(floor..=MAX_TIMEOUT_SECS).contains(&value)
            {
                bail!(
                    "mesh.{name} is {value}, which is out of range; use {floor} (the shortest built-in deadline, which this key raises but never lowers) to {MAX_TIMEOUT_SECS} (one year), or null to keep each path's built-in deadline"
                );
            }
        }
        let sync = self.propagation_sync_interval_secs;
        if sync > MAX_PROPAGATION_SYNC_INTERVAL_SECS {
            bail!(
                "mesh.propagation_sync_interval_secs is {sync}, which is out of range; use 0 (manual) or up to {MAX_PROPAGATION_SYNC_INTERVAL_SECS} (one year)"
            );
        }
        for (i, hash) in self.propagation_nodes.iter().enumerate() {
            if !is_mailbox_server_address(hash) {
                bail!(
                    "mesh.propagation_nodes[{i}] is '{hash}', which is not a mailbox server address; use the 32 hex characters of the server's full address, as .mesh config show lists them"
                );
            }
        }
        let inline = self.fetch.inline_max_bytes;
        if !(1..=MAX_INLINE_FILE_TOTAL).contains(&inline) {
            bail!(
                "mesh.fetch.inline_max_bytes is {inline}, which is out of range; use 1 to {MAX_INLINE_FILE_TOTAL}"
            );
        }
        let max = self.fetch.max_bytes;
        if !(1..=MAX_FETCH_FILE_BYTES).contains(&max) {
            bail!(
                "mesh.fetch.max_bytes is {max}, which is out of range; use 1 to {MAX_FETCH_FILE_BYTES}"
            );
        }
        if let Some(dir) = &self.fetch.inbox_dir
            && !dir.is_absolute()
        {
            bail!(
                "mesh.fetch.inbox_dir is '{}', which is not absolute; use an absolute path",
                dir.display()
            );
        }
        let lend_days = self.artifacts.lend_days;
        if !(1..=MAX_ARTIFACT_LEND_DAYS).contains(&lend_days) {
            bail!(
                "mesh.artifacts.lend_days is {lend_days}, which is out of range; use 1 to {MAX_ARTIFACT_LEND_DAYS}"
            );
        }
        let memory = &self.envoy_memory;
        for (name, value) in [
            ("max_sessions", memory.max_sessions),
            ("max_per_identity", memory.max_per_identity),
            ("max_turns", memory.max_turns),
            ("max_bytes", memory.max_bytes),
            ("ttl_hours", memory.ttl_hours),
        ] {
            if value == 0 {
                bail!("mesh.envoy_memory.{name} is 0, which is out of range; use 1 or more");
            }
        }
        if memory.prune_unused_after_days == Some(0) {
            bail!(
                "mesh.envoy_memory.prune_unused_after_days is 0, which is out of range; use 1 or more, or null to keep only each session's own pruning"
            );
        }
        self.worker.validate()?;
        Ok(())
    }
}

/// The 32 hex characters, in either case, of a mailbox server's full address.
pub(crate) fn is_mailbox_server_address(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What the envoy serves to trusted peers that ask about this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MeshBrief {
    #[default]
    Auto,
    Manual,
    Off,
}

impl fmt::Display for MeshBrief {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Off => "off",
        })
    }
}

/// The `mesh:` section of `.info`, one row per setting. The digest prompt body is never printed.
pub fn render_mesh_info(mesh: &MeshConfig) -> String {
    mesh_settings_rows(mesh)
        .into_iter()
        .map(|(name, value)| {
            let width = MESH_INFO_LABEL_WIDTH.max(name.len() + 2);
            format!("  {name:<width$}{value}\n")
        })
        .collect()
}

/// Every setting of the `mesh:` section as a `(name, value)` row.
pub fn mesh_settings_rows(mesh: &MeshConfig) -> Vec<(String, String)> {
    let digest_prompt = if mesh.digest_prompt() == MESH_DIGEST_PROMPT {
        "default"
    } else {
        "custom"
    };
    let mut rows = Vec::new();
    let mut row = |name: &str, value: String| {
        rows.push((name.to_string(), value));
    };
    row("enabled", mesh.enabled.to_string());
    row("announce", mesh.announce.to_string());
    row(
        "display_name",
        super::format_option_value(&mesh.display_name),
    );
    row("about", super::format_option_value(&mesh.about));
    row("share_session_name", mesh.share_session_name.to_string());
    row("person_name", super::format_option_value(&mesh.person_name));
    row("brief", mesh.brief.to_string());
    row("digest_prompt", digest_prompt.to_string());
    row("brief_model", super::format_option_value(&mesh.brief_model));
    row("envoy_model", super::format_option_value(&mesh.envoy_model));
    row(
        "envoy_escalation_timeout",
        mesh.envoy_escalation_timeout.to_string(),
    );
    row(
        "knock_retention_hours",
        mesh.knock_retention_hours.to_string(),
    );
    row(
        "collision_protection",
        mesh.collision_protection.to_string(),
    );
    let budget = |value: u64| {
        if value == 0 {
            "0 (unlimited)".to_string()
        } else {
            value.to_string()
        }
    };
    row(
        "peer_max_concurrent",
        budget(u64::from(mesh.peer_max_concurrent)),
    );
    row(
        "peer_max_messages_per_hour",
        budget(u64::from(mesh.peer_max_messages_per_hour)),
    );
    row(
        "peer_max_tokens_per_hour",
        budget(mesh.peer_max_tokens_per_hour),
    );
    let cost = mesh.peer_max_cost_usd_per_hour;
    row(
        "peer_max_cost_usd_per_hour",
        if cost == 0.0 {
            "0 (off)".to_string()
        } else {
            cost.to_string()
        },
    );
    row(
        "request_timeout_secs",
        super::format_option_value(&mesh.request_timeout_secs),
    );
    row(
        "link_timeout_secs",
        super::format_option_value(&mesh.link_timeout_secs),
    );
    let sync = mesh.propagation_sync_interval_secs;
    row(
        "propagation_sync_interval_secs",
        if sync == 0 {
            "0 (manual)".to_string()
        } else if !mesh.announce {
            format!("{sync} (off: announce is false)")
        } else {
            sync.to_string()
        },
    );
    row(
        "fetch.inline_max_bytes",
        mesh.fetch.inline_max_bytes.to_string(),
    );
    row("fetch.max_bytes", mesh.fetch.max_bytes.to_string());
    row(
        "fetch.inbox_dir",
        super::format_option_value(&mesh.fetch.inbox_dir.as_ref().map(|dir| dir.display())),
    );
    row("rnsd.instance", mesh.rnsd.instance().to_string());
    row("rnsd.port", super::format_option_value(&mesh.rnsd.port));
    row("steering.enabled", mesh.steering.enabled.to_string());
    row(
        "steering.max_per_hour",
        budget(u64::from(mesh.steering.max_per_hour)),
    );
    row(
        "steering.autonomous_turns",
        mesh.steering.autonomous_turns.to_string(),
    );
    let memory = &mesh.envoy_memory;
    row("envoy_memory.enabled", memory.enabled.to_string());
    row("envoy_memory.max_sessions", memory.max_sessions.to_string());
    row(
        "envoy_memory.max_per_identity",
        memory.max_per_identity.to_string(),
    );
    row("envoy_memory.max_turns", memory.max_turns.to_string());
    row("envoy_memory.max_bytes", memory.max_bytes.to_string());
    row("envoy_memory.ttl_hours", memory.ttl_hours.to_string());
    row(
        "envoy_memory.prune_unused_after_days",
        super::format_option_value(&memory.prune_unused_after_days),
    );
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mesh::test_support::TempDir;
    use crate::testing::EnvVarGuard;
    use serial_test::serial;

    fn parse_error(yaml: &str) -> String {
        serde_yaml::from_str::<Config>(yaml)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn mesh_defaults_match_documented_values() {
        let mesh = MeshConfig::default();
        assert!(!mesh.enabled);
        assert!(mesh.announce);
        assert_eq!(mesh.display_name, None);
        assert_eq!(mesh.about, None);
        assert!(
            mesh.share_session_name,
            "Coyote shares the session name by default, departing on purpose from the SCOPE spec's default of off; the config template, this key's doc and the wiki say so"
        );
        assert_eq!(mesh.person_name, None);
        assert_eq!(mesh.rnsd, MeshRnsd::default());
        assert_eq!(mesh.rnsd.instance(), "default");
        assert_eq!(mesh.brief, MeshBrief::Auto);
        assert_eq!(mesh.digest_prompt, None);
        assert_eq!(mesh.brief_model, None);
        assert_eq!(mesh.envoy_model, None);
        assert_eq!(mesh.envoy_escalation_timeout, 0);
        assert_eq!(mesh.knock_retention_hours, 24);
        assert!(!mesh.collision_protection);
        assert_eq!(mesh.peer_max_concurrent, 1);
        assert_eq!(mesh.peer_max_messages_per_hour, 60);
        assert_eq!(mesh.peer_max_tokens_per_hour, 100_000);
        assert_eq!(mesh.peer_max_cost_usd_per_hour, 0.0);
        assert_eq!(mesh.propagation_sync_interval_secs, 300);
        assert_eq!(mesh.fetch.inline_max_bytes, 65_536);
        assert_eq!(mesh.fetch.max_bytes, 4_194_304);
        assert_eq!(mesh.fetch.inbox_dir, None);
        assert!(!mesh.artifacts.share);
        assert_eq!(mesh.artifacts.lend_days, 30);
        assert!(mesh.envoy_memory.enabled);
        assert_eq!(mesh.envoy_memory.max_sessions, 256);
        assert_eq!(mesh.envoy_memory.max_per_identity, 16);
        assert_eq!(mesh.envoy_memory.max_turns, 40);
        assert_eq!(mesh.envoy_memory.max_bytes, 65_536);
        assert_eq!(mesh.envoy_memory.ttl_hours, 168);
        assert!(!mesh.steering.enabled);
        assert_eq!(mesh.steering.max_per_hour, 6);
        assert!(!mesh.steering.autonomous_turns);
        assert_eq!(DEFAULT_STEERING_MAX_PER_HOUR, 6);
        assert_eq!(DEFAULT_INLINE_MAX_BYTES, 65_536);
        assert_eq!(MAX_INLINE_FILE_TOTAL, 98_304);
        assert_eq!(DEFAULT_FETCH_MAX_BYTES, 4_194_304);
        assert_eq!(MAX_FETCH_FILE_BYTES, 4_194_304);
        assert_eq!(DEFAULT_ARTIFACT_LEND_DAYS, 30);
        assert_eq!(MAX_ARTIFACT_LEND_DAYS, 365);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_SESSIONS, 256);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY, 16);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_TURNS, 40);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_BYTES, 65_536);
        assert_eq!(DEFAULT_ENVOY_MEMORY_TTL_HOURS, 168);
    }

    #[test]
    fn mesh_block_without_steering_uses_steering_defaults() {
        let cfg: Config =
            serde_yaml::from_str("model: provider:test\nmesh:\n  enabled: true\n").unwrap();
        assert!(cfg.mesh.enabled);
        assert_eq!(cfg.mesh.steering, SteeringConfig::default());
    }

    #[test]
    fn steering_block_overrides_only_the_keys_it_sets() {
        let cfg: Config = serde_yaml::from_str(
            "model: provider:test\nmesh:\n  steering:\n    autonomous_turns: true\n",
        )
        .unwrap();
        assert!(!cfg.mesh.steering.enabled);
        assert_eq!(cfg.mesh.steering.max_per_hour, 6);
        assert!(cfg.mesh.steering.autonomous_turns);
    }

    #[test]
    fn config_without_mesh_block_uses_mesh_defaults() {
        let cfg: Config = serde_yaml::from_str("model: provider:test").unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
    }

    // The config tolerates unknown keys inside `mesh`, as it does at the top level; interface
    // entries are the exception. Adding `deny_unknown_fields` is a deliberate change that
    // also updates the docs.
    #[test]
    fn mesh_block_ignores_unknown_key_within_mesh() {
        let cfg: Config = serde_yaml::from_str("mesh: {bogus: 1}\n").unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
    }

    #[test]
    fn mesh_fetch_block_ignores_unknown_key_within_fetch() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  fetch: {bogus: 1}\n").unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  fetch:\n    inline_max_bytes: 1024\n").unwrap();
        assert_eq!(cfg.mesh.fetch.inline_max_bytes, 1024);
    }

    #[test]
    fn mesh_envoy_memory_block_ignores_unknown_key_within_envoy_memory() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  envoy_memory: {bogus: 1}\n").unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  envoy_memory:\n    max_turns: 12\n").unwrap();
        assert_eq!(cfg.mesh.envoy_memory.max_turns, 12);
        assert!(cfg.mesh.envoy_memory.enabled);
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  envoy_memory:\n    enabled: false\n").unwrap();
        assert!(!cfg.mesh.envoy_memory.enabled);
    }

    #[test]
    fn worker_defaults_match_documented_values() {
        let worker = WorkerConfig::default();
        assert!(!worker.enabled);
        assert_eq!(worker.work_root, None);
        assert_eq!(worker.default_profile, None);
        assert_eq!(worker.max_queued_per_identity, 4);
        assert_eq!(worker.queue_max, 16);
        assert_eq!(worker.max_tokens_per_day, 2_000_000);
        assert_eq!(worker.max_cost_usd_per_day, 0.0);
        assert_eq!(worker.run_timeout_secs, 3600);
        assert_eq!(worker.artifact_retention_days, 7);
        assert_eq!(worker.session_ttl_days, 30);
        assert!(worker.profiles.is_empty());
        assert_eq!(MeshConfig::default().worker, worker);
        let cfg: Config = serde_yaml::from_str("mesh: {enabled: true}\n").unwrap();
        assert_eq!(cfg.mesh.worker, worker);
    }

    #[test]
    fn work_root_is_work_under_the_mesh_cache_dir_unless_set() {
        let cache = Path::new("/tmp/cache");
        assert_eq!(
            WorkerConfig::default().work_root_in(cache),
            PathBuf::from("/tmp/cache/mesh/work")
        );
        let work_root = std::env::temp_dir().join("work");
        let set = WorkerConfig {
            work_root: Some(work_root.clone()),
            ..Default::default()
        };
        assert_eq!(set.work_root_in(cache), work_root);
    }

    #[test]
    fn mesh_worker_block_ignores_unknown_keys_at_every_level() {
        let cfg: Config = serde_yaml::from_str("mesh: {worker: {bogus: 1}}\n").unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  worker:\n    profiles:\n      - name: echo\n        macro: [say hi]\n        bogus: 1\n        params:\n          topic: {type: str, bogus: 1}\n",
        )
        .unwrap();
        let profile = &cfg.mesh.worker.profiles[0];
        assert_eq!(profile.name, "echo");
        assert_eq!(profile.params["topic"], param(ParamType::Str));
    }

    #[test]
    fn mesh_worker_has_no_max_concurrent_key() {
        let cfg: Config = serde_yaml::from_str("mesh: {worker: {max_concurrent: 3}}\n").unwrap();
        assert_eq!(cfg.mesh.worker, WorkerConfig::default());
    }

    /// The yaml's `mesh.worker:` block with the commented profile example under
    /// `profiles:` uncommented. The example's `#` sits at the item column, left of the
    /// shared comment column, which tells it apart from wrapped comment lines.
    fn worker_block_with_example_profile(label: &str, yaml: &str) -> String {
        let lines: Vec<&str> = yaml.lines().collect();
        let start = lines
            .iter()
            .position(|line| line.starts_with("  worker:"))
            .unwrap_or_else(|| panic!("{label} has no `mesh.worker:` block"));
        let mut block = String::from("mesh:\n  worker:\n");
        for line in lines[start + 1..]
            .iter()
            .take_while(|line| line.starts_with("    "))
        {
            let line = match line.strip_prefix("      # ") {
                Some(example) => format!("      {example}"),
                None => line.replacen("profiles: []", "profiles:", 1),
            };
            block.push_str(&line);
            block.push('\n');
        }
        block
    }

    #[test]
    fn the_documented_worker_profile_example_loads_and_validates_once_uncommented() {
        for (label, yaml) in [
            (
                "assets/config-template.yaml",
                crate::config::CONFIG_TEMPLATE,
            ),
            (
                "config.example.yaml",
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.yaml")),
            ),
        ] {
            let block = worker_block_with_example_profile(label, yaml);
            let cfg: Config = serde_yaml::from_str(&block)
                .unwrap_or_else(|err| panic!("{label}: {err}\n{block}"));
            let worker = &cfg.mesh.worker;
            worker
                .validate()
                .unwrap_or_else(|err| panic!("{label}: {err}"));
            let [profile] = worker.profiles.as_slice() else {
                panic!("{label}: expected one example profile, got {worker:?}");
            };
            assert_eq!(profile.name, "review", "{label}");
            assert!(!profile.params.is_empty(), "{label}");
        }
    }

    #[test]
    fn a_profile_is_not_restartable_by_default() {
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  worker:\n    profiles:\n      - {name: echo, macro: [say hi]}\n",
        )
        .unwrap();
        let profile = &cfg.mesh.worker.profiles[0];
        assert!(!profile.restartable);
        assert!(profile.params.is_empty());
        assert!(profile.outputs.is_empty());
        assert_eq!(profile.run_timeout_secs, None);
    }

    #[test]
    fn a_profile_needs_a_name_and_a_macro_and_a_param_needs_a_type() {
        for yaml in [
            "mesh: {worker: {profiles: [{macro: [say hi]}]}}\n",
            "mesh: {worker: {profiles: [{name: echo}]}}\n",
            "mesh: {worker: {profiles: [{name: echo, macro: [x], params: {a: {required: true}}}]}}\n",
            "mesh: {worker: {profiles: [{name: echo, macro: [x], params: {a: {type: text}}}]}}\n",
        ] {
            assert!(serde_yaml::from_str::<Config>(yaml).is_err(), "{yaml}");
        }
        let cfg: Config = serde_yaml::from_str(
            "mesh: {worker: {profiles: [{name: echo, macro: [x], params: {n: {type: uint}, b: {type: bool}}}]}}\n",
        )
        .unwrap();
        let params = &cfg.mesh.worker.profiles[0].params;
        assert_eq!(params["n"].kind, ParamType::Uint);
        assert_eq!(params["b"].kind, ParamType::Bool);
    }

    fn profile(name: &str) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            macro_lines: vec!["say hi".to_string()],
            params: IndexMap::new(),
            run_timeout_secs: None,
            outputs: Vec::new(),
            restartable: false,
        }
    }

    fn param(kind: ParamType) -> ParamConfig {
        ParamConfig {
            kind,
            required: false,
            max_chars: None,
            values: None,
            pattern: None,
            path: false,
        }
    }

    fn worker(profiles: Vec<ProfileConfig>) -> WorkerConfig {
        WorkerConfig {
            profiles,
            ..Default::default()
        }
    }

    fn with_param(name: &str, param: ParamConfig) -> WorkerConfig {
        let mut echo = profile("echo");
        echo.params.insert(name.to_string(), param);
        worker(vec![echo])
    }

    fn str_values(values: &[&str]) -> ParamConfig {
        ParamConfig {
            values: Some(values.iter().map(|value| value.to_string()).collect()),
            ..param(ParamType::Str)
        }
    }

    #[test]
    fn worker_validate_accepts_profiles_at_every_cap() {
        let profiles = (0..WORKER_PROFILES_MAX)
            .map(|i| profile(&format!("p{i}")))
            .collect();
        worker(profiles).validate().unwrap();
        let mut full = profile(&"n".repeat(WORKER_PROFILE_NAME_MAX_CHARS));
        for i in 0..WORKER_PROFILE_PARAMS_MAX - 1 {
            full.params.insert(format!("p{i}"), param(ParamType::Uint));
        }
        let values: Vec<String> = (0..WORKER_PARAM_VALUES_MAX)
            .map(|i| format!("{i}").repeat(WORKER_PARAM_VALUE_MAX_CHARS))
            .collect();
        full.params.insert(
            "\u{e9}".repeat(WORKER_PARAM_NAME_MAX_CHARS),
            ParamConfig {
                max_chars: Some(10),
                values: Some(values),
                pattern: Some("[".to_string()),
                path: true,
                required: true,
                ..param(ParamType::Str)
            },
        );
        worker(vec![full]).validate().unwrap();
    }

    #[test]
    fn worker_validate_refuses_more_than_the_profile_cap() {
        let profiles = (0..=WORKER_PROFILES_MAX)
            .map(|i| profile(&format!("p{i}")))
            .collect();
        assert_eq!(
            worker(profiles).validate(),
            Err(WorkerConfigError::TooManyProfiles { count: 17 })
        );
    }

    #[test]
    fn worker_validate_refuses_a_duplicate_profile_name() {
        assert_eq!(
            worker(vec![profile("echo"), profile("other"), profile("echo")]).validate(),
            Err(WorkerConfigError::DuplicateProfileName {
                name: "echo".to_string()
            })
        );
    }

    #[test]
    fn worker_validate_accepts_only_zero_or_a_positive_finite_daily_cost_ceiling() {
        for accepted in [0.0, 1.5] {
            let config = WorkerConfig {
                max_cost_usd_per_day: accepted,
                ..Default::default()
            };
            config.validate().unwrap();
        }
        for (refused, rendered) in [(-0.5, "-0.5"), (f64::NAN, "NaN"), (f64::INFINITY, "inf")] {
            let config = WorkerConfig {
                max_cost_usd_per_day: refused,
                ..Default::default()
            };
            let err = config.validate().unwrap_err();
            assert_eq!(
                err,
                WorkerConfigError::MaxCostOutOfRange {
                    cost: rendered.to_string()
                }
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "mesh.worker.max_cost_usd_per_day is {rendered}, which is out of range; use 0 (no ceiling) or a positive amount"
                )
            );
        }
    }

    #[test]
    fn worker_validate_refuses_an_empty_or_overlong_profile_name() {
        assert_eq!(
            worker(vec![profile("")]).validate(),
            Err(WorkerConfigError::ProfileNameLength {
                name: String::new(),
                chars: 0
            })
        );
        let long = "\u{e9}".repeat(WORKER_PROFILE_NAME_MAX_CHARS + 1);
        assert_eq!(
            worker(vec![profile(&long)]).validate(),
            Err(WorkerConfigError::ProfileNameLength {
                name: long,
                chars: 33
            })
        );
    }

    #[test]
    fn worker_validate_refuses_an_empty_macro() {
        let mut echo = profile("echo");
        echo.macro_lines.clear();
        assert_eq!(
            worker(vec![echo]).validate(),
            Err(WorkerConfigError::EmptyMacro {
                profile: "echo".to_string()
            })
        );
    }

    #[test]
    fn worker_validate_refuses_more_than_the_param_cap() {
        let mut echo = profile("echo");
        for i in 0..=WORKER_PROFILE_PARAMS_MAX {
            echo.params.insert(format!("p{i}"), param(ParamType::Bool));
        }
        assert_eq!(
            worker(vec![echo]).validate(),
            Err(WorkerConfigError::TooManyParams {
                profile: "echo".to_string(),
                count: 9
            })
        );
    }

    #[test]
    fn worker_validate_refuses_an_empty_or_overlong_param_name() {
        assert_eq!(
            with_param("", param(ParamType::Str)).validate(),
            Err(WorkerConfigError::ParamNameLength {
                profile: "echo".to_string(),
                param: String::new(),
                chars: 0
            })
        );
        let long = "p".repeat(WORKER_PARAM_NAME_MAX_CHARS + 1);
        assert_eq!(
            with_param(&long, param(ParamType::Str)).validate(),
            Err(WorkerConfigError::ParamNameLength {
                profile: "echo".to_string(),
                param: long,
                chars: 33
            })
        );
    }

    #[test]
    fn worker_validate_refuses_a_reserved_param_name() {
        for name in ["prompt", "work_dir"] {
            assert_eq!(
                with_param(name, param(ParamType::Str)).validate(),
                Err(WorkerConfigError::ReservedParamName {
                    profile: "echo".to_string(),
                    param: name.to_string()
                })
            );
        }
    }

    #[test]
    fn worker_validate_refuses_bad_values() {
        let at = || ("echo".to_string(), "mode".to_string());
        let (profile, param) = at();
        assert_eq!(
            with_param("mode", str_values(&[])).validate(),
            Err(WorkerConfigError::EmptyValues { profile, param })
        );
        let nine: Vec<String> = (0..=WORKER_PARAM_VALUES_MAX)
            .map(|i| i.to_string())
            .collect();
        let nine: Vec<&str> = nine.iter().map(String::as_str).collect();
        let (profile, param) = at();
        assert_eq!(
            with_param("mode", str_values(&nine)).validate(),
            Err(WorkerConfigError::TooManyValues {
                profile,
                param,
                count: 9
            })
        );
        let long = "v".repeat(WORKER_PARAM_VALUE_MAX_CHARS + 1);
        for (value, chars) in [("", 0), (long.as_str(), 33)] {
            let (profile, param) = at();
            assert_eq!(
                with_param("mode", str_values(&["fast", value])).validate(),
                Err(WorkerConfigError::ValueLength {
                    profile,
                    param,
                    value: value.to_string(),
                    chars
                })
            );
        }
        let (profile, param) = at();
        assert_eq!(
            with_param(
                "mode",
                ParamConfig {
                    kind: ParamType::Uint,
                    ..str_values(&["1"])
                }
            )
            .validate(),
            Err(WorkerConfigError::StrOnlyKey {
                profile,
                param,
                key: "values",
                kind: ParamType::Uint
            })
        );
    }

    #[test]
    fn worker_validate_refuses_a_str_only_key_on_another_type() {
        for kind in [ParamType::Uint, ParamType::Bool] {
            let cases = [
                (
                    "max_chars",
                    ParamConfig {
                        max_chars: Some(4),
                        ..param(kind)
                    },
                ),
                (
                    "values",
                    ParamConfig {
                        values: Some(vec!["a".to_string()]),
                        ..param(kind)
                    },
                ),
                (
                    "pattern",
                    ParamConfig {
                        pattern: Some("a+".to_string()),
                        ..param(kind)
                    },
                ),
                (
                    "path",
                    ParamConfig {
                        path: true,
                        ..param(kind)
                    },
                ),
            ];
            for (key, bad) in cases {
                assert_eq!(
                    with_param("n", bad).validate(),
                    Err(WorkerConfigError::StrOnlyKey {
                        profile: "echo".to_string(),
                        param: "n".to_string(),
                        key,
                        kind
                    }),
                    "{key} on {kind}"
                );
            }
        }
    }

    fn info_row(mesh: &MeshConfig, name: &str) -> Option<String> {
        render_mesh_info(mesh).lines().find_map(|line| {
            let (key, value) = line.trim().split_once(' ')?;
            (key == name).then(|| value.trim().to_string())
        })
    }

    #[test]
    fn the_rnsd_block_shows_its_port_and_instance_in_the_mesh_info() {
        let cfg: Config =
            serde_yaml::from_str("mesh: {rnsd: {port: 4242, instance: lab}}\n").unwrap();
        assert_eq!(info_row(&cfg.mesh, "rnsd.port").as_deref(), Some("4242"));
        assert_eq!(info_row(&cfg.mesh, "rnsd.instance").as_deref(), Some("lab"));
    }

    #[test]
    fn the_default_mesh_info_names_the_default_rnsd_instance_and_no_interface_list() {
        let mesh = MeshConfig::default();
        assert_eq!(info_row(&mesh, "rnsd.instance").as_deref(), Some("default"));
        let info = render_mesh_info(&mesh);
        assert!(!info.contains("interfaces["), "{info}");
    }

    #[test]
    fn an_old_interface_list_is_ignored_on_load() {
        Config::load_from_str("mesh: {interfaces: [{type: bogus}]}\n").unwrap();
    }

    #[test]
    fn validate_refuses_rnsd_port_zero_and_a_blank_rnsd_instance() {
        let refusal = |yaml: &str| {
            let cfg: Config = serde_yaml::from_str(yaml).unwrap();
            cfg.mesh.validate(true).unwrap_err().to_string()
        };
        assert_eq!(
            refusal("mesh: {enabled: true, rnsd: {port: 0}}\n"),
            "mesh.rnsd.port 0 is out of range; use 1-65535"
        );
        assert_eq!(
            refusal("mesh: {enabled: true, rnsd: {instance: '  '}}\n"),
            "mesh.rnsd.instance is blank; name the mesh service instance or leave it unset for the default"
        );
    }

    /// `collision_protection` reads as a plain boolean, is absent-means-off beside other
    /// mesh keys, rejects a non-boolean, and shows in `.mesh info`.
    #[test]
    fn collision_protection_parses_as_a_bool_and_defaults_off() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  knock_retention_hours: 5\n").unwrap();
        assert!(!cfg.mesh.collision_protection);
        let cfg: Config = serde_yaml::from_str("mesh:\n  collision_protection: true\n").unwrap();
        assert!(cfg.mesh.collision_protection);
        assert!(
            serde_yaml::from_str::<Config>("mesh:\n  collision_protection: sometimes\n").is_err()
        );
        let on = MeshConfig {
            collision_protection: true,
            ..MeshConfig::default()
        };
        let on_row = render_mesh_info(&on)
            .lines()
            .find(|line| line.contains("collision_protection"))
            .map(str::to_string)
            .expect("a collision_protection row");
        assert!(on_row.trim_end().ends_with("true"), "{on_row}");
        let default_row = render_mesh_info(&MeshConfig::default())
            .lines()
            .find(|line| line.contains("collision_protection"))
            .map(str::to_string)
            .expect("a collision_protection row");
        assert!(default_row.trim_end().ends_with("false"), "{default_row}");
    }

    #[test]
    fn the_rnsd_instance_reads_trimmed_and_round_trips_through_serde() {
        let cfg: Config =
            serde_yaml::from_str("mesh: {rnsd: {instance: '  lab ', port: 37429}}\n").unwrap();
        assert_eq!(cfg.mesh.rnsd.instance(), "lab");
        assert_eq!(cfg.mesh.rnsd.port, Some(37429));
        let yaml = serde_yaml::to_string(&cfg.mesh).unwrap();
        let parsed: MeshConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, cfg.mesh);
    }

    #[test]
    fn disabled_block_with_out_of_range_rate_limit_parses_and_validates() {
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  enabled: false\n  rnsd: {port: 0}\n  request_timeout_secs: 1\n  knock_retention_hours: 0\n",
        )
        .unwrap();
        assert!(!cfg.mesh.enabled);
        assert_eq!(cfg.mesh.request_timeout_secs, Some(1));
        cfg.mesh.validate(false).unwrap();
    }

    #[test]
    fn mesh_brief_parses_lowercase_and_displays_lowercase() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  brief: manual\n").unwrap();
        assert_eq!(cfg.mesh.brief, MeshBrief::Manual);
        assert_eq!(MeshBrief::Manual.to_string(), "manual");
        assert_eq!(MeshBrief::Off.to_string(), "off");
        let err = parse_error("mesh:\n  brief: sometimes\n");
        for allowed in ["auto", "manual", "off"] {
            assert!(err.contains(allowed), "{err}");
        }
    }

    #[test]
    fn digest_prompt_falls_back_to_builtin() {
        assert_eq!(MeshConfig::default().digest_prompt(), MESH_DIGEST_PROMPT);
        let mesh = MeshConfig {
            digest_prompt: Some("x".into()),
            ..Default::default()
        };
        assert_eq!(mesh.digest_prompt(), "x");
        for blank in ["", "  \n"] {
            let mesh = MeshConfig {
                digest_prompt: Some(blank.into()),
                ..Default::default()
            };
            assert_eq!(mesh.digest_prompt(), MESH_DIGEST_PROMPT, "{blank:?}");
        }
    }

    #[test]
    fn validate_refuses_enabled_without_function_calling() {
        let mesh = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let err = mesh.validate(false).unwrap_err().to_string();
        assert!(err.contains(".set function_calling_support true"), "{err}");
        assert!(err.contains("install tools"), "{err}");
    }

    #[test]
    fn validate_passes_enabled_with_function_calling() {
        let mesh = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        mesh.validate(true).unwrap();
    }

    #[test]
    fn validate_ignores_function_calling_when_disabled() {
        MeshConfig::default().validate(false).unwrap();
    }

    #[test]
    fn validate_ignores_structural_problems_when_disabled() {
        let mesh = MeshConfig {
            enabled: false,
            rnsd: MeshRnsd {
                instance: Some(" ".into()),
                port: Some(0),
            },
            request_timeout_secs: Some(1),
            ..Default::default()
        };
        mesh.validate(false).unwrap();
    }

    #[test]
    fn validate_ignores_worker_bounds_when_disabled() {
        let profiles = (0..=WORKER_PROFILES_MAX)
            .map(|i| profile(&format!("p{i}")))
            .collect();
        let mesh = MeshConfig {
            enabled: false,
            worker: worker(profiles),
            ..Default::default()
        };
        mesh.validate(true).unwrap();
    }

    #[test]
    fn validate_refuses_a_bad_profile_while_the_worker_is_off() {
        let mut echo = profile("echo");
        echo.macro_lines.clear();
        let mesh = MeshConfig {
            enabled: true,
            worker: worker(vec![echo]),
            ..Default::default()
        };
        assert!(!mesh.worker.enabled);
        assert_eq!(
            mesh.validate(true).unwrap_err().to_string(),
            "mesh.worker.profiles[echo].macro is empty; use at least one line"
        );
        let profiles = (0..=WORKER_PROFILES_MAX)
            .map(|i| profile(&format!("p{i}")))
            .collect();
        let mesh = MeshConfig {
            enabled: true,
            worker: worker(profiles),
            ..Default::default()
        };
        assert_eq!(
            mesh.validate(true).unwrap_err().to_string(),
            "mesh.worker.profiles is 17 entries, which is over the cap; use 16 or fewer"
        );
    }

    #[test]
    fn validate_accepts_zero_peer_max_concurrent_as_unlimited() {
        let mesh = MeshConfig {
            enabled: true,
            peer_max_concurrent: 0,
            ..Default::default()
        };
        mesh.validate(true).unwrap();
    }

    #[test]
    fn validate_rejects_zero_retention_and_accepts_zero_on_every_peer_budget() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let retention = MeshConfig {
            knock_retention_hours: 0,
            ..enabled.clone()
        };
        let err = retention.validate(true).unwrap_err().to_string();
        assert!(
            err.contains("mesh.knock_retention_hours is 0, which is out of range; use 1 or more"),
            "{err}"
        );
        let unlimited = [
            (
                "peer_max_concurrent",
                MeshConfig {
                    peer_max_concurrent: 0,
                    ..enabled.clone()
                },
            ),
            (
                "peer_max_messages_per_hour",
                MeshConfig {
                    peer_max_messages_per_hour: 0,
                    ..enabled.clone()
                },
            ),
            (
                "peer_max_tokens_per_hour",
                MeshConfig {
                    peer_max_tokens_per_hour: 0,
                    ..enabled
                },
            ),
        ];
        for (key, mesh) in unlimited {
            mesh.validate(true)
                .unwrap_or_else(|err| panic!("{key}: {err}"));
        }
    }

    /// Both timers default to unset, which serialises as `null` and reads back as unset;
    /// set, each is accepted from its floor to the one-year cap and refused outside that
    /// with a message naming the key, the value, the floor, the cap and `null`. The floors
    /// are the shortest built-in deadlines on the paths the timers govern, so a value valid
    /// for one path is valid for all; the cap is the sync interval's.
    #[test]
    fn validate_accepts_timers_from_their_floors_and_refuses_lower_ones_naming_the_floor() {
        assert_eq!(MeshConfig::default().request_timeout_secs, None);
        assert_eq!(MeshConfig::default().link_timeout_secs, None);
        assert_eq!(PEER_REQUEST_TIMEOUT.as_secs(), 15);
        assert_eq!(DEFAULT_LINK_TIMEOUT.as_secs(), 10);
        assert_eq!(MAX_TIMEOUT_SECS, MAX_PROPAGATION_SYNC_INTERVAL_SECS);
        let serialized = serde_yaml::to_string(&MeshConfig::default()).unwrap();
        assert!(
            serialized.contains("request_timeout_secs: null\n"),
            "{serialized}"
        );
        assert!(
            serialized.contains("link_timeout_secs: null\n"),
            "{serialized}"
        );
        let null: Config = serde_yaml::from_str(
            "mesh:\n  request_timeout_secs: null\n  link_timeout_secs: null\n",
        )
        .unwrap();
        assert_eq!(null.mesh, MeshConfig::default());

        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let with = |request: Option<u64>, link: Option<u64>| MeshConfig {
            request_timeout_secs: request,
            link_timeout_secs: link,
            ..enabled.clone()
        };
        for (request, link) in [
            (None, None),
            (Some(15), Some(10)),
            (Some(90), Some(45)),
            (Some(MAX_TIMEOUT_SECS), Some(MAX_TIMEOUT_SECS)),
        ] {
            with(request, link)
                .validate(true)
                .unwrap_or_else(|err| panic!("{request:?}/{link:?}: {err}"));
        }
        let err = with(Some(14), None).validate(true).unwrap_err().to_string();
        assert!(
            err.contains("mesh.request_timeout_secs is 14, which is out of range; use 15 ("),
            "{err}"
        );
        assert!(
            err.contains(") to 31536000 (one year), or null to keep each path's built-in deadline"),
            "{err}"
        );
        let err = with(None, Some(9)).validate(true).unwrap_err().to_string();
        assert!(
            err.contains("mesh.link_timeout_secs is 9, which is out of range; use 10 ("),
            "{err}"
        );
        let err = with(Some(1), Some(1))
            .validate(true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mesh.request_timeout_secs is 1"), "{err}");
        for (request, link, key) in [
            (Some(MAX_TIMEOUT_SECS + 1), None, "request_timeout_secs"),
            (None, Some(MAX_TIMEOUT_SECS + 1), "link_timeout_secs"),
            (Some(u64::MAX), Some(u64::MAX), "request_timeout_secs"),
        ] {
            let err = with(request, link).validate(true).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!(
                    "mesh.{key} is {}, which is out of range; use ",
                    request.or(link).unwrap()
                )),
                "{request:?}/{link:?}: {err}"
            );
            assert!(
                err.contains("to 31536000 (one year), or null"),
                "{request:?}/{link:?}: {err}"
            );
        }

        let disabled = MeshConfig {
            request_timeout_secs: Some(1),
            link_timeout_secs: Some(1),
            ..Default::default()
        };
        disabled.validate(false).unwrap();
    }

    /// The refusal for a timer under its floor or over the cap is the whole sentence the
    /// Mesh-Configuration page quotes, for both keys; `0` on a timer is not the "unlimited"
    /// its budget neighbours mean, it is a value under the floor and refused as one; and a
    /// timer written in YAML as a number reads back as that number, as `null` reads back
    /// unset.
    #[test]
    fn timer_refusals_spell_the_documented_sentence_and_zero_is_not_unlimited() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let with = |request: Option<u64>, link: Option<u64>| MeshConfig {
            request_timeout_secs: request,
            link_timeout_secs: link,
            ..enabled.clone()
        };
        let sentence = |key: &str, value: u64, floor: u64| {
            format!(
                "mesh.{key} is {value}, which is out of range; use {floor} (the shortest built-in deadline, which this key raises but never lowers) to {MAX_TIMEOUT_SECS} (one year), or null to keep each path's built-in deadline"
            )
        };
        for (request, link, key, value, floor) in [
            (Some(14), None, "request_timeout_secs", 14, 15),
            (Some(0), None, "request_timeout_secs", 0, 15),
            (None, Some(9), "link_timeout_secs", 9, 10),
            (None, Some(0), "link_timeout_secs", 0, 10),
            (None, Some(31_536_001), "link_timeout_secs", 31_536_001, 10),
            // a valid request timer does not excuse a bad link timer
            (Some(600), Some(9), "link_timeout_secs", 9, 10),
        ] {
            let err = with(request, link).validate(true).unwrap_err().to_string();
            assert_eq!(err, sentence(key, value, floor), "{request:?}/{link:?}");
            assert!(!err.contains("invalid"), "{err}");
        }

        let parsed: Config = serde_yaml::from_str(
            "mesh:\n  enabled: false\n  request_timeout_secs: 20\n  link_timeout_secs: 12\n",
        )
        .unwrap();
        assert_eq!(parsed.mesh.request_timeout_secs, Some(20));
        assert_eq!(parsed.mesh.link_timeout_secs, Some(12));
        let absent: Config = serde_yaml::from_str("mesh:\n  enabled: false\n").unwrap();
        assert_eq!(absent.mesh.request_timeout_secs, None);
        assert_eq!(absent.mesh.link_timeout_secs, None);
        let round_trip: MeshConfig =
            serde_yaml::from_str(&serde_yaml::to_string(&with(Some(20), Some(12))).unwrap())
                .unwrap();
        assert_eq!(round_trip.request_timeout_secs, Some(20));
        assert_eq!(round_trip.link_timeout_secs, Some(12));
        // a negative number is not a u64: refused at parse time, before validate
        serde_yaml::from_str::<Config>("mesh:\n  request_timeout_secs: -5\n").unwrap_err();
    }

    /// Every peer budget at `0` at once, alongside timers at their floors, validates; the
    /// cost ceiling keeps its own `0 = no ceiling` rule and wording, and the retention key
    /// keeps refusing `0` with the documented sentence, so a config that lifts every peer
    /// budget is only one key away from a refusal.
    #[test]
    fn every_peer_budget_at_zero_at_once_validates_and_the_other_keys_keep_their_rules() {
        let lifted = MeshConfig {
            enabled: true,
            peer_max_concurrent: 0,
            peer_max_messages_per_hour: 0,
            peer_max_tokens_per_hour: 0,
            peer_max_cost_usd_per_hour: 0.0,
            request_timeout_secs: Some(15),
            link_timeout_secs: Some(10),
            ..Default::default()
        };
        lifted.validate(true).unwrap();
        let parsed: Config = serde_yaml::from_str(
            "mesh:\n  enabled: true\n  peer_max_concurrent: 0\n  peer_max_messages_per_hour: 0\n  peer_max_tokens_per_hour: 0\n",
        )
        .unwrap();
        assert_eq!(parsed.mesh.peer_max_concurrent, 0);
        assert_eq!(parsed.mesh.peer_max_messages_per_hour, 0);
        assert_eq!(parsed.mesh.peer_max_tokens_per_hour, 0);
        parsed.mesh.validate(true).unwrap();

        let err = MeshConfig {
            knock_retention_hours: 0,
            ..lifted.clone()
        }
        .validate(true)
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "mesh.knock_retention_hours is 0, which is out of range; use 1 or more"
        );
        let err = MeshConfig {
            peer_max_cost_usd_per_hour: -1.0,
            ..lifted.clone()
        }
        .validate(true)
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "mesh.peer_max_cost_usd_per_hour is -1, which is out of range; use 0 (no ceiling) or a positive amount"
        );
    }

    /// The automatic sync runs at the configured interval only while the node announces
    /// and the interval is not 0.
    #[test]
    fn propagation_sync_runs_only_for_an_announcing_node_with_an_interval() {
        let mut mesh = MeshConfig::default();
        assert_eq!(
            mesh.propagation_sync_every(),
            Some(Duration::from_secs(300))
        );
        mesh.propagation_sync_interval_secs = 0;
        assert_eq!(mesh.propagation_sync_every(), None);
        mesh.propagation_sync_interval_secs = 45;
        mesh.announce = false;
        assert_eq!(mesh.propagation_sync_every(), None);
        mesh.announce = true;
        assert_eq!(mesh.propagation_sync_every(), Some(Duration::from_secs(45)));
    }

    /// `propagation_nodes` defaults to none, takes 32 hex characters in either case and
    /// reads them back in lower case; anything else is refused naming the entry.
    #[test]
    fn configured_propagation_nodes_are_hex_hashes_read_in_lower_case_and_others_refused() {
        assert!(MeshConfig::default().propagation_nodes.is_empty());
        let enabled = "mesh:\n  enabled: true\n  rnsd: {port: 4242}\n";
        let upper = "9AF2FD91".repeat(4);
        let pinned: Config = serde_yaml::from_str(&format!(
            "{enabled}  propagation_nodes: [{upper}, '{}']\n",
            "0".repeat(32)
        ))
        .unwrap();
        pinned.mesh.validate(true).unwrap();
        assert_eq!(
            pinned.mesh.propagation_node_hashes(),
            ["9af2fd91".repeat(4), "0".repeat(32)]
        );
        let mut twice = pinned.mesh.clone();
        twice.propagation_nodes.push("9af2fd91".repeat(4));
        twice.validate(true).unwrap();
        assert_eq!(
            twice.propagation_node_hashes(),
            ["9af2fd91".repeat(4), "0".repeat(32)],
            "the same hash in another case is one node"
        );

        for bad in [
            "xyz",
            &"a".repeat(31),
            &"a".repeat(64),
            &format!("{}g", "a".repeat(31)),
        ] {
            let mut mesh = pinned.mesh.clone();
            mesh.propagation_nodes.push(bad.to_string());
            let err = mesh.validate(true).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "mesh.propagation_nodes[2] is '{bad}', which is not a mailbox server address; use the 32 hex characters of the server's full address, as .mesh config show lists them"
                )
            );
        }
    }

    /// The documented `0 = fetch only on .mesh sync` is a valid setting for an enabled
    /// mesh, unlike `knock_retention_hours`, where 0 is out of range; an absent key reads
    /// as the documented 300; a negative or fractional value is refused at parse time
    /// naming the key rather than silently clamped.
    #[test]
    fn propagation_sync_interval_zero_is_manual_and_valid_while_negatives_fail_to_parse() {
        let enabled = "mesh:\n  enabled: true\n  rnsd: {port: 4242}\n";
        let manual: Config =
            serde_yaml::from_str(&format!("{enabled}  propagation_sync_interval_secs: 0\n"))
                .unwrap();
        assert_eq!(manual.mesh.propagation_sync_interval_secs, 0);
        manual
            .mesh
            .validate(true)
            .expect("0 is the documented manual-only setting, not out of range");

        let implicit: Config = serde_yaml::from_str(enabled).unwrap();
        assert_eq!(
            implicit.mesh.propagation_sync_interval_secs,
            DEFAULT_PROPAGATION_SYNC_INTERVAL_SECS
        );
        assert_eq!(DEFAULT_PROPAGATION_SYNC_INTERVAL_SECS, 300);

        for bad in ["-1", "1.5", "five"] {
            let err = serde_yaml::from_str::<Config>(&format!(
                "{enabled}  propagation_sync_interval_secs: {bad}\n"
            ))
            .expect_err(bad)
            .to_string();
            assert!(
                err.contains("propagation_sync_interval_secs"),
                "{bad}: the refusal names the key: {err}"
            );
        }
    }

    #[test]
    fn validate_accepts_only_zero_or_a_positive_finite_cost_ceiling() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [0.0, 1.5] {
            let mesh = MeshConfig {
                peer_max_cost_usd_per_hour: accepted,
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        for (refused, rendered) in [(-0.5, "-0.5"), (f64::NAN, "NaN"), (f64::INFINITY, "inf")] {
            let mesh = MeshConfig {
                peer_max_cost_usd_per_hour: refused,
                ..enabled.clone()
            };
            let err = mesh.validate(true).unwrap_err().to_string();
            let expected = format!(
                "mesh.peer_max_cost_usd_per_hour is {rendered}, which is out of range; use 0 (no ceiling) or a positive amount"
            );
            assert!(err.contains(&expected), "{rendered}: {err}");
        }
    }

    #[test]
    fn artifact_grant_uses_defaults_to_three_and_refuses_zero() {
        assert_eq!(WorkerConfig::default().artifact_grant_uses, 3);
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  worker:\n    artifact_grant_uses: 5\n").unwrap();
        assert_eq!(cfg.mesh.worker.artifact_grant_uses, 5);
        cfg.mesh.worker.validate().unwrap();
        let mesh = MeshConfig {
            enabled: true,
            worker: WorkerConfig {
                artifact_grant_uses: 0,
                ..WorkerConfig::default()
            },
            ..Default::default()
        };
        assert_eq!(
            mesh.validate(true).unwrap_err().to_string(),
            "mesh.worker.artifact_grant_uses is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn validate_caps_the_sync_interval_at_one_year() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [0, 1, MAX_PROPAGATION_SYNC_INTERVAL_SECS] {
            let mesh = MeshConfig {
                propagation_sync_interval_secs: accepted,
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        for refused in [MAX_PROPAGATION_SYNC_INTERVAL_SECS + 1, u64::MAX] {
            let mesh = MeshConfig {
                propagation_sync_interval_secs: refused,
                ..enabled.clone()
            };
            let err = mesh.validate(true).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "mesh.propagation_sync_interval_secs is {refused}, which is out of range; use 0 (manual) or up to 31536000 (one year)"
                )
            );
        }
    }

    #[test]
    fn validate_caps_about_at_the_card_limit_counting_characters() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [
            String::new(),
            "\u{e9}".repeat(ABOUT_MAX_CHARS),
            "a".repeat(ABOUT_MAX_CHARS),
        ] {
            let mesh = MeshConfig {
                about: Some(accepted),
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        let mesh = MeshConfig {
            about: Some("\u{e9}".repeat(ABOUT_MAX_CHARS + 1)),
            ..enabled
        };
        let err = mesh.validate(true).unwrap_err().to_string();
        assert_eq!(
            err,
            "mesh.about is 201 characters, which is over the cap; use 200 or fewer"
        );
    }

    #[test]
    fn validate_caps_person_name_at_the_name_limit_counting_characters() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in ["Alexandra".to_string(), "\u{e9}".repeat(NAME_MAX_CHARS)] {
            let mesh = MeshConfig {
                person_name: Some(accepted),
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        let mesh = MeshConfig {
            person_name: Some("\u{e9}".repeat(NAME_MAX_CHARS + 1)),
            ..enabled
        };
        let err = mesh.validate(true).unwrap_err().to_string();
        assert_eq!(
            err,
            "mesh.person_name is 65 characters, which is over the cap; use 64 or fewer"
        );
    }

    #[test]
    fn the_two_card_names_read_from_yaml_and_share_session_name_can_be_turned_off() {
        let mesh: MeshConfig =
            serde_yaml::from_str("share_session_name: false\nperson_name: Alexandra\n").unwrap();
        assert!(!mesh.share_session_name);
        assert_eq!(mesh.person_name.as_deref(), Some("Alexandra"));
        let mesh: MeshConfig = serde_yaml::from_str("enabled: false\n").unwrap();
        assert!(mesh.share_session_name, "an unset key keeps the default");
    }

    #[test]
    fn validate_keeps_inline_max_bytes_between_one_and_the_per_message_total() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [1, DEFAULT_INLINE_MAX_BYTES, MAX_INLINE_FILE_TOTAL] {
            let mesh = MeshConfig {
                fetch: MeshFetch {
                    inline_max_bytes: accepted,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        for refused in [0, MAX_INLINE_FILE_TOTAL + 1, u64::MAX] {
            let mesh = MeshConfig {
                fetch: MeshFetch {
                    inline_max_bytes: refused,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            let err = mesh.validate(true).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "mesh.fetch.inline_max_bytes is {refused}, which is out of range; use 1 to 98304"
                )
            );
        }
    }

    #[test]
    fn validate_keeps_fetch_max_bytes_between_one_and_the_file_ceiling() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [1, DEFAULT_FETCH_MAX_BYTES, MAX_FETCH_FILE_BYTES] {
            let mesh = MeshConfig {
                fetch: MeshFetch {
                    max_bytes: accepted,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        for refused in [0, MAX_FETCH_FILE_BYTES + 1, u64::MAX] {
            let mesh = MeshConfig {
                fetch: MeshFetch {
                    max_bytes: refused,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            let err = mesh.validate(true).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "mesh.fetch.max_bytes is {refused}, which is out of range; use 1 to 4194304"
                )
            );
        }
    }

    #[test]
    fn validate_keeps_artifact_lend_days_between_one_day_and_one_year() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        for accepted in [1, DEFAULT_ARTIFACT_LEND_DAYS, 365] {
            let mesh = MeshConfig {
                artifacts: MeshArtifacts {
                    lend_days: accepted,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            mesh.validate(true).unwrap();
        }
        for refused in [0, 366, u32::MAX] {
            let mesh = MeshConfig {
                artifacts: MeshArtifacts {
                    lend_days: refused,
                    ..Default::default()
                },
                ..enabled.clone()
            };
            let err = mesh.validate(true).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "mesh.artifacts.lend_days is {refused}, which is out of range; use 1 to 365"
                )
            );
        }
    }

    #[test]
    fn artifacts_keys_parse_and_an_unset_key_keeps_its_default() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  artifacts:\n    share: true\n").unwrap();
        assert!(cfg.mesh.artifacts.share);
        assert_eq!(cfg.mesh.artifacts.lend_days, 30);
        let cfg: Config = serde_yaml::from_str("mesh:\n  artifacts:\n    lend_days: 7\n").unwrap();
        assert!(!cfg.mesh.artifacts.share);
        assert_eq!(cfg.mesh.artifacts.lend_days, 7);
    }

    #[test]
    fn validate_requires_an_absolute_inbox_dir_when_one_is_set() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let absolute = std::env::temp_dir();
        let mesh = MeshConfig {
            fetch: MeshFetch {
                inbox_dir: Some(absolute.clone()),
                ..Default::default()
            },
            ..enabled.clone()
        };
        mesh.validate(true).unwrap();

        let relative = MeshConfig {
            fetch: MeshFetch {
                inbox_dir: Some(PathBuf::from("relative/inbox")),
                ..Default::default()
            },
            ..enabled
        };
        let err = relative.validate(true).unwrap_err().to_string();
        assert_eq!(
            err,
            "mesh.fetch.inbox_dir is 'relative/inbox', which is not absolute; use an absolute path"
        );
    }

    #[test]
    fn validate_requires_an_absolute_worker_work_root_when_one_is_set() {
        let enabled = MeshConfig {
            enabled: true,
            ..Default::default()
        };
        let mesh = MeshConfig {
            worker: WorkerConfig {
                work_root: Some(std::env::temp_dir()),
                ..Default::default()
            },
            ..enabled.clone()
        };
        mesh.validate(true).unwrap();

        let relative = MeshConfig {
            worker: WorkerConfig {
                work_root: Some(PathBuf::from("relative/work")),
                ..Default::default()
            },
            ..enabled
        };
        assert!(!relative.worker.enabled);
        let err = relative.validate(true).unwrap_err().to_string();
        assert_eq!(
            err,
            "mesh.worker.work_root is 'relative/work', which is not absolute; use an absolute path"
        );
    }

    fn envoy_memory_error(memory: EnvoyMemoryConfig) -> String {
        let mesh = MeshConfig {
            enabled: true,
            envoy_memory: memory,
            ..Default::default()
        };
        mesh.validate(true).unwrap_err().to_string()
    }

    #[test]
    fn mesh_envoy_memory_max_sessions_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            max_sessions: 0,
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.max_sessions is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn mesh_envoy_memory_max_per_identity_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            max_per_identity: 0,
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.max_per_identity is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn mesh_envoy_memory_max_turns_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            max_turns: 0,
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.max_turns is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn mesh_envoy_memory_max_bytes_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            max_bytes: 0,
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.max_bytes is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn mesh_envoy_memory_ttl_hours_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            ttl_hours: 0,
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.ttl_hours is 0, which is out of range; use 1 or more"
        );
    }

    #[test]
    fn mesh_envoy_memory_accepts_the_floor() {
        for enabled in [false, true] {
            let mesh = MeshConfig {
                enabled: true,
                envoy_memory: EnvoyMemoryConfig {
                    enabled,
                    max_sessions: 1,
                    max_per_identity: 1,
                    max_turns: 1,
                    max_bytes: 1,
                    ttl_hours: 1,
                    prune_unused_after_days: Some(1),
                },
                ..Default::default()
            };
            mesh.validate(true).unwrap();
        }
    }

    #[test]
    fn mesh_envoy_memory_prune_unused_after_days_zero_is_out_of_range() {
        let err = envoy_memory_error(EnvoyMemoryConfig {
            prune_unused_after_days: Some(0),
            ..Default::default()
        });
        assert_eq!(
            err,
            "mesh.envoy_memory.prune_unused_after_days is 0, which is out of range; use 1 or more, or null to keep only each session's own pruning"
        );
    }

    #[test]
    fn mesh_envoy_memory_prune_unused_after_days_defaults_to_null_and_parses() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  envoy_memory: {}\n").unwrap();
        assert_eq!(cfg.mesh.envoy_memory.prune_unused_after_days, None);
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  envoy_memory:\n    prune_unused_after_days: null\n")
                .unwrap();
        assert_eq!(cfg.mesh.envoy_memory.prune_unused_after_days, None);
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  envoy_memory:\n    prune_unused_after_days: 1\n")
                .unwrap();
        assert_eq!(cfg.mesh.envoy_memory.prune_unused_after_days, Some(1));
        let mesh = MeshConfig {
            enabled: true,
            ..cfg.mesh
        };
        mesh.validate(true).unwrap();
        MeshConfig {
            enabled: true,
            ..Default::default()
        }
        .validate(true)
        .unwrap();
    }

    #[test]
    fn an_existing_inbox_dir_is_used_as_configured_without_translating() {
        let tmp = TempDir::new("mesh-config-inbox-exists");

        let resolved = resolve_inbox_dir(&tmp.path, |_| {
            panic!("an inbox_dir that exists is not translated")
        });

        assert_eq!(resolved, tmp.path);
    }

    #[test]
    fn a_missing_inbox_dir_whose_translation_exists_resolves_to_the_translation() {
        let tmp = TempDir::new("mesh-config-inbox-translated");
        let configured = tmp.path.join("missing");
        let translated = tmp.path.join("inbox");
        std::fs::create_dir_all(&translated).unwrap();

        let resolved = resolve_inbox_dir(&configured, |path| {
            assert_eq!(path, configured);
            Some(translated.clone())
        });

        assert_eq!(resolved, translated);
    }

    #[test]
    fn resolving_the_same_missing_inbox_dir_twice_translates_it_the_same_way_both_times() {
        let tmp = TempDir::new("mesh-config-inbox-twice");
        let configured = tmp.path.join("missing");
        let translated = tmp.path.join("inbox");
        std::fs::create_dir_all(&translated).unwrap();
        let translate = |_: &Path| Some(translated.clone());

        let first = resolve_inbox_dir(&configured, translate);
        let second = resolve_inbox_dir(&configured, translate);

        assert_eq!(first, translated);
        assert_eq!(second, first);
    }

    #[test]
    fn a_missing_inbox_dir_with_no_usable_translation_is_returned_as_configured() {
        let tmp = TempDir::new("mesh-config-inbox-untranslated");
        let configured = tmp.path.join("missing");
        let also_missing = tmp.path.join("also-missing");

        assert_eq!(resolve_inbox_dir(&configured, |_| None), configured);
        assert_eq!(
            resolve_inbox_dir(&configured, |_| Some(also_missing.clone())),
            configured
        );
        assert!(!configured.exists(), "resolving creates nothing");
        assert!(!also_missing.exists());
    }

    /// The real translator is wired in: under `IS_SANDBOX` a `/home/<user>` path maps to
    /// `/home/agent`, and when nothing is there either the configured path comes back.
    #[test]
    #[serial]
    fn inbox_dir_falls_through_to_the_configured_path_when_the_sandbox_translation_is_missing() {
        let _sandbox = EnvVarGuard::set("IS_SANDBOX", "1");
        let unique = format!("coyote-inbox-{}", uuid::Uuid::new_v4().simple());
        let configured = PathBuf::from(format!("/home/someone/{unique}"));
        assert_eq!(
            paths::translate_sandboxed_home_dir(&configured),
            Some(PathBuf::from(format!("/home/agent/{unique}")))
        );
        assert!(!Path::new(&format!("/home/agent/{unique}")).exists());
        let fetch = MeshFetch {
            inbox_dir: Some(configured.clone()),
            ..Default::default()
        };

        assert_eq!(fetch.inbox_dir(), Some(configured));
        assert_eq!(MeshFetch::default().inbox_dir(), None);
    }

    /// The public method, not just the seam: an `inbox_dir` that exists comes back exactly
    /// as configured even under `IS_SANDBOX`, with nothing created and the stored field
    /// untouched (the field and the method share a name, as `vault_password_file` does).
    #[test]
    #[serial]
    fn an_existing_inbox_dir_is_returned_as_configured_by_the_method() {
        let _sandbox = EnvVarGuard::set("IS_SANDBOX", "1");
        let tmp = TempDir::new("mesh-config-inbox-method-exists");
        let fetch = MeshFetch {
            inbox_dir: Some(tmp.path.clone()),
            ..Default::default()
        };

        assert_eq!(fetch.inbox_dir(), Some(tmp.path.clone()));
        assert_eq!(fetch.inbox_dir.as_deref(), Some(tmp.path.as_path()));
        assert_eq!(std::fs::read_dir(&tmp.path).unwrap().count(), 0);
    }

    #[test]
    fn fetch_block_reads_max_bytes_and_inbox_dir_and_serialises_an_unset_inbox_dir_as_null() {
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  fetch:\n    max_bytes: 1024\n    inbox_dir: /srv/inbox\n",
        )
        .unwrap();
        assert_eq!(cfg.mesh.fetch.max_bytes, 1024);
        assert_eq!(cfg.mesh.fetch.inbox_dir, Some(PathBuf::from("/srv/inbox")));
        assert_eq!(cfg.mesh.fetch.inline_max_bytes, DEFAULT_INLINE_MAX_BYTES);

        let serialized = serde_yaml::to_string(&MeshFetch::default()).unwrap();
        assert!(serialized.contains("inbox_dir: null"), "{serialized}");
        assert!(serialized.contains("max_bytes: 4194304\n"), "{serialized}");
        let null: Config = serde_yaml::from_str("mesh:\n  fetch:\n    inbox_dir: null\n").unwrap();
        assert_eq!(null.mesh.fetch, MeshFetch::default());
    }

    #[test]
    fn render_mesh_info_marks_a_zero_cost_ceiling_as_off() {
        let info = render_mesh_info(&MeshConfig::default());
        assert!(
            info.contains("  peer_max_cost_usd_per_hour            0 (off)\n"),
            "{info}"
        );
        let priced = MeshConfig {
            peer_max_cost_usd_per_hour: 1.5,
            ..Default::default()
        };
        let info = render_mesh_info(&priced);
        assert!(
            info.contains("  peer_max_cost_usd_per_hour            1.5\n"),
            "{info}"
        );
    }

    #[test]
    fn render_mesh_info_marks_a_zero_peer_budget_as_unlimited() {
        let info = render_mesh_info(&MeshConfig::default());
        assert!(
            info.contains("  peer_max_concurrent                   1\n"),
            "{info}"
        );
        assert!(
            info.contains("  peer_max_messages_per_hour            60\n"),
            "{info}"
        );
        assert!(
            info.contains("  peer_max_tokens_per_hour              100000\n"),
            "{info}"
        );
        let unlimited = MeshConfig {
            peer_max_concurrent: 0,
            peer_max_messages_per_hour: 0,
            peer_max_tokens_per_hour: 0,
            steering: SteeringConfig {
                max_per_hour: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let info = render_mesh_info(&unlimited);
        for key in [
            "peer_max_concurrent",
            "peer_max_messages_per_hour",
            "peer_max_tokens_per_hour",
            "steering.max_per_hour",
        ] {
            let row = format!("  {key:<MESH_INFO_LABEL_WIDTH$}0 (unlimited)\n");
            assert!(info.contains(&row), "{key}: {info}");
        }
    }

    #[test]
    fn render_mesh_info_marks_a_zero_sync_interval_as_manual() {
        let info = render_mesh_info(&MeshConfig::default());
        assert!(
            info.contains("  propagation_sync_interval_secs        300\n"),
            "{info}"
        );
        let manual = MeshConfig {
            propagation_sync_interval_secs: 0,
            ..Default::default()
        };
        let info = render_mesh_info(&manual);
        assert!(
            info.contains("  propagation_sync_interval_secs        0 (manual)\n"),
            "{info}"
        );
    }

    #[test]
    fn render_mesh_info_shows_unset_timers_as_null_and_set_ones_in_seconds() {
        let info = render_mesh_info(&MeshConfig::default());
        assert!(
            info.contains("  request_timeout_secs                  null\n"),
            "{info}"
        );
        assert!(
            info.contains("  link_timeout_secs                     null\n"),
            "{info}"
        );
        let raised = MeshConfig {
            request_timeout_secs: Some(90),
            link_timeout_secs: Some(45),
            ..Default::default()
        };
        let info = render_mesh_info(&raised);
        assert!(
            info.contains("  request_timeout_secs                  90\n"),
            "{info}"
        );
        assert!(
            info.contains("  link_timeout_secs                     45\n"),
            "{info}"
        );
    }

    #[test]
    fn render_mesh_info_marks_the_sync_interval_off_while_announce_is_false() {
        let quiet = MeshConfig {
            announce: false,
            ..Default::default()
        };
        let info = render_mesh_info(&quiet);
        assert!(
            info.contains("  propagation_sync_interval_secs        300 (off: announce is false)\n"),
            "{info}"
        );
        let manual_and_quiet = MeshConfig {
            announce: false,
            propagation_sync_interval_secs: 0,
            ..Default::default()
        };
        let info = render_mesh_info(&manual_and_quiet);
        assert!(
            info.contains("  propagation_sync_interval_secs        0 (manual)\n"),
            "{info}"
        );
    }

    #[test]
    fn render_mesh_info_lists_every_setting_in_order() {
        let mesh = MeshConfig {
            brief: MeshBrief::Manual,
            ..Default::default()
        };
        let info = render_mesh_info(&mesh);
        assert!(
            info.contains("  enabled                               false\n"),
            "{info}"
        );
        assert!(
            info.contains("  display_name                          null\n"),
            "{info}"
        );
        assert!(
            info.contains("  about                                 null\n"),
            "{info}"
        );
        assert!(
            info.contains("  share_session_name                    true\n"),
            "{info}"
        );
        assert!(
            info.contains("  person_name                           null\n"),
            "{info}"
        );
        assert!(
            info.contains("  brief                                 manual\n"),
            "{info}"
        );
        assert!(
            info.contains("  peer_max_tokens_per_hour              100000\n"),
            "{info}"
        );
        assert!(
            info.contains("  fetch.inline_max_bytes                65536\n"),
            "{info}"
        );
        assert!(
            info.ends_with(concat!(
                "  fetch.max_bytes                       4194304\n",
                "  fetch.inbox_dir                       null\n",
                "  rnsd.instance                         default\n",
                "  rnsd.port                             null\n",
                "  steering.enabled                      false\n",
                "  steering.max_per_hour                 6\n",
                "  steering.autonomous_turns             false\n",
                "  envoy_memory.enabled                  true\n",
                "  envoy_memory.max_sessions             256\n",
                "  envoy_memory.max_per_identity         16\n",
                "  envoy_memory.max_turns                40\n",
                "  envoy_memory.max_bytes                65536\n",
                "  envoy_memory.ttl_hours                168\n",
                "  envoy_memory.prune_unused_after_days  null\n",
            )),
            "{info}"
        );
    }

    /// Every row of the `mesh:` section starts its value in one column, the one the
    /// longest key leaves two spaces after, so the longest key's row lines up too.
    #[test]
    fn render_mesh_info_starts_every_value_in_the_same_column() {
        let mesh = MeshConfig::default();
        let longest = mesh_settings_rows(&mesh)
            .iter()
            .map(|(name, _)| name.len())
            .max()
            .unwrap();
        assert_eq!(longest, "envoy_memory.prune_unused_after_days".len());
        let info = render_mesh_info(&mesh);
        for line in info.lines() {
            let name_end = 2 + line[2..].find(' ').unwrap_or(line.len() - 2);
            let value_at = name_end
                + line[name_end..]
                    .find(|c: char| c != ' ')
                    .unwrap_or_else(|| panic!("no value on {line:?}"));
            assert_eq!(value_at, 2 + longest + 2, "{line:?} in\n{info}");
        }
    }

    #[test]
    fn render_mesh_info_shows_a_configured_inbox_dir() {
        let mesh = MeshConfig {
            fetch: MeshFetch {
                inbox_dir: Some(PathBuf::from("/srv/inbox")),
                ..Default::default()
            },
            ..Default::default()
        };

        let info = render_mesh_info(&mesh);

        assert!(
            info.contains("  fetch.inbox_dir                       /srv/inbox\n"),
            "{info}"
        );
        assert!(
            info.ends_with(concat!(
                "  envoy_memory.ttl_hours                168\n",
                "  envoy_memory.prune_unused_after_days  null\n",
            )),
            "{info}"
        );
    }

    #[test]
    fn render_mesh_info_never_prints_the_digest_prompt_body() {
        let secret = "do not leak this";
        let mesh = MeshConfig {
            digest_prompt: Some(secret.into()),
            ..Default::default()
        };
        let info = render_mesh_info(&mesh);
        assert!(
            info.contains("  digest_prompt                         custom\n"),
            "{info}"
        );
        assert!(!info.contains(secret), "{info}");
        assert!(
            render_mesh_info(&MeshConfig::default())
                .contains("  digest_prompt                         default\n")
        );
        let blank = MeshConfig {
            digest_prompt: Some("  \n".into()),
            ..Default::default()
        };
        assert!(
            render_mesh_info(&blank).contains("  digest_prompt                         default\n"),
            "{}",
            render_mesh_info(&blank)
        );
    }

    #[test]
    fn mesh_config_has_no_platform_conditional_code() {
        let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("config");
        let production = crate::source_scan::module_text(&config, "mesh_config");
        assert!(
            production.contains("pub struct MeshConfig {"),
            "the scan does not reach the MeshConfig declaration"
        );
        for marker in [
            "cfg(target_os",
            "cfg(unix",
            "cfg(windows",
            "cfg!(",
            "target_family",
        ] {
            assert_eq!(
                production.matches(marker).count(),
                0,
                "the mesh_config module's production code must be platform-neutral, but it spells {marker}"
            );
        }
    }
}
