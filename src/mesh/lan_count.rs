//! How many other hosts the local rnsd's AutoInterfaces reach, for `.mesh status`, and
//! whether the local rnsd sits on a TCP relay, for the silent-LAN note under an empty
//! result. The rnsd is asked over the RPC listener its shared instance opens, as
//! rnstatus asks it, and its AutoInterfaces are summed; the same answer says whether it
//! sits on a TCP relay.

use crate::mesh::platform::Platform;
use crate::mesh::redact_hashes;
use async_trait::async_trait;
use log::debug;
use rns_transport::transport::shared_instance_rpc::{self, RpcEndpoint, RpcError, RpcKey};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::sleep;

/// Budget for one stats call, connect and handshake included.
const RPC_BUDGET: Duration = Duration::from_secs(5);
/// Budget for the one call a command waiting on the count makes.
pub(crate) const QUICK_RPC_BUDGET: Duration = Duration::from_secs(2);
/// Calls one read makes before it leaves the count unknown for that read.
const RPC_ATTEMPTS: u32 = 3;
const RPC_RETRY_WAIT: Duration = Duration::from_secs(1);
/// rnsd's `instance_control_port` when its config sets none.
const DEFAULT_CONTROL_PORT: u16 = 37429;
/// The class rnsd names an AutoInterface by. The per-host interfaces it spawns report
/// another class, so only the parent entries are counted.
const AUTO_INTERFACE_KIND: &str = "AutoInterface";
/// The class rnsd names an outbound TCP connection by, a relay it dials. A TCP server
/// spawns one of these per client that dialled it, with a parent interface: those are
/// the server's clients, not relays this rnsd reaches, and are left out.
const TCP_CLIENT_INTERFACE_KIND: &str = "TCPClientInterface";
/// The class rnsd names an outbound Backbone connection by, a relay it dials as well.
const BACKBONE_CLIENT_INTERFACE_KIND: &str = "BackboneClientInterface";

/// Whether `entry` is an upstream connection of rnsd: a TCP or Backbone client it
/// dialled itself, not one a server of its own spawned for a client that dialled in.
fn is_upstream(entry: &InterfaceHosts) -> bool {
    matches!(
        entry.kind.as_str(),
        TCP_CLIENT_INTERFACE_KIND | BACKBONE_CLIENT_INTERFACE_KIND
    ) && !entry.spawned
}
/// The system-wide config dir rnsd and scripts/mesh-relay.sh look in first.
const ETC_CONFIG_DIR: &str = "/etc/reticulum";

/// What the local rnsd's AutoInterfaces read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanReading {
    /// Other hosts their discovery currently holds.
    Count(u64),
    /// The count could not be read this time.
    Unknown,
}

/// What a quick read did: skipped its call while another read was asking rnsd, or made
/// one that reached rnsd or did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuickRead {
    Skipped,
    Reached,
    Failed,
}

/// What one fresh call to rnsd's RPC said about the service: it answered, it went
/// silent (a timeout or a dropped connection), or it was not asked because there is no
/// usable target or the call failed some other way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    Answered,
    Silent,
    NotAsked,
}

/// One read of the local rnsd: its AutoInterfaces' summed count, `None` when it runs
/// none, and whether any of its TCP client interfaces is online.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RnsdReading {
    pub lan: Option<LanReading>,
    pub relay_online: bool,
}

impl RnsdReading {
    const UNKNOWN: Self = Self {
        lan: Some(LanReading::Unknown),
        relay_online: false,
    };

    /// The hosts the AutoInterfaces reach; `None` when the rnsd runs none or the count
    /// could not be read.
    pub(crate) fn hosts(&self) -> Option<u64> {
        match self.lan {
            Some(LanReading::Count(hosts)) => Some(hosts),
            Some(LanReading::Unknown) | None => None,
        }
    }
}

/// How hard one read of the local rnsd tries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadEffort {
    /// The silent-LAN check: every attempt, each on the full budget, waiting its turn.
    Patient,
    /// A command the user waits on: one call on a short budget, or the last count read
    /// when another read is asking rnsd at that moment.
    Quick,
}

/// The local rnsd's reading when `rnsd` is set; with none, no AutoInterface and no relay.
pub(crate) async fn lan_reading(rnsd: Option<&RnsdLanReader>, effort: ReadEffort) -> RnsdReading {
    match (rnsd, effort) {
        (None, _) => RnsdReading::default(),
        (Some(reader), ReadEffort::Patient) => reader.read().await,
        (Some(reader), ReadEffort::Quick) => reader.read_quick().await,
    }
}

/// Where the local rnsd's config dir is. `dir_override` is for unit tests, which point it
/// at an rnsd of their own; it is never read from the user's config.
#[derive(Debug, Clone, Default)]
pub(crate) struct RnsdLocator {
    pub dir_override: Option<PathBuf>,
}

/// Read by a debug build only, for the integration tests that run the real binary: the
/// rnsd config dir to use in place of `/etc/reticulum` and the home dir, so a test never
/// reads the developer's own rnsd. A release build never reads it.
#[cfg(debug_assertions)]
pub(crate) const TEST_RNSD_CONFIG_DIR_ENV: &str = "COYOTE_TEST_RNSD_CONFIG_DIR";

impl RnsdLocator {
    pub(crate) fn config_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.dir_override {
            return Some(dir.clone());
        }
        if let Some(dir) = test_config_dir() {
            return Some(dir);
        }
        // A test that names no rnsd of its own never reads the developer's.
        if cfg!(test) {
            return None;
        }
        dirs::home_dir().map(|home| default_config_dir(Path::new(ETC_CONFIG_DIR), &home))
    }
}

#[cfg(debug_assertions)]
fn test_config_dir() -> Option<PathBuf> {
    std::env::var_os(TEST_RNSD_CONFIG_DIR_ENV).map(PathBuf::from)
}

#[cfg(not(debug_assertions))]
fn test_config_dir() -> Option<PathBuf> {
    None
}

/// The order rnsd and scripts/mesh-relay.sh look in: `etc` when it holds a `config`,
/// then `~/.config/reticulum` when that does, else `~/.reticulum`.
fn default_config_dir(etc: &Path, home: &Path) -> PathBuf {
    if etc.join("config").is_file() {
        return etc.to_path_buf();
    }
    let user = home.join(".config").join("reticulum");
    if user.join("config").is_file() {
        return user;
    }
    home.join(".reticulum")
}

/// The `[reticulum]` keys that say where rnsd's RPC listener is and what key it takes.
#[derive(Debug, Default, PartialEq, Eq)]
struct RnsdSettings {
    rpc_key: Option<String>,
    control_port: Option<u16>,
    /// `shared_instance_type = tcp`, which keeps the listener on TCP where rnsd would
    /// otherwise use an abstract socket.
    tcp_instance: bool,
}

/// Reads the keys `RnsdSettings` holds from an rnsd config, ConfigObj style: `[section]`
/// headers, `[[subsection]]` headers whose keys belong to the subsection, `key = value`
/// lines and `#` comments.
fn parse_settings(config: &str) -> RnsdSettings {
    let mut settings = RnsdSettings::default();
    let mut in_reticulum = false;
    for line in config.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_reticulum = !line.starts_with("[[")
                && line.trim_start_matches('[').trim_end_matches(']').trim() == "reticulum";
            continue;
        }
        if !in_reticulum {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "rpc_key" => settings.rpc_key = Some(value.to_string()),
            "instance_control_port" => settings.control_port = value.parse().ok(),
            "shared_instance_type" => settings.tcp_instance = value.eq_ignore_ascii_case("tcp"),
            _ => {}
        }
    }
    settings
}

/// Where rnsd's RPC listener is. rnsd binds the abstract socket `rns/<instance>/rpc` on
/// Linux and Android unless its shared instance is `tcp`, and loopback TCP on its
/// control port everywhere else.
fn rpc_endpoint(abstract_sockets: bool, settings: &RnsdSettings, instance: &str) -> RpcEndpoint {
    if abstract_sockets && !settings.tcp_instance {
        return RpcEndpoint::for_instance(instance);
    }
    RpcEndpoint::Tcp(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        settings.control_port.unwrap_or(DEFAULT_CONTROL_PORT),
    )))
}

