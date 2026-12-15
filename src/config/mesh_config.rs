use super::paths;
use crate::mesh::LocalEndpoint;
use crate::mesh::card::{ABOUT_MAX_CHARS, NAME_MAX_CHARS};
use crate::mesh::message::PEER_REQUEST_TIMEOUT;
use crate::mesh::request::DEFAULT_LINK_TIMEOUT;
use anyhow::{Result, bail};
use rns_transport::hash::AddressHash;
use serde::{Deserialize, Serialize};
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
pub const DEFAULT_ENVOY_MEMORY_MAX_SESSIONS: u64 = 256;
pub const DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY: u64 = 16;
pub const DEFAULT_ENVOY_MEMORY_MAX_TURNS: u64 = 40;
pub const DEFAULT_ENVOY_MEMORY_MAX_BYTES: u64 = 65536;
pub const DEFAULT_ENVOY_MEMORY_TTL_HOURS: u64 = 168;
/// The loopback TCP port rnsd's shared instance listens on when a `local` entry names none.
pub const DEFAULT_LOCAL_RNSD_PORT: u16 = 37428;
/// The rnsd instance whose abstract socket a `local` entry dials when it names none.
pub const DEFAULT_LOCAL_RNSD_INSTANCE: &str = "default";
/// The refusal for a `local` entry that names a host.
pub(crate) const LOCAL_TAKES_NO_HOST: &str =
    "type 'local' takes no host; use port and instance to pick the local rnsd";
/// The refusal for a `local` entry whose `instance` is blank.
pub(crate) const LOCAL_EMPTY_INSTANCE: &str =
    "type 'local' requires a non-empty instance when one is given";
/// The refusal for a second `local` entry in `mesh.interfaces`.
pub(crate) const LOCAL_LISTED_TWICE: &str = "mesh.interfaces lists local more than once; only one shared-instance client can be attached per process";
/// Width of the label column in the `mesh:` section of `.info`: the longest key,
/// `envoy_memory.prune_unused_after_days`, and the two spaces after it, so every value
/// starts in one column.
const MESH_INFO_LABEL_WIDTH: usize = 38;

pub(crate) const MESH_DIGEST_PROMPT: &str = r#"The session above may be shared with a trusted collaborator's Coyote instance. Write a digest of it that lets that collaborator understand what is happening here without reading the transcript.

Cover, when present:
- What is being worked on and its current state.
- Decisions made and the reasons behind them.
- Names and interfaces that were chosen: types, functions, commands, config keys, endpoints, file paths.
- Open questions and anything a collaborator is likely to ask about.

Omit secrets, credentials, tokens, API keys, file contents, and anything the user marked private or asked not to share. Refer to files by path only.

Be dense and factual; prefer bullet points; no preamble or commentary before or after the digest. Keep it under roughly 200 words."#;

/// The `mesh:` block of config.yaml: how this Coyote joins and behaves on the Coyote Mesh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshConfig {
    pub enabled: bool,
    pub announce: bool,
    pub display_name: Option<String>,
    pub display_name_on_public: bool,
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
    pub interfaces: Vec<MeshInterface>,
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
    pub envoy_memory: EnvoyMemoryConfig,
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
            display_name_on_public: false,
            about: None,
            share_session_name: true,
            person_name: None,
            interfaces: vec![MeshInterface::Local {
                port: None,
                instance: None,
            }],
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
            envoy_memory: EnvoyMemoryConfig::default(),
        }
    }
}