/// The endpoint and key for the rnsd configured in `dir`, or why it cannot be asked. A
/// dir without a `config` file runs on rnsd's defaults. The key is the configured
/// `rpc_key`, else the one rnsd derives from its transport identity; a missing identity
/// file is refused here so the key read never logs it as unreadable.
fn resolve_target(
    dir: &Path,
    instance: &str,
    abstract_sockets: bool,
) -> Result<(RpcEndpoint, RpcKey), String> {
    if !dir.is_dir() {
        return Err(format!(
            "no mesh service config directory at {}",
            dir.display()
        ));
    }
    let config = dir.join("config");
    let settings = fs::read_to_string(&config)
        .map(|text| parse_settings(&text))
        .unwrap_or_default();
    let key = match &settings.rpc_key {
        Some(hex) => RpcKey::from_hex(hex)
            .map_err(|err| format!("the rpc_key in {} is not usable: {err}", config.display()))?,
        None => {
            let identity = dir.join("storage").join("transport_identity");
            if !identity.is_file() {
                return Err(format!("no transport identity at {}", identity.display()));
            }
            RpcKey::from_transport_identity_file(&identity).map_err(|err| {
                format!(
                    "the transport identity at {} is not usable: {err}",
                    identity.display()
                )
            })?
        }
    };
    Ok((rpc_endpoint(abstract_sockets, &settings, instance), key))
}

/// The interface name (`Type[name]`), its config name, kind, host count and whether it is
/// up, of one entry of rnsd's stats, and whether a parent interface spawned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterfaceHosts {
    pub name: String,
    /// The name the interface's block has in rnsd's config, such as `Coyote: Hub`.
    pub short_name: String,
    pub kind: String,
    pub hosts: Option<u64>,
    pub online: bool,
    /// The entry carries a `parent_interface_name`: a server's child for one client.
    pub spawned: bool,
}

/// One of the local rnsd's TCP client interfaces, its upstream connections, by its
/// `Type[name]` and whether it was online at the read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RnsdTcpInterface {
    pub name: String,
    pub online: bool,
}

/// Where rnsd's interface stats come from: its RPC listener, or a test's script.
#[async_trait]
pub(crate) trait LanStatsSource: Send + Sync {
    async fn interface_hosts(
        &self,
        endpoint: &RpcEndpoint,
        key: &RpcKey,
        budget: Duration,
    ) -> Result<Vec<InterfaceHosts>, RpcError>;
}

struct SharedInstanceRpc;

/// Whether an rnsd stats entry names a parent interface (`parent_interface_name`, set by
/// rnsd for an interface a server spawned for one client).
fn has_parent_interface(raw: &rmpv::Value) -> bool {
    raw.as_map().is_some_and(|entries| {
        entries
            .iter()
            .any(|(key, value)| key.as_str() == Some("parent_interface_name") && !value.is_nil())
    })
}

#[async_trait]
impl LanStatsSource for SharedInstanceRpc {
    async fn interface_hosts(
        &self,
        endpoint: &RpcEndpoint,
        key: &RpcKey,
        budget: Duration,
    ) -> Result<Vec<InterfaceHosts>, RpcError> {
        let stats = shared_instance_rpc::interface_stats(endpoint, key, budget).await?;
        Ok(stats
            .interfaces
            .into_iter()
            .map(|stat| InterfaceHosts {
                spawned: has_parent_interface(&stat.raw),
                name: stat.name,
                short_name: stat.short_name,
                kind: stat.kind,
                hosts: stat.peers,
                online: stat.online,
            })
            .collect())
    }
}

enum RpcTarget {
    Unresolved,
    Ready {
        dir: PathBuf,
        endpoint: RpcEndpoint,
        key: RpcKey,
    },
    /// Asking again would fail the same way, so nothing is asked for the rest of the run.
    Unavailable,
}

/// The local rnsd's LAN host count. Reads are serialised on `target`, each opens one
/// connection per call, and the config is resolved on the first read rather than at
/// node start, by when rnsd has written its transport identity.
pub(crate) struct RnsdLanReader {
    locator: RnsdLocator,
    instance: String,
    source: Arc<dyn LanStatsSource>,
    retry_wait: Duration,
    target: Mutex<RpcTarget>,
    /// `target`'s endpoint and key once resolved, readable without waiting on a read
    /// that holds `target` across its calls; cleared when rnsd refuses the key.
    resolved: parking_lot::Mutex<Option<(RpcEndpoint, RpcKey)>>,
    /// What the latest read that reached rnsd returned, for a quick read that finds
    /// another read under way.
    last: parking_lot::Mutex<LastAnswer>,
}

/// The latest answer from rnsd, written as one so no reader sees half of it.
#[derive(Default)]
struct LastAnswer {
    reading: RnsdReading,
    /// The TCP client interfaces from the same answer as `reading`; `None` before any
    /// read reached rnsd.
    tcp: Option<Vec<RnsdTcpInterface>>,
    /// How many reads have reached rnsd, so a caller can tell its own read did.
    answered: u64,
}

impl RnsdLanReader {
    /// A reader for the rnsd whose shared instance is named `instance`, the `local`
    /// entry's.
    pub(crate) fn new(locator: RnsdLocator, instance: &str) -> Self {
        Self::with_source(
            locator,
            instance,
            Arc::new(SharedInstanceRpc),
            RPC_RETRY_WAIT,
        )
    }

    fn with_source(
        locator: RnsdLocator,
        instance: &str,
        source: Arc<dyn LanStatsSource>,
        retry_wait: Duration,
    ) -> Self {
        Self {
            locator,
            instance: instance.to_string(),
            source,
            retry_wait,
            target: Mutex::new(RpcTarget::Unresolved),
            resolved: parking_lot::Mutex::new(None),
            last: parking_lot::Mutex::new(LastAnswer::default()),
        }
    }

    /// The summed count of rnsd's AutoInterfaces, `None` when rnsd runs none, so it has
    /// no LAN to count, and whether a TCP client interface is online. A dial rnsd refuses
    /// because its listener is not bound yet, a timeout or a dropped connection is tried
    /// again `RPC_ATTEMPTS` times in all before this read is `Unknown` with no relay
    /// online; a key rnsd refuses, or a config that names none, makes every read of the
    /// run read so without a call, and is told once at debug.
    pub(crate) async fn read(&self) -> RnsdReading {
        self.read_with(ReadEffort::Patient).await
    }

    /// `read` for a command the user waits on: one call on `QUICK_RPC_BUDGET`, and the
    /// latest reading that reached rnsd without a call while another read is asking it
    /// (`UNKNOWN` when none has yet).
    pub(crate) async fn read_quick(&self) -> RnsdReading {
        self.read_quick_outcome().await.0
    }

    /// `read_quick`, saying whether it made a call and whether that call reached rnsd.
    pub(crate) async fn read_quick_outcome(&self) -> (RnsdReading, QuickRead) {
        let Ok(target) = self.target.try_lock() else {
            return (
                self.reading_seen().unwrap_or(RnsdReading::UNKNOWN),
                QuickRead::Skipped,
            );
        };
        let before = self.reads_answered();
        let reading = self.read_holding(target, ReadEffort::Quick).await;
        let reached = self.reads_answered() > before;
        (
            reading,
            if reached {
                QuickRead::Reached
            } else {
                QuickRead::Failed
            },
        )
    }

    async fn read_with(&self, effort: ReadEffort) -> RnsdReading {
        match effort {
            ReadEffort::Patient => {
                let target = self.target.lock().await;
                self.read_holding(target, effort).await
            }
            ReadEffort::Quick => self.read_quick().await,
        }
    }

    async fn read_holding(
        &self,
        mut target: tokio::sync::MutexGuard<'_, RpcTarget>,
        effort: ReadEffort,
    ) -> RnsdReading {
        let (attempts, budget) = match effort {
            ReadEffort::Patient => (RPC_ATTEMPTS, RPC_BUDGET),
            ReadEffort::Quick => (1, QUICK_RPC_BUDGET),
        };
        self.resolve(&mut target);
        let RpcTarget::Ready { dir, endpoint, key } = &*target else {
            return RnsdReading::UNKNOWN;
        };
        let mut attempt = 1;
        let err = loop {
            match self.source.interface_hosts(endpoint, key, budget).await {
                Ok(entries) => {
                    let reading = RnsdReading {
                        lan: auto_interface_hosts(&entries),
                        relay_online: entries
                            .iter()
                            .any(|entry| is_upstream(entry) && entry.online),
                    };
                    let tcp = Some(
                        entries
                            .into_iter()
                            .filter(is_upstream)
                            .map(|entry| RnsdTcpInterface {
                                name: entry.name,
                                online: entry.online,
                            })
                            .collect(),
                    );
                    let mut last = self.last.lock();
                    last.reading = reading;
                    last.tcp = tcp;
                    last.answered += 1;
                    return reading;
                }
                Err(err) if attempt < attempts && (retryable(&err) || not_listening_yet(&err)) => {
                    attempt += 1;
                    sleep(self.retry_wait).await;
                }
                Err(err) => break err,
            }
        };
        if refuses_for_the_run(&err) {
            tell_unavailable(&format!(
                "{err} at the mesh service configured in {}",
                dir.display()
            ));
            *target = RpcTarget::Unavailable;
            *self.resolved.lock() = None;
        } else {
            debug!(
                "Mesh read no LAN count from the rnsd configured in {} this time: {}",
                dir.display(),
                redact_hashes(&err.to_string())
            );
        }
        RnsdReading::UNKNOWN
    }

    /// Resolves rnsd's RPC endpoint and key on first use, as a read does.
    fn resolve(&self, target: &mut RpcTarget) {
        if !matches!(*target, RpcTarget::Unresolved) {
            return;
        }
        let dir = self.locator.config_dir();
        let resolved = dir
            .ok_or_else(|| "no home directory to look for the mesh service's config in".to_string())
            .and_then(|dir| {
                let abstract_sockets = Platform::current() == Platform::Linux;
                resolve_target(&dir, &self.instance, abstract_sockets)
                    .map(|(endpoint, key)| (dir, endpoint, key))
            });
        *target = match resolved {
            Ok((dir, endpoint, key)) => {
                *self.resolved.lock() = Some((endpoint.clone(), key.clone()));
                RpcTarget::Ready { dir, endpoint, key }
            }
            Err(reason) => {
                tell_unavailable(&reason);
                RpcTarget::Unavailable
            }
        };
    }

    /// rnsd's RPC endpoint and key, for the path calls: `None` when rnsd's config names
    /// none usable or rnsd refused the key for the run. Once resolved it never waits on
    /// a read under way.
    pub(crate) async fn rpc_target(&self) -> Option<(RpcEndpoint, RpcKey)> {
        if let Some(resolved) = self.resolved.lock().clone() {
            return Some(resolved);
        }
        let mut target = self.target.lock().await;
        self.resolve(&mut target);
        match &*target {
            RpcTarget::Ready { endpoint, key, .. } => Some((endpoint.clone(), key.clone())),
            RpcTarget::Unresolved | RpcTarget::Unavailable => None,
        }
    }

    /// Every interface rnsd runs, by its `Type[name]`, and whether it is online now: one
    /// call on `QUICK_RPC_BUDGET`, for a route check a failed link waits on. `None` when
    /// the call did not reach rnsd. Leaves the LAN reading alone.
    pub(crate) async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
        match self.fresh_interface_hosts().await {
            Ok(entries) => Some(entries),
            Err(Some(err)) => {
                debug!(
                    "Mesh could not read rnsd's interface states for a route check: {}",
                    redact_hashes(&err.to_string())
                );
                None
            }
            Err(None) => None,
        }
    }

    /// Whether rnsd's RPC answers one fresh call on `QUICK_RPC_BUDGET` now. Leaves the
    /// LAN reading and the resolved target alone, so a refused key is not told here.
    #[cfg_attr(not(test), expect(dead_code, reason = "the doctor will call this"))]
    pub(crate) async fn answer_probe(&self) -> Probe {
        match self.fresh_interface_hosts().await {
            Ok(_) => Probe::Answered,
            Err(None) => Probe::NotAsked,
            Err(Some(err)) => classify(&err),
        }
    }

    /// One call on `QUICK_RPC_BUDGET` that no read counts; `Err(None)` when there is no
    /// target to call.
    async fn fresh_interface_hosts(&self) -> Result<Vec<InterfaceHosts>, Option<RpcError>> {
        let (endpoint, key) = self.rpc_target().await.ok_or(None)?;
        self.source
            .interface_hosts(&endpoint, &key, QUICK_RPC_BUDGET)
            .await
            .map_err(Some)
    }

    /// The rnsd config dir this reader resolves its target from.
    #[cfg_attr(not(test), expect(dead_code, reason = "the doctor will call this"))]
    pub(crate) fn config_dir(&self) -> Option<PathBuf> {
        self.locator.config_dir()
    }

    /// One patient read for the upstream watch: rnsd's TCP client interfaces and whether
    /// each is online, from the same `interface_stats` answer the count comes from, so
    /// the LAN row and the relay flag are kept up to date by it too. `None` when the read
    /// did not reach rnsd (it failed, or rnsd refused the key for the run, in which case
    /// no call is made).
    pub(crate) async fn read_tcp_interfaces(&self) -> Option<Vec<RnsdTcpInterface>> {
        let before = self.reads_answered();
        self.read().await;
        let last = self.last.lock();
        if last.answered == before {
            return None;
        }
        last.tcp.clone()
    }

    /// The TCP client interfaces the latest read that reached rnsd listed, with no call;
    /// `None` before any read reached it.
    pub(crate) fn tcp_interfaces_seen(&self) -> Option<Vec<RnsdTcpInterface>> {
        self.last.lock().tcp.clone()
    }

    /// The latest reading that reached rnsd, with no call; `None` before any read has. A
    /// read that fails leaves the one before it standing, so this is never a default that
    /// stands in for a reading.
    pub(crate) fn reading_seen(&self) -> Option<RnsdReading> {
        let last = self.last.lock();
        (last.answered > 0).then_some(last.reading)
    }

    /// How many reads have reached rnsd, so a caller can tell whether its own read did.
    pub(crate) fn reads_answered(&self) -> u64 {
        self.last.lock().answered
    }

    #[cfg(test)]
    pub(crate) async fn unavailable(&self) -> bool {
        matches!(*self.target.lock().await, RpcTarget::Unavailable)
    }
}

fn tell_unavailable(reason: &str) {
    debug!(
        "Mesh could not read the local rnsd's interface stats: {}; the LAN row reads no count there and a TCP client of that rnsd is not counted as a relay",
        redact_hashes(reason)
    );
}

/// What goes away by itself: rnsd slow past the budget, or a transient drop on either
/// side of the dial, as the library's own predicate reads it. A refused dial is not one;
/// `not_listening_yet` polls for that separately.
fn retryable(err: &RpcError) -> bool {
    err.is_transient()
}

/// rnsd is up but its RPC listener is not bound yet: it binds a few seconds after the
/// shared instance starts, so a refused dial is polled for again.
fn not_listening_yet(err: &RpcError) -> bool {
    matches!(err, RpcError::Connect(_))
        && err.io_kind() == Some(std::io::ErrorKind::ConnectionRefused)
}

/// What every later call would fail with too: the key, or the digest rnsd asks for.
fn refuses_for_the_run(err: &RpcError) -> bool {
    matches!(
        err,
        RpcError::Authentication | RpcError::InvalidKeyMaterial | RpcError::UnsupportedDigest(_)
    )
}

/// Only a transient silence counts as the service not answering; a refused dial, a
/// refused key or a malformed reply says nothing about whether it would.
fn classify(err: &RpcError) -> Probe {
    if retryable(err) {
        Probe::Silent
    } else {
        Probe::NotAsked
    }
}