impl MeshConfig {
    pub fn interfaces(&self) -> &[MeshInterface] {
        &self.interfaces
    }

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
        if self.interfaces.is_empty() {
            bail!(
                "mesh.interfaces is empty; list at least one interface (the default is a single {{type: local}} entry, the local rnsd)"
            );
        }
        let lan_count = self
            .interfaces
            .iter()
            .filter(|interface| **interface == MeshInterface::Lan)
            .count();
        if lan_count > 1 {
            bail!(
                "mesh.interfaces lists lan more than once; only one lan interface can be bound per process"
            );
        }
        let local_count = self
            .interfaces
            .iter()
            .filter(|interface| matches!(interface, MeshInterface::Local { .. }))
            .count();
        if local_count > 1 {
            bail!(LOCAL_LISTED_TWICE);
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
            if hash.len() != 32 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!(
                    "mesh.propagation_nodes[{i}] is '{hash}', which is not a propagation node hash; use the 32 hex characters of the node's destination hash, as .mesh config show lists them"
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
        Ok(())
    }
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

/// One entry of `mesh.interfaces`. Exactly what is listed is joined; there is no fallback between kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawMeshInterface", into = "RawMeshInterface")]
pub enum MeshInterface {
    Lan,
    /// A shared-instance client of the host's rnsd; `LocalEndpoint` says where it dials.
    Local {
        port: Option<u16>,
        instance: Option<String>,
    },
    Private {
        host: String,
        port: u16,
    },
    Public {
        host: String,
        port: u16,
    },
}

impl fmt::Display for MeshInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lan => f.write_str("lan"),
            Self::Local { port, instance } => write!(
                f,
                "local rnsd at {}",
                LocalEndpoint::of(*port, instance.as_deref())
            ),
            Self::Private { host, port } => write!(f, "private {host}:{port}"),
            Self::Public { host, port } => write!(f, "public {host}:{port} (world-visible)"),
        }
    }
}

impl MeshInterface {
    pub fn kind(&self) -> InterfaceKind {
        match self {
            Self::Lan => InterfaceKind::Lan,
            Self::Local { .. } => InterfaceKind::Local,
            Self::Private { .. } => InterfaceKind::Private,
            Self::Public { .. } => InterfaceKind::Public,
        }
    }
}

/// Which kind of `mesh.interfaces` entry an interface is, without its endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceKind {
    Lan,
    Local,
    Private,
    Public,
}

impl InterfaceKind {
    /// The entry's `type` word, as status lines, labels and hook env print it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::Local => "local",
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a mapping like {type: local}, {type: lan} or {type: private, host: relay.example.com, port: 4242}"
)]
struct RawMeshInterface {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance: Option<String>,
}

impl TryFrom<RawMeshInterface> for MeshInterface {
    type Error = anyhow::Error;

    fn try_from(raw: RawMeshInterface) -> Result<Self> {
        let RawMeshInterface {
            kind,
            host,
            port,
            instance,
        } = raw;
        if instance.is_some() && kind != "local" {
            bail!("type '{kind}' takes no instance; only type 'local' names an rnsd instance");
        }
        match kind.as_str() {
            "lan" => {
                if host.is_some() || port.is_some() {
                    bail!(
                        "type 'lan' takes no host or port; use 'private' or 'public' to attach to a relay"
                    );
                }
                Ok(Self::Lan)
            }
            "local" => {
                if host.is_some() {
                    bail!(LOCAL_TAKES_NO_HOST);
                }
                if port == Some(0) {
                    bail!("port 0 is out of range; use 1-65535");
                }
                let instance = instance.map(|name| name.trim().to_owned());
                if instance.as_deref().is_some_and(str::is_empty) {
                    bail!(LOCAL_EMPTY_INSTANCE);
                }
                Ok(Self::Local { port, instance })
            }
            "private" | "public" => {
                let (Some(host), Some(port)) = (host, port) else {
                    bail!("type '{kind}' requires both host and port");
                };
                if host.trim().is_empty() {
                    bail!("type '{kind}' requires a non-empty host");
                }
                if port == 0 {
                    bail!("port 0 is out of range; use 1-65535");
                }
                Ok(if kind == "private" {
                    Self::Private { host, port }
                } else {
                    Self::Public { host, port }
                })
            }
            "auto" => bail!(
                "type 'auto' was removed and is no longer valid; use 'lan' for link-local discovery (the likely intent), or 'private'/'public' with host and port for a relay"
            ),
            other => bail!("unknown type '{other}'; valid values are lan, local, private, public"),
        }
    }
}

impl From<MeshInterface> for RawMeshInterface {
    fn from(interface: MeshInterface) -> Self {
        match interface {
            MeshInterface::Lan => Self {
                kind: "lan".into(),
                host: None,
                port: None,
                instance: None,
            },
            MeshInterface::Local { port, instance } => Self {
                kind: "local".into(),
                host: None,
                port,
                instance,
            },
            MeshInterface::Private { host, port } => Self {
                kind: "private".into(),
                host: Some(host),
                port: Some(port),
                instance: None,
            },
            MeshInterface::Public { host, port } => Self {
                kind: "public".into(),
                host: Some(host),
                port: Some(port),
                instance: None,
            },
        }
    }
}

/// The `mesh:` section of `.info`, one row per setting. The digest prompt body is never printed.
pub fn render_mesh_info(mesh: &MeshConfig) -> String {
    mesh_settings_rows(mesh, true)
        .into_iter()
        .map(|(name, value)| {
            let width = MESH_INFO_LABEL_WIDTH.max(name.len() + 2);
            format!("  {name:<width$}{value}\n")
        })
        .collect()
}

/// Every setting of the `mesh:` section as a `(name, value)` row, the configured
/// `interfaces[i]` rows optional: `.mesh info` leaves them out while a node is on, since
/// the node's own rows then list every interface under the same names with its state.
pub fn mesh_settings_rows(mesh: &MeshConfig, with_interfaces: bool) -> Vec<(String, String)> {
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
    row(
        "display_name_on_public",
        mesh.display_name_on_public.to_string(),
    );
    row("about", super::format_option_value(&mesh.about));
    row("share_session_name", mesh.share_session_name.to_string());
    row("person_name", super::format_option_value(&mesh.person_name));
    if with_interfaces {
        for (i, interface) in mesh.interfaces.iter().enumerate() {
            row(&format!("interfaces[{i}]"), interface.to_string());
        }
    }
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

    fn interface_error(yaml: &str) -> String {
        serde_yaml::from_str::<Config>(yaml)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn each_interface_kind_prints_its_type_word() {
        assert_eq!(
            [
                InterfaceKind::Lan,
                InterfaceKind::Local,
                InterfaceKind::Private,
                InterfaceKind::Public,
            ]
            .map(InterfaceKind::as_str),
            ["lan", "local", "private", "public"]
        );
    }

    #[test]
    fn each_mesh_interface_has_its_kind() {
        let host = "relay.example.net".to_string();
        assert_eq!(MeshInterface::Lan.kind(), InterfaceKind::Lan);
        assert_eq!(
            MeshInterface::Local {
                port: Some(37428),
                instance: Some("team".to_string()),
            }
            .kind(),
            InterfaceKind::Local
        );
        assert_eq!(
            MeshInterface::Private {
                host: host.clone(),
                port: 4242,
            }
            .kind(),
            InterfaceKind::Private
        );
        assert_eq!(
            MeshInterface::Public { host, port: 4242 }.kind(),
            InterfaceKind::Public
        );
    }

    #[test]
    fn mesh_defaults_match_documented_values() {
        let mesh = MeshConfig::default();
        assert!(!mesh.enabled);
        assert!(mesh.announce);
        assert_eq!(mesh.display_name, None);
        assert!(!mesh.display_name_on_public);
        assert_eq!(mesh.about, None);
        assert!(
            mesh.share_session_name,
            "Coyote shares the session name by default, departing on purpose from the SCOPE spec's default of off; the config template, this key's doc and the wiki say so"
        );
        assert_eq!(mesh.person_name, None);
        assert_eq!(
            mesh.interfaces,
            vec![MeshInterface::Local {
                port: None,
                instance: None
            }]
        );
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
        assert!(mesh.envoy_memory.enabled);
        assert_eq!(mesh.envoy_memory.max_sessions, 256);
        assert_eq!(mesh.envoy_memory.max_per_identity, 16);
        assert_eq!(mesh.envoy_memory.max_turns, 40);
        assert_eq!(mesh.envoy_memory.max_bytes, 65_536);
        assert_eq!(mesh.envoy_memory.ttl_hours, 168);
        assert_eq!(DEFAULT_INLINE_MAX_BYTES, 65_536);
        assert_eq!(MAX_INLINE_FILE_TOTAL, 98_304);
        assert_eq!(DEFAULT_FETCH_MAX_BYTES, 4_194_304);
        assert_eq!(MAX_FETCH_FILE_BYTES, 4_194_304);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_SESSIONS, 256);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY, 16);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_TURNS, 40);
        assert_eq!(DEFAULT_ENVOY_MEMORY_MAX_BYTES, 65_536);
        assert_eq!(DEFAULT_ENVOY_MEMORY_TTL_HOURS, 168);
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
            "mesh.rnsd.instance is blank; name the rnsd instance or leave it unset for the default"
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
    fn mesh_interfaces_lists_exactly_what_was_configured() {
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  interfaces:\n    - {type: private, host: h, port: 1}\n")
                .unwrap();
        assert_eq!(
            cfg.mesh.interfaces(),
            &[MeshInterface::Private {
                host: "h".into(),
                port: 1
            }]
        );
    }

    #[test]
    fn mesh_interface_lan_parses_without_host_or_port() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  interfaces:\n    - type: lan\n").unwrap();
        assert_eq!(cfg.mesh.interfaces(), &[MeshInterface::Lan]);
    }

    #[test]
    fn mesh_interface_local_parses_with_or_without_port_and_instance() {
        let cfg: Config =
            serde_yaml::from_str("mesh:\n  interfaces:\n    - type: local\n").unwrap();
        assert_eq!(
            cfg.mesh.interfaces(),
            &[MeshInterface::Local {
                port: None,
                instance: None
            }]
        );
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  interfaces:\n    - type: local\n      port: 37429\n      instance: lab\n",
        )
        .unwrap();
        assert_eq!(
            cfg.mesh.interfaces(),
            &[MeshInterface::Local {
                port: Some(37429),
                instance: Some("lab".into())
            }]
        );
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  interfaces:\n    - type: local\n      instance: '  lab '\n",
        )
        .unwrap();
        assert_eq!(
            cfg.mesh.interfaces(),
            &[MeshInterface::Local {
                port: None,
                instance: Some("lab".into())
            }],
            "the instance is stored trimmed"
        );
    }

    #[test]
    fn mesh_interface_local_refuses_a_host_port_zero_and_a_blank_instance() {
        let err =
            interface_error("mesh:\n  interfaces:\n    - type: local\n      host: 127.0.0.1\n");
        assert!(
            err.contains(
                "type 'local' takes no host; use port and instance to pick the local rnsd"
            ),
            "{err}"
        );
        let err = interface_error("mesh:\n  interfaces:\n    - type: local\n      port: 0\n");
        assert!(err.contains("port 0 is out of range"), "{err}");
        let err = interface_error("mesh:\n  interfaces:\n    - type: local\n      instance: ' '\n");
        assert!(
            err.contains("type 'local' requires a non-empty instance"),
            "{err}"
        );
        let err = interface_error(
            "mesh:\n  interfaces:\n    - type: private\n      host: h\n      port: 1\n      instance: lab\n",
        );
        assert!(err.contains("type 'private' takes no instance"), "{err}");
    }

    #[test]
    fn mesh_interface_local_round_trips_through_serde_with_and_without_overrides() {
        let mesh = MeshConfig {
            interfaces: vec![
                MeshInterface::Local {
                    port: None,
                    instance: None,
                },
                MeshInterface::Local {
                    port: Some(37429),
                    instance: Some("lab".into()),
                },
            ],
            ..Default::default()
        };
        let yaml = serde_yaml::to_string(&mesh).unwrap();
        assert!(yaml.contains("type: local\n"), "{yaml}");
        assert!(!yaml.contains("host"), "{yaml}");
        let parsed: MeshConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, mesh);
    }

    /// The config row carries the same endpoint text as the node label.
    #[test]
    fn mesh_interface_local_displays_the_rnsd_endpoint() {
        let shown = MeshInterface::Local {
            port: None,
            instance: None,
        }
        .to_string();
        assert_eq!(
            shown,
            format!("local rnsd at {}", LocalEndpoint::of(None, None))
        );
        assert!(
            shown == "local rnsd at @rns/default" || shown == "local rnsd at 127.0.0.1:37428",
            "{shown}"
        );
        assert_eq!(
            MeshInterface::Local {
                port: Some(37429),
                instance: Some("lab".into()),
            }
            .to_string(),
            format!(
                "local rnsd at {}",
                LocalEndpoint::of(Some(37429), Some("lab"))
            )
        );
    }

    #[test]
    fn mesh_interface_public_parses_with_host_and_port() {
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  interfaces:\n    - type: public\n      host: node.example.com\n      port: 4242\n",
        )
        .unwrap();
        assert_eq!(
            cfg.mesh.interfaces(),
            &[MeshInterface::Public {
                host: "node.example.com".into(),
                port: 4242
            }]
        );
    }

    #[test]
    fn mesh_interface_round_trips_through_serde() {
        let mesh = MeshConfig {
            interfaces: vec![
                MeshInterface::Lan,
                MeshInterface::Private {
                    host: "relay.example.com".into(),
                    port: 4242,
                },
            ],
            ..Default::default()
        };
        let yaml = serde_yaml::to_string(&mesh).unwrap();
        let parsed: MeshConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, mesh);
    }

    #[test]
    fn mesh_interface_rejects_removed_auto_type() {
        let err = interface_error("mesh:\n  interfaces:\n    - type: auto\n");
        assert!(
            err.contains("type 'auto' was removed and is no longer valid"),
            "{err}"
        );
        assert!(err.contains("use 'lan' for link-local discovery"), "{err}");
    }

    #[test]
    fn disabled_block_with_bad_interface_is_refused_at_parse() {
        let err = interface_error(
            "mesh:\n  enabled: false\n  interfaces:\n    - type: private\n      host: relay.example.com\n      port: 0\n",
        );
        assert!(err.contains("port 0 is out of range"), "{err}");
    }

    #[test]
    fn disabled_block_with_out_of_range_rate_limit_parses_and_validates() {
        let cfg: Config = serde_yaml::from_str(
            "mesh:\n  enabled: false\n  interfaces: []\n  request_timeout_secs: 1\n  knock_retention_hours: 0\n",
        )
        .unwrap();
        assert!(!cfg.mesh.enabled);
        assert_eq!(cfg.mesh.request_timeout_secs, Some(1));
        cfg.mesh.validate(false).unwrap();
    }

    #[test]
    fn mesh_interface_rejects_unknown_type() {
        let err = interface_error("mesh:\n  interfaces:\n    - type: bluetooth\n");
        assert!(
            err.contains("unknown type 'bluetooth'; valid values are lan, local, private, public"),
            "{err}"
        );
    }

    #[test]
    fn mesh_interface_private_requires_host_and_port() {
        let err = interface_error("mesh:\n  interfaces:\n    - type: private\n      host: h\n");
        assert!(
            err.contains("type 'private' requires both host and port"),
            "{err}"
        );

        let err = interface_error("mesh:\n  interfaces:\n    - type: public\n      port: 4242\n");
        assert!(
            err.contains("type 'public' requires both host and port"),
            "{err}"
        );
    }

    #[test]
    fn mesh_interface_lan_rejects_host_or_port() {
        let err = interface_error("mesh:\n  interfaces:\n    - type: lan\n      host: h\n");
        assert!(err.contains("type 'lan' takes no host or port"), "{err}");

        let err = interface_error("mesh:\n  interfaces:\n    - type: lan\n      port: 4242\n");
        assert!(err.contains("type 'lan' takes no host or port"), "{err}");
    }

    #[test]
    fn mesh_interface_rejects_port_zero() {
        let err = interface_error(
            "mesh:\n  interfaces:\n    - type: private\n      host: h\n      port: 0\n",
        );
        assert!(err.contains("port 0 is out of range; use 1-65535"), "{err}");
    }

    #[test]
    fn mesh_interface_rejects_empty_host() {
        let err = interface_error(
            "mesh:\n  interfaces:\n    - type: private\n      host: \"\"\n      port: 4242\n",
        );
        assert!(
            err.contains("type 'private' requires a non-empty host"),
            "{err}"
        );

        let err = interface_error(
            "mesh:\n  interfaces:\n    - type: public\n      host: \"   \"\n      port: 4242\n",
        );
        assert!(
            err.contains("type 'public' requires a non-empty host"),
            "{err}"
        );
    }

    #[test]
    fn mesh_interface_error_carries_the_path_once() {
        let err = Config::load_from_str("mesh:\n  interfaces:\n    - type: auto\n").unwrap_err();
        let err = format!("{err:#}");
        assert_eq!(err.matches("mesh.interfaces").count(), 1, "{err}");
    }

    #[test]
    fn mesh_interface_bare_string_error_shows_the_expected_shape() {
        let err = interface_error("mesh:\n  interfaces:\n    - lan\n");
        assert!(err.contains("{type: lan}"), "{err}");
        assert!(!err.contains("RawMeshInterface"), "{err}");
    }

    #[test]
    fn mesh_interface_rejects_unknown_field() {
        let err = interface_error(
            "mesh:\n  interfaces:\n    - type: private\n      hots: h\n      port: 4242\n",
        );
        assert!(err.contains("hots"), "{err}");
    }

    #[test]
    fn mesh_brief_parses_lowercase_and_displays_lowercase() {
        let cfg: Config = serde_yaml::from_str("mesh:\n  brief: manual\n").unwrap();
        assert_eq!(cfg.mesh.brief, MeshBrief::Manual);
        assert_eq!(MeshBrief::Manual.to_string(), "manual");
        assert_eq!(MeshBrief::Off.to_string(), "off");
        let err = interface_error("mesh:\n  brief: sometimes\n");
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
            interfaces: vec![],
            request_timeout_secs: Some(1),
            ..Default::default()
        };
        mesh.validate(false).unwrap();
    }

    #[test]
    fn validate_rejects_empty_interfaces_when_enabled() {
        let mesh = MeshConfig {
            enabled: true,
            interfaces: vec![],
            ..Default::default()
        };
        let err = mesh.validate(true).unwrap_err().to_string();
        assert!(err.contains("mesh.interfaces is empty"), "{err}");
        assert!(err.contains("{type: local}"), "{err}");
    }

    #[test]
    fn validate_rejects_duplicate_lan_interfaces() {
        let mesh = MeshConfig {
            enabled: true,
            interfaces: vec![MeshInterface::Lan, MeshInterface::Lan],
            ..Default::default()
        };
        let err = mesh.validate(true).unwrap_err().to_string();
        assert!(
            err.contains("mesh.interfaces lists lan more than once"),
            "{err}"
        );
        assert!(
            err.contains("only one lan interface can be bound per process"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_duplicate_local_interfaces() {
        let mesh = MeshConfig {
            enabled: true,
            interfaces: vec![
                MeshInterface::Local {
                    port: None,
                    instance: None,
                },
                MeshInterface::Local {
                    port: Some(37429),
                    instance: Some("lab".into()),
                },
            ],
            ..Default::default()
        };
        let err = mesh.validate(true).unwrap_err().to_string();
        assert!(
            err.contains("mesh.interfaces lists local more than once"),
            "{err}"
        );
        assert!(
            err.contains("only one shared-instance client can be attached per process"),
            "{err}"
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
        let enabled = "mesh:\n  enabled: true\n  interfaces:\n    - {type: private, host: relay, port: 4242}\n";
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
                    "mesh.propagation_nodes[2] is '{bad}', which is not a propagation node hash; use the 32 hex characters of the node's destination hash, as .mesh config show lists them"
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
        let enabled = "mesh:\n  enabled: true\n  interfaces:\n    - {type: private, host: relay, port: 4242}\n";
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
            ..Default::default()
        };
        let info = render_mesh_info(&unlimited);
        for key in [
            "peer_max_concurrent",
            "peer_max_messages_per_hour",
            "peer_max_tokens_per_hour",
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
    fn render_mesh_info_distinguishes_private_and_public_interfaces() {
        let mesh = MeshConfig {
            interfaces: vec![
                MeshInterface::Private {
                    host: "relay.example.com".into(),
                    port: 4242,
                },
                MeshInterface::Public {
                    host: "node.example.com".into(),
                    port: 4242,
                },
            ],
            brief: MeshBrief::Manual,
            ..Default::default()
        };
        let info = render_mesh_info(&mesh);
        assert!(
            info.contains(
                "  interfaces[0]                         private relay.example.com:4242\n"
            ),
            "{info}"
        );
        assert!(
            info.contains(
                "  interfaces[1]                         public node.example.com:4242 (world-visible)\n"
            ),
            "{info}"
        );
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
        let mesh = MeshConfig {
            interfaces: vec![MeshInterface::Lan],
            ..Default::default()
        };
        let longest = mesh_settings_rows(&mesh, true)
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
    fn mesh_settings_rows_without_interfaces_drops_only_the_interface_rows() {
        let mesh = MeshConfig {
            interfaces: vec![
                MeshInterface::Lan,
                MeshInterface::Private {
                    host: "relay.example.com".into(),
                    port: 4242,
                },
                MeshInterface::Public {
                    host: "node.example.com".into(),
                    port: 4242,
                },
            ],
            ..Default::default()
        };
        let with_interfaces = mesh_settings_rows(&mesh, true);
        let without: Vec<(String, String)> = with_interfaces
            .iter()
            .filter(|(name, _)| !name.starts_with("interfaces["))
            .cloned()
            .collect();
        assert_eq!(with_interfaces.len(), without.len() + 3);
        assert_eq!(mesh_settings_rows(&mesh, false), without);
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