/// The hosts rnsd's AutoInterfaces hold together: `None` without an AutoInterface,
/// `Unknown` when one reports no count.
fn auto_interface_hosts(entries: &[InterfaceHosts]) -> Option<LanReading> {
    let mut auto = entries
        .iter()
        .filter(|entry| entry.kind == AUTO_INTERFACE_KIND)
        .peekable();
    auto.peek()?;
    Some(
        auto.map(|entry| entry.hosts)
            .try_fold(0u64, |total, hosts| {
                hosts.map(|hosts| total.saturating_add(hosts))
            })
            .map_or(LanReading::Unknown, LanReading::Count),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::collections::VecDeque;

    const KEY_HEX: &str = "00112233445566778899aabbccddeeff";

    type Reply = Result<Vec<InterfaceHosts>, RpcError>;

    /// Answers each call with the next scripted reply and records each call's budget and
    /// when it came.
    struct Scripted {
        replies: parking_lot::Mutex<VecDeque<Reply>>,
        budgets: parking_lot::Mutex<Vec<Duration>>,
        asked_at: parking_lot::Mutex<Vec<tokio::time::Instant>>,
        /// Held by a test to keep a call in flight until the test lets it answer.
        gate: Mutex<()>,
    }

    impl Scripted {
        fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
            Arc::new(Self {
                replies: parking_lot::Mutex::new(replies.into_iter().collect()),
                budgets: parking_lot::Mutex::new(Vec::new()),
                asked_at: parking_lot::Mutex::new(Vec::new()),
                gate: Mutex::new(()),
            })
        }

        fn calls(&self) -> usize {
            self.budgets.lock().len()
        }

        /// The time between each call and the next, in call order.
        fn gaps(&self) -> Vec<Duration> {
            let asked_at = self.asked_at.lock();
            asked_at.windows(2).map(|pair| pair[1] - pair[0]).collect()
        }
    }

    #[async_trait]
    impl LanStatsSource for Scripted {
        async fn interface_hosts(
            &self,
            _endpoint: &RpcEndpoint,
            _key: &RpcKey,
            budget: Duration,
        ) -> Reply {
            self.budgets.lock().push(budget);
            self.asked_at.lock().push(tokio::time::Instant::now());
            let _open = self.gate.lock().await;
            self.replies
                .lock()
                .pop_front()
                .expect("a reply scripted for every call")
        }
    }

    fn entry(kind: &str, hosts: Option<u64>) -> InterfaceHosts {
        InterfaceHosts {
            name: format!("{kind}[test]"),
            short_name: "test".to_string(),
            kind: kind.to_string(),
            hosts,
            online: true,
            spawned: false,
        }
    }

    fn auto(hosts: u64) -> InterfaceHosts {
        entry(AUTO_INTERFACE_KIND, Some(hosts))
    }

    fn tcp_client(online: bool) -> InterfaceHosts {
        InterfaceHosts {
            online,
            ..entry(TCP_CLIENT_INTERFACE_KIND, None)
        }
    }

    fn refused() -> RpcError {
        RpcError::Connect(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
    }

    fn rnsd_dir(tag: &str, config: &str) -> TempDir {
        let dir = TempDir::new(tag);
        fs::write(dir.path.join("config"), config).unwrap();
        dir
    }

    fn keyed_dir(tag: &str) -> TempDir {
        rnsd_dir(tag, &format!("[reticulum]\n  rpc_key = {KEY_HEX}\n"))
    }

    fn reader_at(dir: &Path, source: Arc<Scripted>) -> RnsdLanReader {
        RnsdLanReader::with_source(
            RnsdLocator {
                dir_override: Some(dir.to_path_buf()),
            },
            "default",
            source,
            Duration::ZERO,
        )
    }

    fn unavailable_lines(dir: &Path) -> usize {
        let dir = dir.display().to_string();
        crate::testing::debug_snapshot()
            .iter()
            .filter(|line| {
                line.starts_with("Mesh could not read the local rnsd's interface stats")
                    && line.contains(&dir)
            })
            .count()
    }

    #[tokio::test]
    async fn an_auto_interface_that_holds_no_host_reads_zero() {
        let dir = keyed_dir("lan-count-zero");
        let source = Scripted::new([Ok(vec![entry("LocalServerInterface", None), auto(0)])]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(0)));
        assert_eq!(source.calls(), 1);
    }

    /// rnsd on a TCP relay says so in the same stats: a `TCPClientInterface` online sets
    /// the flag, one offline or a TCP server does not, and a quick read that finds
    /// another read under way answers with the flag the last read saw.
    #[tokio::test]
    async fn the_reader_reports_whether_a_tcp_client_interface_is_online() {
        let dir = keyed_dir("lan-count-tcp-client");
        let source = Scripted::new([
            Ok(vec![auto(0), tcp_client(true)]),
            Ok(vec![
                auto(0),
                tcp_client(false),
                entry("TCPServerInterface", None),
            ]),
            Ok(vec![tcp_client(true)]),
        ]);
        let reader = Arc::new(reader_at(&dir.path, source.clone()));
        assert_eq!(
            reader.read().await,
            RnsdReading {
                lan: Some(LanReading::Count(0)),
                relay_online: true,
            }
        );
        let held = source.gate.lock().await;
        let patient = tokio::spawn({
            let reader = reader.clone();
            async move { reader.read().await }
        });
        while source.calls() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(reader.read_quick().await.relay_online, "the cached flag");
        drop(held);
        assert_eq!(
            patient.await.unwrap(),
            RnsdReading {
                lan: Some(LanReading::Count(0)),
                relay_online: false,
            }
        );
        assert_eq!(
            lan_reading(Some(&*reader), ReadEffort::Patient).await,
            RnsdReading {
                lan: None,
                relay_online: true,
            },
            "an rnsd with no AutoInterface still reports its relay"
        );
    }

    /// The rnsd's counts reach the `.mesh status` LAN row through `lan_reading`, and the
    /// relay flag each read saw is kept for the silent-LAN note, read with no call.
    #[tokio::test]
    async fn the_rnsd_counts_are_read_and_the_relay_flag_is_kept() {
        let dir = keyed_dir("lan-count-rnsd-verdict");
        let source = Scripted::new([Ok(vec![auto(0)]), Ok(vec![auto(1), tcp_client(true)])]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.reading_seen(), None, "nothing read yet");

        let reading = lan_reading(Some(&reader), ReadEffort::Patient).await;
        assert!(!reading.relay_online);
        assert_eq!(reading.lan, Some(LanReading::Count(0)));
        assert!(!reader.reading_seen().is_some_and(|seen| seen.relay_online));
        assert!(
            reader.reading_seen().is_some_and(|seen| seen.lan.is_some()),
            "an AutoInterface was read"
        );

        let reading = lan_reading(Some(&reader), ReadEffort::Patient).await;
        assert_eq!(reading.lan, Some(LanReading::Count(1)));
        assert!(reading.relay_online);
        assert!(reader.reading_seen().is_some_and(|seen| seen.relay_online));
    }

    /// The quick read a `.mesh people list` takes keeps the relay flag the note reads:
    /// a TCP client online reads as a relay, one offline does not.
    #[tokio::test]
    async fn a_quick_read_keeps_the_relay_flag_the_note_reads() {
        for relay_online in [true, false] {
            let dir = keyed_dir("lan-count-tick-quiet");
            let source = Scripted::new([Ok(vec![auto(0), tcp_client(relay_online)])]);
            let reader = reader_at(&dir.path, source);
            lan_reading(Some(&reader), ReadEffort::Quick).await;
            assert_eq!(
                reader.reading_seen().is_some_and(|seen| seen.relay_online),
                relay_online
            );
        }
    }

    /// The Windows VM of #105: rnsd runs the `[[Coyote Local]]` AutoInterface with no
    /// host, the `[[Coyote Sessions]]` loopback server with a session's spawned client and
    /// its shared instance; `[[Team Relay]]` is `enabled = No`, so RNS lists nothing for
    /// it. Until a read reaches rnsd nothing is held, not a default that reads as no LAN;
    /// a read that reaches it holds a LAN of 0 hosts and no relay, and a later read that
    /// fails leaves that standing.
    #[tokio::test]
    async fn the_windows_vm_reading_is_held_and_a_failed_read_never_stands_in_for_one() {
        let server = entry("TCPServerInterface", None);
        let session = InterfaceHosts {
            name: "TCPClientInterface[Client on Coyote Sessions]".to_string(),
            spawned: true,
            ..tcp_client(true)
        };
        let shared = entry("LocalServerInterface", None);
        let dir = keyed_dir("lan-count-windows-vm");
        let source = Scripted::new([
            Err(RpcError::Timeout),
            Ok(vec![auto(0), server, session, shared]),
            Err(RpcError::Timeout),
        ]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read_quick().await, RnsdReading::UNKNOWN);
        assert_eq!(reader.reading_seen(), None, "no read has reached rnsd");
        assert_eq!(reader.reads_answered(), 0);
        let vm = RnsdReading {
            lan: Some(LanReading::Count(0)),
            relay_online: false,
        };
        assert_eq!(reader.read_quick().await, vm);
        assert_eq!(reader.reading_seen(), Some(vm));
        assert_eq!(reader.read_quick().await, RnsdReading::UNKNOWN);
        assert_eq!(
            reader.reading_seen(),
            Some(vm),
            "the failed read leaves it standing"
        );
        assert_eq!(reader.reads_answered(), 1);
    }

    /// The TCP clients and the reading held for a call-free look appear with the first
    /// read that reaches rnsd, and a failed read after it leaves both standing.
    #[tokio::test]
    async fn the_held_tcp_clients_and_reading_appear_with_the_first_answer() {
        let dir = keyed_dir("lan-count-held-answer");
        let source = Scripted::new([
            Err(RpcError::Timeout),
            Ok(vec![auto(0), tcp_client(true)]),
            Err(RpcError::Timeout),
        ]);
        let reader = reader_at(&dir.path, source);
        reader.read_quick().await;
        assert_eq!(reader.reading_seen(), None);
        assert_eq!(reader.tcp_interfaces_seen(), None);

        let reading = reader.read_quick().await;
        let clients = vec![RnsdTcpInterface {
            name: format!("{TCP_CLIENT_INTERFACE_KIND}[test]"),
            online: true,
        }];
        assert_eq!(reader.reading_seen(), Some(reading));
        assert_eq!(reader.tcp_interfaces_seen(), Some(clients.clone()));

        reader.read_quick().await;
        assert_eq!(reader.reading_seen(), Some(reading));
        assert_eq!(reader.tcp_interfaces_seen(), Some(clients));
    }

    /// A TCP server's child for one client that dialled in (rnsd gives it a parent
    /// interface), as the relay script's `[[Coyote Sessions]]` server spawns one per
    /// session, is no relay: it neither counts as one nor is watched as an upstream. A
    /// Backbone client rnsd dials itself is one.
    #[tokio::test]
    async fn a_servers_spawned_clients_are_no_relay_and_a_backbone_client_is() {
        let raw = |parent: rmpv::Value| {
            rmpv::Value::Map(vec![
                (rmpv::Value::from("name"), rmpv::Value::from("x")),
                (rmpv::Value::from("parent_interface_name"), parent),
            ])
        };
        assert!(has_parent_interface(&raw(rmpv::Value::from(
            "TCPServerInterface[Coyote Sessions]"
        ))));
        assert!(!has_parent_interface(&raw(rmpv::Value::Nil)));
        assert!(!has_parent_interface(&rmpv::Value::Map(Vec::new())));

        let child = InterfaceHosts {
            name: "TCPClientInterface[Client on Coyote Sessions]".to_string(),
            spawned: true,
            ..tcp_client(true)
        };
        let backbone = |online| InterfaceHosts {
            name: "BackboneClientInterface[Hub]".to_string(),
            online,
            ..entry(BACKBONE_CLIENT_INTERFACE_KIND, None)
        };
        let dir = keyed_dir("lan-count-spawned-clients");
        let source = Scripted::new([
            Ok(vec![auto(0), child.clone()]),
            Ok(vec![auto(0), child, backbone(true)]),
        ]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read_tcp_interfaces().await, Some(Vec::new()));
        assert!(
            !reader.reading_seen().is_some_and(|seen| seen.relay_online),
            "a spawned client is no relay"
        );
        assert_eq!(
            reader.read_tcp_interfaces().await,
            Some(vec![RnsdTcpInterface {
                name: "BackboneClientInterface[Hub]".to_string(),
                online: true,
            }])
        );
        assert!(
            reader.reading_seen().is_some_and(|seen| seen.relay_online),
            "a Backbone client is a relay"
        );
    }

    /// A host that sleeps through several poll periods reads rnsd once on waking, not
    /// once per period missed, and the next poll is a whole period after that one.
    #[tokio::test(start_paused = true)]
    async fn a_poll_slept_through_reads_once_on_waking() {
        use crate::mesh::upstream::{InterfaceTransitions, UPSTREAM_POLL, UpstreamPoll};
        let dir = keyed_dir("lan-count-upstream-slept");
        let source = Scripted::new([Ok(vec![auto(0)]), Ok(vec![auto(0)])]);
        let reader = paced_reader_at(&dir.path, source.clone());
        let transitions = InterfaceTransitions::default();
        let mut poll = UpstreamPoll::new(None);
        // A blocking sleep would not move the paused clock; this is the host asleep.
        tokio::time::advance(UPSTREAM_POLL * 5 + Duration::from_secs(1)).await;
        poll.tick().await;
        poll.read(Some(&reader), || None, &transitions).await;
        assert!(
            tokio::time::timeout(UPSTREAM_POLL - Duration::from_secs(1), poll.tick())
                .await
                .is_err(),
            "no burst of missed ticks"
        );
        poll.tick().await;
        poll.read(Some(&reader), || None, &transitions).await;
        assert_eq!(source.calls(), 2);
        assert_eq!(source.gaps(), [UPSTREAM_POLL]);
    }

    /// The upstream watch's poll on a paused clock, counting rnsd calls: one call per
    /// `UPSTREAM_POLL` and no sooner, the first one interval after start, each one the
    /// same `interface_stats` answer that also keeps the LAN row; the offline-to-online
    /// edge of rnsd's TCP interface between two of them is the reconnect. Once rnsd
    /// refuses the key, no poll calls again.
    #[tokio::test(start_paused = true)]
    async fn the_upstream_poll_reads_rnsd_once_per_interval_and_never_after_a_refused_key() {
        use crate::mesh::upstream::{InterfaceTransitions, UPSTREAM_POLL, UpstreamPoll};
        let relay = |online| InterfaceHosts {
            name: "TCPInterface[Team Relay]".to_string(),
            ..tcp_client(online)
        };
        let dir = keyed_dir("lan-count-upstream-poll");
        let source = Scripted::new([
            Ok(vec![auto(0), relay(false)]),
            Ok(vec![auto(0), relay(true)]),
            Ok(vec![auto(1), relay(true)]),
            Ok(vec![auto(1), relay(true)]),
        ]);
        let reader = paced_reader_at(&dir.path, source.clone());
        let transitions = InterfaceTransitions::default();
        let started = tokio::time::Instant::now();
        let mut poll = UpstreamPoll::new(None);
        let mut reconnects = Vec::new();
        for _ in 0..4 {
            poll.tick().await;
            let change = poll.read(Some(&reader), || None, &transitions).await;
            reconnects.push(change.reconnected.len());
        }
        assert_eq!(source.calls(), 4, "one call a poll");
        assert_eq!(source.asked_at.lock()[0] - started, UPSTREAM_POLL);
        assert_eq!(source.gaps(), [UPSTREAM_POLL; 3]);
        assert_eq!(*source.budgets.lock(), [RPC_BUDGET; 4]);
        assert_eq!(reconnects, [0, 1, 0, 0], "the one offline-to-online edge");
        assert!(
            reader.reading_seen().is_some_and(|seen| seen.relay_online)
                && reader.reading_seen().is_some_and(|seen| seen.lan.is_some()),
            "the LAN row follows"
        );

        let dir = keyed_dir("lan-count-upstream-refused");
        let source = Scripted::new([Err(RpcError::Authentication)]);
        let reader = paced_reader_at(&dir.path, source.clone());
        let mut poll = UpstreamPoll::new(None);
        for _ in 0..5 {
            poll.tick().await;
            assert!(
                poll.read(Some(&reader), || None, &transitions)
                    .await
                    .is_empty()
            );
        }
        assert_eq!(source.calls(), 1, "no call after the key was refused");
    }

    /// A reader on the real retry wait, at `dir`.
    fn paced_reader_at(dir: &Path, source: Arc<Scripted>) -> RnsdLanReader {
        RnsdLanReader::with_source(
            RnsdLocator {
                dir_override: Some(dir.to_path_buf()),
            },
            "default",
            source,
            RPC_RETRY_WAIT,
        )
    }

    /// The reads the silent-LAN note rests on, on a paused clock, counting rnsd calls:
    /// the one patient read at join makes at most `RPC_ATTEMPTS` calls, `RPC_RETRY_WAIT`
    /// apart, and stops at the first answer; the reader makes no call of its own after it
    /// (a running node's other reader is the interface watcher's poll, one call per
    /// `UPSTREAM_POLL`, which `the_upstream_poll_reads_rnsd_once_per_interval...` counts).
    /// Each `.mesh people list` (or `.mesh status`) makes one call on `QUICK_RPC_BUDGET`,
    /// or none while another read is under way, answering with the last reading then. A
    /// key rnsd refuses ends the calls for the run.
    #[tokio::test(start_paused = true)]
    async fn the_reads_behind_the_silent_lan_note_bound_their_rnsd_calls() {
        let dir = keyed_dir("lan-count-tick-told");
        let source = Scripted::new([
            Err(refused()),
            Err(RpcError::Timeout),
            Err(refused()),
            Ok(vec![auto(0), tcp_client(true)]),
            Ok(vec![auto(0), tcp_client(false)]),
        ]);
        let reader = paced_reader_at(&dir.path, source.clone());
        assert_eq!(
            reader.read().await,
            RnsdReading::UNKNOWN,
            "the read at join gave up after its attempts"
        );
        assert_eq!(source.calls(), RPC_ATTEMPTS as usize);
        assert_eq!(source.gaps(), [RPC_RETRY_WAIT; 2]);
        assert_eq!(*source.budgets.lock(), [RPC_BUDGET; 3]);
        assert!(!reader.reading_seen().is_some_and(|seen| seen.relay_online));

        let idle = Duration::from_secs(3600);
        tokio::time::advance(idle).await;
        assert_eq!(source.calls(), 3, "the reader makes no call of its own");
        assert!(reader.read_quick().await.relay_online, "the first ask");
        assert!(reader.reading_seen().is_some_and(|seen| seen.relay_online));
        assert_eq!(source.calls(), 4, "one call per ask");
        assert_eq!(source.gaps()[2], idle);
        assert!(!reader.read_quick().await.relay_online, "the second ask");
        assert!(!reader.reading_seen().is_some_and(|seen| seen.relay_online));
        assert_eq!(source.calls(), 5);
        assert_eq!(
            *source.budgets.lock(),
            [
                RPC_BUDGET,
                RPC_BUDGET,
                RPC_BUDGET,
                QUICK_RPC_BUDGET,
                QUICK_RPC_BUDGET
            ]
        );

        let dir = keyed_dir("lan-count-tick-refused");
        let source = Scripted::new([Err(RpcError::Authentication)]);
        let reader = paced_reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        for _ in 0..3 {
            tokio::time::advance(idle).await;
            assert_eq!(reader.read_quick().await, RnsdReading::UNKNOWN);
        }
        assert_eq!(source.calls(), 1, "no call after the key was refused");
        assert!(!reader.reading_seen().is_some_and(|seen| seen.relay_online));

        let dir = keyed_dir("lan-count-tick-status");
        let source = Scripted::new([Err(refused()), Ok(vec![auto(3)]), Ok(vec![auto(1)])]);
        let reader = Arc::new(paced_reader_at(&dir.path, source.clone()));
        assert_eq!(reader.read_quick().await, RnsdReading::UNKNOWN);
        assert_eq!(
            *source.budgets.lock(),
            [QUICK_RPC_BUDGET],
            "one call, no retry"
        );
        assert_eq!(reader.read_quick().await.lan, Some(LanReading::Count(3)));
        let held = source.gate.lock().await;
        let tick = tokio::spawn({
            let reader = reader.clone();
            async move { reader.read().await }
        });
        while source.calls() < 3 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            reader.read_quick().await.lan,
            Some(LanReading::Count(3)),
            "the cached count while a tick's read is under way"
        );
        assert_eq!(source.calls(), 3);
        drop(held);
        assert_eq!(tick.await.unwrap().lan, Some(LanReading::Count(1)));
    }

    #[tokio::test]
    async fn the_hosts_of_every_auto_interface_are_summed_and_their_spawned_entries_are_not() {
        let dir = keyed_dir("lan-count-sum");
        let source = Scripted::new([Ok(vec![
            auto(2),
            entry("AutoInterfacePeer", Some(5)),
            auto(1),
            entry("TCPServerInterface", Some(9)),
        ])]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(3)));
    }

    #[tokio::test]
    async fn an_rnsd_without_an_auto_interface_has_no_lan_to_count() {
        let dir = keyed_dir("lan-count-no-auto");
        let source = Scripted::new([Ok(vec![
            entry("LocalServerInterface", None),
            entry("TCPServerInterface", None),
        ])]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read().await, RnsdReading::default());
    }

    #[tokio::test]
    async fn an_auto_interface_reported_without_a_count_reads_unknown() {
        let dir = keyed_dir("lan-count-no-count");
        let source = Scripted::new([Ok(vec![auto(2), entry(AUTO_INTERFACE_KIND, None)])]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read().await.lan, Some(LanReading::Unknown));
    }

    #[tokio::test]
    async fn a_refused_connect_is_tried_again_within_the_read() {
        let dir = keyed_dir("lan-count-retry");
        let source = Scripted::new([Err(refused()), Err(refused()), Ok(vec![auto(2)])]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(2)));
        assert_eq!(source.calls(), 3);
        assert_eq!(*source.budgets.lock(), [RPC_BUDGET; 3]);
        assert!(!reader.unavailable().await);
    }

    /// `.mesh status` waits on a quick read: one call on the short budget, no retry, and
    /// the next quick read asks again.
    #[tokio::test]
    async fn a_quick_read_calls_once_on_the_short_budget() {
        let dir = keyed_dir("lan-count-quick");
        let source = Scripted::new([Err(refused()), Ok(vec![auto(2)])]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read_quick().await, RnsdReading::UNKNOWN);
        assert_eq!(*source.budgets.lock(), [QUICK_RPC_BUDGET]);
        assert_eq!(reader.read_quick().await.lan, Some(LanReading::Count(2)));
        assert_eq!(source.calls(), 2);
        assert!(!reader.unavailable().await);
    }

    /// A quick read that finds a patient read asking rnsd answers at once with the last
    /// count read, making no call of its own.
    #[tokio::test]
    async fn a_quick_read_during_another_read_answers_with_the_last_count() {
        let dir = keyed_dir("lan-count-quick-busy");
        let source = Scripted::new([Ok(vec![auto(3)]), Ok(vec![auto(1)]), Ok(vec![auto(0)])]);
        let reader = Arc::new(reader_at(&dir.path, source.clone()));
        assert_eq!(reader.read_quick().await.lan, Some(LanReading::Count(3)));
        let held = source.gate.lock().await;
        let patient = tokio::spawn({
            let reader = reader.clone();
            async move { reader.read().await }
        });
        while source.calls() < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(reader.read_quick().await.lan, Some(LanReading::Count(3)));
        assert_eq!(source.calls(), 2);
        drop(held);
        assert_eq!(patient.await.unwrap().lan, Some(LanReading::Count(1)));
        assert_eq!(reader.read_quick().await.lan, Some(LanReading::Count(0)));
        assert_eq!(source.calls(), 3);
    }

    /// A quick read that finds the join read still asking rnsd, before any read has
    /// reached it, says the reading is unknown and that it skipped its call; it never
    /// hands back a default that reads as no LAN.
    #[tokio::test]
    async fn a_quick_read_during_the_first_read_is_unknown_and_says_it_skipped() {
        let dir = keyed_dir("lan-count-quick-before-any");
        let source = Scripted::new([Ok(vec![auto(0)])]);
        let reader = Arc::new(reader_at(&dir.path, source.clone()));
        let held = source.gate.lock().await;
        let patient = tokio::spawn({
            let reader = reader.clone();
            async move { reader.read().await }
        });
        while source.calls() < 1 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            reader.read_quick_outcome().await,
            (RnsdReading::UNKNOWN, QuickRead::Skipped)
        );
        drop(held);
        assert_eq!(patient.await.unwrap().lan, Some(LanReading::Count(0)));
    }

    #[tokio::test]
    async fn three_failed_calls_leave_one_read_unknown_and_the_next_read_asks_again() {
        let dir = keyed_dir("lan-count-three-failures");
        let source = Scripted::new([
            Err(RpcError::Timeout),
            Err(RpcError::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
            Err(RpcError::Connect(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
            Ok(vec![auto(0)]),
        ]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert_eq!(source.calls(), 3);
        assert!(!reader.unavailable().await);
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(0)));
        assert_eq!(source.calls(), 4);
    }

    /// A drop on either side of the dial is retried, read off the typed io kind: a reset,
    /// an abort, a broken pipe or a reply cut short, as `Io` after the dial or `Connect`
    /// during it (macOS resets an overflowed dial before `connect()` returns). A refused
    /// dial is not one of them: rnsd's listener is not bound yet, which the read polls
    /// for on its own. Text in a `Protocol` error says nothing about the connection.
    #[test]
    fn a_drop_is_retryable_by_its_io_kind_and_a_refused_dial_is_the_not_listening_poll() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
        ] {
            assert!(retryable(&RpcError::Io(Error::from(kind))), "Io({kind:?})");
            assert!(
                retryable(&RpcError::Connect(Error::from(kind))),
                "Connect({kind:?})"
            );
        }
        assert!(retryable(&RpcError::Timeout));
        assert!(!retryable(&refused()), "a refused dial is not a drop");
        assert!(not_listening_yet(&refused()));
        assert!(!not_listening_yet(&RpcError::Io(Error::from(
            ErrorKind::ConnectionRefused
        ))));
        assert!(!retryable(&RpcError::Protocol("connection reset".into())));
        assert!(!retryable(&RpcError::Io(Error::from(
            ErrorKind::PermissionDenied
        ))));
        assert!(!retryable(&RpcError::Connect(Error::from(
            ErrorKind::PermissionDenied
        ))));
    }

    #[tokio::test]
    async fn a_failure_that_is_not_a_drop_is_not_retried_but_asked_again_next_read() {
        let dir = keyed_dir("lan-count-no-retry");
        let source = Scripted::new([
            Err(RpcError::Protocol("connection reset".into())),
            Err(RpcError::Decode("not a map".into())),
            Ok(vec![auto(1)]),
        ]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert_eq!(source.calls(), 1);
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert_eq!(source.calls(), 2);
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(1)));
    }

    /// A refused key stays refused, so it is told once at debug and not asked again.
    #[tokio::test]
    async fn a_refused_key_makes_the_rnsd_unavailable_for_the_run() {
        crate::testing::install_log_collector();
        for (tag, err) in [
            ("lan-count-auth", RpcError::Authentication),
            ("lan-count-key", RpcError::InvalidKeyMaterial),
            (
                "lan-count-digest",
                RpcError::UnsupportedDigest("md5".into()),
            ),
        ] {
            let dir = keyed_dir(tag);
            let source = Scripted::new([Err(err)]);
            let reader = reader_at(&dir.path, source.clone());
            assert_eq!(reader.read().await, RnsdReading::UNKNOWN, "{tag}");
            assert!(reader.unavailable().await, "{tag}");
            assert_eq!(reader.read().await, RnsdReading::UNKNOWN, "{tag}");
            assert_eq!(source.calls(), 1, "{tag}");
            assert_eq!(unavailable_lines(&dir.path), 1, "{tag}");
        }
    }

    #[tokio::test]
    async fn a_missing_config_dir_is_unavailable_without_a_call() {
        crate::testing::install_log_collector();
        let root = TempDir::new("lan-count-missing-dir");
        let dir = root.path.join("reticulum");
        let source = Scripted::new([]);
        let reader = reader_at(&dir, source.clone());
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert!(reader.unavailable().await);
        assert_eq!(source.calls(), 0);
        assert_eq!(unavailable_lines(&dir), 1);
    }

    #[tokio::test]
    async fn a_missing_transport_identity_is_unavailable_without_a_call() {
        let dir = rnsd_dir(
            "lan-count-no-identity",
            "[reticulum]\n  share_instance = Yes\n",
        );
        let source = Scripted::new([]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        assert!(reader.unavailable().await);
        assert_eq!(source.calls(), 0);
    }

    #[tokio::test]
    async fn the_transport_identity_keys_an_rnsd_whose_config_sets_no_rpc_key() {
        let dir = rnsd_dir(
            "lan-count-identity",
            "[reticulum]\n  share_instance = Yes\n",
        );
        fs::create_dir_all(dir.path.join("storage")).unwrap();
        fs::write(dir.path.join("storage/transport_identity"), [7u8; 64]).unwrap();
        let source = Scripted::new([Ok(vec![auto(4)])]);
        let reader = reader_at(&dir.path, source);
        assert_eq!(reader.read().await.lan, Some(LanReading::Count(4)));
    }

    #[test]
    fn a_configured_rpc_key_is_used_and_a_bad_one_or_identity_refuses() {
        let keyed = keyed_dir("lan-count-resolve-keyed");
        assert!(resolve_target(&keyed.path, "default", false).is_ok());

        let bad = rnsd_dir("lan-count-resolve-bad-key", "[reticulum]\nrpc_key = xyz\n");
        let reason = resolve_target(&bad.path, "default", false).unwrap_err();
        assert!(reason.contains("rpc_key"), "{reason}");

        let short = rnsd_dir("lan-count-resolve-short-identity", "");
        fs::create_dir_all(short.path.join("storage")).unwrap();
        fs::write(short.path.join("storage/transport_identity"), [7u8; 63]).unwrap();
        let reason = resolve_target(&short.path, "default", false).unwrap_err();
        assert!(reason.contains("transport_identity"), "{reason}");

        let missing = short.path.join("absent");
        let reason = resolve_target(&missing, "default", false).unwrap_err();
        assert!(reason.contains(&missing.display().to_string()), "{reason}");
    }

    #[test]
    fn a_config_dir_without_a_config_file_still_resolves_on_the_defaults() {
        let dir = TempDir::new("lan-count-resolve-no-config");
        fs::create_dir_all(dir.path.join("storage")).unwrap();
        fs::write(dir.path.join("storage/transport_identity"), [7u8; 64]).unwrap();
        let (endpoint, _) = resolve_target(&dir.path, "default", false).unwrap();
        assert_eq!(endpoint, RpcEndpoint::default_tcp());
    }

    #[test]
    fn the_config_dir_is_found_where_rnsd_finds_it() {
        let root = TempDir::new("lan-count-config-dir");
        let etc = root.path.join("etc/reticulum");
        let home = root.path.join("home");
        let xdg = home.join(".config/reticulum");
        fs::create_dir_all(&etc).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        assert_eq!(
            default_config_dir(&etc, &home),
            home.join(".reticulum"),
            "neither holds a config"
        );
        fs::write(xdg.join("config"), "").unwrap();
        assert_eq!(default_config_dir(&etc, &home), xdg);
        fs::write(etc.join("config"), "").unwrap();
        assert_eq!(default_config_dir(&etc, &home), etc);
    }

    /// A unit test that names no rnsd of its own finds none: neither `/etc/reticulum`
    /// nor the developer's home is ever read.
    #[test]
    fn a_test_that_names_no_rnsd_finds_none() {
        // Only a debug build reads the redirect, so only there can it leak in.
        #[cfg(debug_assertions)]
        assert_eq!(
            std::env::var_os(TEST_RNSD_CONFIG_DIR_ENV),
            None,
            "the unit tests run without the integration harness's redirect"
        );
        assert_eq!(RnsdLocator::default().config_dir(), None);
    }

    /// An RPC failure whose text carries a hash-like string is logged with it redacted.
    #[tokio::test]
    async fn a_hash_in_an_rpc_failure_is_redacted_in_the_debug_line() {
        crate::testing::install_log_collector();
        let hash = "0123456789abcdef0123456789abcdef";
        let dir = keyed_dir("lan-count-redacted");
        let source = Scripted::new([Err(RpcError::Protocol(format!("bad frame from {hash}")))]);
        let reader = reader_at(&dir.path, source);
        let before = crate::testing::debug_snapshot().len();
        assert_eq!(reader.read().await, RnsdReading::UNKNOWN);
        let lines: Vec<String> = crate::testing::debug_snapshot()
            .into_iter()
            .skip(before)
            .filter(|line| line.contains("bad frame from"))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].contains(hash), "{lines:?}");
    }

    #[test]
    fn only_the_reticulum_section_keys_are_read() {
        let config = "\
# rpc_key = 99
[logging]
  rpc_key = ffff
[reticulum]
  enable_transport = No
  rpc_key = abcd   # set by hand
  instance_control_port = 4243
  shared_instance_type = TCP
[interfaces]
  instance_control_port = 1
";
        assert_eq!(
            parse_settings(config),
            RnsdSettings {
                rpc_key: Some("abcd".into()),
                control_port: Some(4243),
                tcp_instance: true,
            }
        );
        assert_eq!(
            parse_settings("[reticulum]\n  [[nested]]\n    rpc_key = abcd\n"),
            RnsdSettings::default()
        );
        assert_eq!(
            parse_settings("[reticulum]\nshared_instance_type = unix\ninstance_control_port = x\n"),
            RnsdSettings::default()
        );
        assert_eq!(parse_settings(""), RnsdSettings::default());
    }

    #[test]
    fn the_endpoint_follows_the_platform_and_the_shared_instance_type() {
        let tcp = |port| RpcEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let defaults = RnsdSettings::default();
        let tcp_instance = RnsdSettings {
            tcp_instance: true,
            control_port: Some(4243),
            ..RnsdSettings::default()
        };
        let control_port = RnsdSettings {
            control_port: Some(4243),
            ..RnsdSettings::default()
        };
        assert_eq!(
            rpc_endpoint(true, &defaults, "alpha"),
            RpcEndpoint::for_instance("alpha")
        );
        assert_eq!(
            rpc_endpoint(true, &control_port, "alpha"),
            RpcEndpoint::for_instance("alpha")
        );
        assert_eq!(rpc_endpoint(true, &tcp_instance, "alpha"), tcp(4243));
        assert_eq!(rpc_endpoint(false, &defaults, "alpha"), tcp(37429));
        assert_eq!(rpc_endpoint(false, &control_port, "alpha"), tcp(4243));
    }

    #[test]
    fn the_hosts_are_the_count_and_none_without_one() {
        let reading = |lan| RnsdReading {
            lan,
            relay_online: false,
        };
        assert_eq!(reading(None).hosts(), None);
        assert_eq!(reading(Some(LanReading::Unknown)).hosts(), None);
        assert_eq!(reading(Some(LanReading::Count(0))).hosts(), Some(0));
        assert_eq!(reading(Some(LanReading::Count(3))).hosts(), Some(3));
    }

    #[tokio::test]
    async fn without_an_rnsd_reader_there_is_no_lan_and_no_relay() {
        assert_eq!(
            lan_reading(None, ReadEffort::Patient).await,
            RnsdReading::default()
        );
    }

    /// Only a timeout or a dropped connection reads as rnsd not answering; a refused
    /// dial, a refused key and a malformed reply leave the probe not asked.
    #[test]
    fn a_probe_is_silent_only_for_a_transient_failure() {
        use std::io::{Error, ErrorKind};
        for err in [
            RpcError::Timeout,
            RpcError::Io(Error::from(ErrorKind::ConnectionReset)),
            RpcError::Io(Error::from(ErrorKind::UnexpectedEof)),
            RpcError::Connect(Error::from(ErrorKind::ConnectionReset)),
        ] {
            assert_eq!(classify(&err), Probe::Silent, "{err:?}");
        }
        for err in [
            refused(),
            RpcError::Authentication,
            RpcError::InvalidKeyMaterial,
            RpcError::Protocol("bad frame".into()),
            RpcError::Decode("not a map".into()),
            RpcError::Io(Error::from(ErrorKind::PermissionDenied)),
        ] {
            assert_eq!(classify(&err), Probe::NotAsked, "{err:?}");
        }
    }

    #[tokio::test]
    async fn a_probe_makes_one_quick_call_and_leaves_the_reading_alone() {
        let dir = keyed_dir("lan-count-probe");
        let source = Scripted::new([
            Ok(vec![auto(2), tcp_client(true)]),
            Err(RpcError::Timeout),
            Err(RpcError::Authentication),
        ]);
        let reader = reader_at(&dir.path, source.clone());
        assert_eq!(reader.answer_probe().await, Probe::Answered);
        assert_eq!(reader.answer_probe().await, Probe::Silent);
        assert_eq!(reader.answer_probe().await, Probe::NotAsked);
        assert_eq!(*source.budgets.lock(), [QUICK_RPC_BUDGET; 3]);
        assert_eq!(reader.reads_answered(), 0);
        assert_eq!(reader.reading_seen(), None);
        assert_eq!(reader.tcp_interfaces_seen(), None);
        assert!(!reader.unavailable().await);
    }

    #[tokio::test]
    async fn a_probe_after_a_read_leaves_that_read_standing() {
        let dir = keyed_dir("lan-count-probe-after-read");
        let source = Scripted::new([
            Ok(vec![auto(2), tcp_client(true)]),
            Ok(vec![auto(5), tcp_client(false)]),
            Err(RpcError::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
        ]);
        let reader = reader_at(&dir.path, source.clone());
        let reading = reader.read().await;
        let tcp = reader.tcp_interfaces_seen();
        assert_eq!(reader.answer_probe().await, Probe::Answered);
        assert_eq!(reader.answer_probe().await, Probe::Silent);
        assert_eq!(source.calls(), 3);
        assert_eq!(reader.reads_answered(), 1);
        assert_eq!(reader.reading_seen(), Some(reading));
        assert_eq!(reader.tcp_interfaces_seen(), tcp);
    }

    #[tokio::test]
    async fn a_probe_without_a_usable_target_is_not_asked_and_makes_no_call() {
        let no_identity = rnsd_dir(
            "lan-count-probe-no-identity",
            "[reticulum]\n  share_instance = Yes\n",
        );
        let root = TempDir::new("lan-count-probe-missing-dir");
        for dir in [no_identity.path.clone(), root.path.join("reticulum")] {
            let source = Scripted::new([]);
            let reader = reader_at(&dir, source.clone());
            assert_eq!(reader.answer_probe().await, Probe::NotAsked, "{dir:?}");
            assert_eq!(source.calls(), 0, "{dir:?}");
        }
    }

    #[test]
    fn the_config_dir_is_the_locators() {
        let dir = TempDir::new("lan-count-config-dir");
        let reader = reader_at(&dir.path, Scripted::new([]));
        assert_eq!(reader.config_dir(), Some(dir.path.clone()));
    }
}
