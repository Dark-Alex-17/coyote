//! The public nodes a user can connect the mesh service to: the live directory at
//! `DIRECTORY_URL` when it answers, else the bundled list in `assets/mesh/public_nodes.json`.
//! Both go through the same cleaning, since the directory is anyone's to submit to: a row
//! is kept only when its fields agree with its own config snippet and its host is on the
//! public internet, I2P or Yggdrasil.
//! A host name that resolves to a private address cannot be caught here without resolving
//! it, so the step that writes the entry should check the address again where it can.
//!
//! Refresh the bundled list from the live directory with
//! `COYOTE_MESH_PUBLIC_NODES_WRITE=1 cargo test --bin coyote -- --ignored mesh::public_nodes`.

use crate::config::rns_block::{Change, RnsConfig, Setting, block_name, config_bool};
use crate::mesh::parse_rfc3339;
use crate::mesh::platform::Platform;
use crate::mesh::service_restart::{InterfaceHosts, InterfaceProbe};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, SystemTime};

pub(crate) const DIRECTORY_URL: &str =
    "https://directory.rns.recipes/api/directory/submitted?status=online";

const BUNDLED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/mesh/public_nodes.json"
));

const MAX_BODY_BYTES: u64 = 1024 * 1024;

const MAX_NAME_CHARS: usize = 64;

const MAX_NETWORK_NAME_CHARS: usize = 64;

/// Host names common system host files map to a loopback address.
const LOCAL_NAMES: &[&str] = &[
    "localhost",
    "localhost.localdomain",
    "ip6-localhost",
    "ip6-loopback",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListSource {
    Live,
    Bundled,
}

impl fmt::Display for ListSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Live => "the live directory",
            Self::Bundled => "the bundled list",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CandidateList {
    pub source: ListSource,
    /// When the list was fetched: now for the live directory, the snapshot's own time for
    /// the bundled list.
    pub fetched_at: Option<SystemTime>,
    /// Why the live directory was not used, in plain words; set only for the bundled list.
    pub live_error: Option<String>,
    /// Every kept entry, the hidden ones included and flagged.
    pub entries: Vec<Candidate>,
}

/// The interface type a node is listed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Backbone,
    Tcp,
    I2p,
}

impl Kind {
    fn from_wire(text: &str) -> Option<Self> {
        match text {
            "backbone" => Some(Self::Backbone),
            "tcp" => Some(Self::Tcp),
            "i2p" => Some(Self::I2p),
            _ => None,
        }
    }

    #[cfg(test)]
    fn wire(self) -> &'static str {
        match self {
            Self::Backbone => "backbone",
            Self::Tcp => "tcp",
            Self::I2p => "i2p",
        }
    }

    /// The config `type` value for this kind.
    pub(crate) fn interface_type(self) -> &'static str {
        match self {
            Self::Backbone => "BackboneInterface",
            Self::Tcp => "TCPClientInterface",
            Self::I2p => "I2PInterface",
        }
    }
}

/// The network a host is on, derived from the host itself: the directory's own `network`
/// field is never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Network {
    Clearnet,
    I2p,
    Yggdrasil,
}

/// Why an entry is left out unless the user asks to see every entry: it needs a router
/// the user may not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hidden {
    I2p,
    Yggdrasil,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    pub name: String,
    pub kind: Kind,
    /// The kind the config entry is written as on this platform.
    pub written_as: Kind,
    pub network: Network,
    pub host: String,
    /// `None` only for an I2P node, which is reached by name alone.
    pub port: Option<u16>,
    pub network_name: Option<String>,
    /// The node expects an interface access code: a network name, a passphrase or both.
    pub ifac: bool,
    /// Every kind can be written once mapped for the platform, so every kept entry is.
    pub supported_here: bool,
    pub hidden_reason: Option<Hidden>,
}

/// The client for the directory. It honours `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`, as
/// reqwest does unless told not to.
pub(crate) fn directory_client() -> Result<reqwest::Client> {
    reqwest::ClientBuilder::new()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("the directory client could not be set up")
}

/// The live directory at `url`, cleaned, or the bundled list with the reason when the
/// fetch fails or leaves no usable entry.
pub(crate) async fn candidates(
    client: &reqwest::Client,
    url: &str,
    platform: Platform,
) -> CandidateList {
    match fetch_live(client, url).await {
        Ok(nodes) => CandidateList {
            source: ListSource::Live,
            fetched_at: Some(SystemTime::now()),
            live_error: None,
            entries: for_platform(nodes, platform),
        },
        Err(err) => CandidateList {
            live_error: Some(format!("{err:#}")),
            ..bundled(platform)
        },
    }
}

pub(crate) fn bundled(platform: Platform) -> CandidateList {
    let (fetched_at, raw) =
        parse_snapshot(BUNDLED).expect("the bundled list is valid; a test parses it");
    CandidateList {
        source: ListSource::Bundled,
        fetched_at,
        live_error: None,
        entries: for_platform(clean(raw), platform),
    }
}

/// When the bundled list was fetched from the directory.
pub(crate) fn bundled_fetched_at() -> Option<SystemTime> {
    parse_snapshot(BUNDLED)
        .ok()
        .and_then(|(fetched_at, _)| fetched_at)
}

async fn fetch_live(client: &reqwest::Client, url: &str) -> Result<Vec<Node>> {
    let response = client
        .get(url)
        .send()
        .await
        .context("the directory could not be reached")?;
    let status = response.status();
    if !status.is_success() {
        bail!("the directory answered with HTTP {}", status.as_u16());
    }
    let body = read_capped_body(response).await?;
    let text = std::str::from_utf8(&body).context("the directory sent text that is not UTF-8")?;
    let nodes = clean(parse_directory(text)?);
    if nodes.is_empty() {
        bail!("the directory listed nothing usable");
    }
    Ok(nodes)
}

async fn read_capped_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let too_large = || {
        anyhow!(
            "the directory sent more than {} MiB",
            MAX_BODY_BYTES / (1024 * 1024)
        )
    };
    if response
        .content_length()
        .is_some_and(|len| len > MAX_BODY_BYTES)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("the directory reply was cut off")?
    {
        if (body.len() + chunk.len()) as u64 > MAX_BODY_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A directory row or snapshot node before cleaning.
#[derive(Debug, Default)]
struct RawNode {
    name: String,
    kind: String,
    type_name: Option<String>,
    status: Option<String>,
    host: String,
    port: Option<u64>,
    config: Option<String>,
    network_name: Option<String>,
    ifac: bool,
}

#[derive(Deserialize)]
struct Directory {
    data: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectoryRow {
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    kind: String,
    type_name: Option<String>,
    status: Option<String>,
    #[serde(default)]
    host: String,
    port: Option<u64>,
    config: Option<String>,
}

/// The directory's rows; a row whose fields have the wrong JSON types is skipped rather
/// than failing the whole list.
fn parse_directory(json: &str) -> Result<Vec<RawNode>> {
    let directory: Directory =
        serde_json::from_str(json).context("the directory sent a list this version cannot read")?;
    Ok(directory
        .data
        .into_iter()
        .filter_map(|row| serde_json::from_value::<DirectoryRow>(row).ok())
        .map(|row| RawNode {
            name: row.name,
            kind: row.kind,
            type_name: row.type_name,
            status: row.status,
            host: row.host,
            port: row.port,
            config: row.config,
            ..RawNode::default()
        })
        .collect())
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    fetched: String,
    source: String,
    nodes: Vec<SnapshotNode>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotNode {
    name: String,
    kind: String,
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ifac: bool,
}

fn parse_snapshot(json: &str) -> Result<(Option<SystemTime>, Vec<RawNode>)> {
    let snapshot: Snapshot =
        serde_json::from_str(json).context("the bundled list could not be read")?;
    let nodes = snapshot
        .nodes
        .into_iter()
        .map(|node| RawNode {
            name: node.name,
            kind: node.kind,
            host: node.host,
            port: node.port.map(u64::from),
            network_name: node.network_name,
            ifac: node.ifac,
            ..RawNode::default()
        })
        .collect();
    Ok((parse_rfc3339(&snapshot.fetched), nodes))
}

/// `nodes` in the bundled list's file form: pretty JSON with every non-ASCII character
/// escaped, ending in a newline.
#[cfg(test)]
fn snapshot_json(nodes: &[Node], fetched: SystemTime, source: &str) -> String {
    let snapshot = Snapshot {
        fetched: crate::mesh::rfc3339_utc(fetched),
        source: source.to_string(),
        nodes: nodes
            .iter()
            .map(|node| SnapshotNode {
                name: node.name.clone(),
                kind: node.kind.wire().to_string(),
                host: node.host.clone(),
                port: node.port,
                network_name: node.network_name.clone(),
                ifac: node.ifac,
            })
            .collect(),
    };
    let pretty = serde_json::to_string_pretty(&snapshot).expect("a snapshot always serializes");
    let mut out = String::with_capacity(pretty.len() + 1);
    for c in pretty.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out.push('\n');
    out
}

/// A kept node, before the platform mapping.
#[derive(Debug, Clone, PartialEq)]
struct Node {
    name: String,
    kind: Kind,
    network: Network,
    host: String,
    port: Option<u16>,
    network_name: Option<String>,
    ifac: bool,
}

/// The usable nodes of `raw` in their listed order: the first row for an address wins, and
/// a later name already taken, in any letter case, gets a number appended.
fn clean(raw: Vec<RawNode>) -> Vec<Node> {
    let mut addresses = HashSet::new();
    let mut names = HashSet::new();
    let mut next_numbers = HashMap::new();
    raw.into_iter()
        .filter_map(cleaned)
        .filter(|node| addresses.insert((node.host.clone(), node.port)))
        .map(|node| Node {
            name: unique_name(&node.name, &mut names, &mut next_numbers),
            ..node
        })
        .collect()
}

fn cleaned(raw: RawNode) -> Option<Node> {
    if raw
        .status
        .as_deref()
        .is_some_and(|status| status != "online")
    {
        return None;
    }
    let kind = Kind::from_wire(&raw.kind)?;
    if raw
        .type_name
        .as_deref()
        .is_some_and(|name| name != kind.interface_type())
    {
        return None;
    }
    let host = normalized_host(&raw.host)?;
    let network = network_of(&host)?;
    if (kind == Kind::I2p) != (network == Network::I2p) {
        return None;
    }
    let port = match kind {
        Kind::I2p => None,
        Kind::Backbone | Kind::Tcp => Some(
            raw.port
                .and_then(|port| u16::try_from(port).ok())
                .filter(|&port| port != 0)?,
        ),
    };
    let config = raw.config.as_deref().unwrap_or_default();
    if !config_agrees(config, kind, &host, port) {
        return None;
    }
    let network_name = raw
        .network_name
        .as_deref()
        .or_else(|| config_value(config, "network_name"))
        .map(str::trim)
        .filter(|value| is_safe_network_name(value))
        .map(str::to_string);
    let ifac = raw.ifac
        || config_value(config, "network_name").is_some()
        || config_value(config, "passphrase").is_some();
    Some(Node {
        name: cleaned_name(&raw.name)?,
        kind,
        network,
        host,
        port,
        network_name,
        ifac,
    })
}

/// Whether a network name can be written into a config line as it is.
fn is_safe_network_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_NETWORK_NAME_CHARS
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
}

/// Whether the row's config snippet, where it names a type, host or port, names the ones
/// the row lists.
fn config_agrees(config: &str, kind: Kind, host: &str, port: Option<u16>) -> bool {
    let host_keys: &[&str] = match kind {
        Kind::Backbone => &["remote", "target_host"],
        Kind::Tcp => &["target_host"],
        Kind::I2p => &["peers"],
    };
    let type_agrees =
        config_value(config, "type").is_none_or(|value| value == kind.interface_type());
    let host_agrees = host_keys.iter().all(|key| {
        config_value(config, key)
            .is_none_or(|value| normalized_host(value).as_deref() == Some(host))
    });
    let port_agrees = kind == Kind::I2p
        || config_value(config, "target_port").is_none_or(|value| value.parse().ok() == port);
    type_agrees && host_agrees && port_agrees
}

/// The value of the first `key = value` line of `config`.
fn config_value<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    config.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim())
    })
}

/// `raw` lowercased, without IPv6 brackets or a trailing dot, an IPv6 literal in its
/// canonical form and an IPv4-mapped one as plain IPv4; `None` when it holds anything but
/// name or address characters, or a name has an empty label.
fn normalized_host(raw: &str) -> Option<String> {
    let host = raw.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':');
    if host.is_empty() || !host.chars().all(allowed) {
        return None;
    }
    if host.contains(':') {
        let ip = host.parse::<Ipv6Addr>().ok()?;
        return Some(match ip.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => ip.to_string(),
        });
    }
    if host.split('.').any(str::is_empty) {
        return None;
    }
    Some(host)
}

/// The network a normalized host is on, or `None` when it is not reachable from the
/// public internet, I2P or Yggdrasil.
fn network_of(host: &str) -> Option<Network> {
    match host.parse::<IpAddr>() {
        Ok(ip) if !is_public_ip(ip) => None,
        Ok(IpAddr::V6(ip)) if is_yggdrasil(ip) => Some(Network::Yggdrasil),
        Ok(_) => Some(Network::Clearnet),
        Err(_) if ends_in_a_number(host) => None,
        Err(_) => {
            let local = LOCAL_NAMES.contains(&host)
                || [".onion", ".local", ".localhost", ".internal"]
                    .iter()
                    .any(|suffix| host.ends_with(suffix));
            if local {
                None
            } else if host.ends_with(".i2p") {
                Some(Network::I2p)
            } else {
                Some(Network::Clearnet)
            }
        }
    }
}

/// The WHATWG URL rule for a host that is not a valid dotted quad yet resolves as IPv4:
/// the system resolver reads `127.1`, `2130706433` and `0x7f.1` as numeric addresses.
fn ends_in_a_number(host: &str) -> bool {
    let last = host.rsplit('.').next().unwrap_or_default();
    last.starts_with("0x") || (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether traffic to `ip` leaves for the public internet or Yggdrasil, counting the IPv4
/// address an IPv4-mapped, NAT64, 6to4 or Teredo address carries. Yggdrasil addresses
/// (0200::/7) count as reachable because the list offers them, so a check made again
/// before writing an entry keeps the Yggdrasil nodes the list showed.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_yggdrasil(ip) || is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let shared = a == 100 && (b & 0xc0) == 64;
    let benchmark = a == 198 && (b & 0xfe) == 18;
    let protocol_assignments = a == 192 && b == 0 && c == 0;
    let reserved = a == 0 || a >= 240;
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || shared
        || benchmark
        || protocol_assignments
        || reserved)
}

/// Yggdrasil hands out addresses from 0200::/7.
fn is_yggdrasil(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0x0200
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let [first, second, ..] = ip.segments();
    let embedded = embedded_v4(ip);
    if !embedded.iter().all(|&v4| is_public_v4(v4)) {
        return false;
    }
    let reserved = (first & 0xff00) == 0 && embedded.is_empty();
    let unique_local = (first & 0xfe00) == 0xfc00;
    let link_local = (first & 0xffc0) == 0xfe80;
    let documentation = first == 0x2001 && second == 0x0db8;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || reserved
        || unique_local
        || link_local
        || documentation)
}

/// The IPv4 addresses a NAT64, 6to4 or Teredo address carries, any of which the
/// traffic may end up at.
fn embedded_v4(ip: Ipv6Addr) -> Vec<Ipv4Addr> {
    let bits = ip.to_bits();
    let v4 = |shift: u32| Ipv4Addr::from_bits((bits >> shift) as u32);
    match ip.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, _, _] => vec![v4(0)],
        [0x2002, ..] => vec![v4(80)],
        [0x2001, 0, ..] => vec![v4(64), Ipv4Addr::from_bits(!(bits as u32))],
        _ => Vec::new(),
    }
}

/// `raw` without brackets, which would end a config section header, or control
/// characters, its whitespace runs collapsed, capped at `MAX_NAME_CHARS`. Quotes and `#`
/// go too, since a config header cannot carry them safely, and so do the invisible format
/// and bidi characters that would make a name read differently from what it is.
fn cleaned_name(raw: &str) -> Option<String> {
    let kept: String = raw
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '[' | ']'
                    | '"'
                    | '\''
                    | '#'
                    | '\u{ad}'
                    | '\u{34f}'
                    | '\u{61c}'
                    | '\u{180e}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
                    | '\u{e0000}'..='\u{e007f}'
            ) && (c.is_whitespace() || !c.is_control())
        })
        .collect();
    let collapsed = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = collapsed.chars().take(MAX_NAME_CHARS).collect();
    let name = capped.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// `name`, or when its lowercase form is in `taken`, the next free `name N`. `next_numbers`
/// remembers the number to try next for each lowercased name, so many duplicates of one
/// name do not each count up from 2 again.
fn unique_name(
    name: &str,
    taken: &mut HashSet<String>,
    next_numbers: &mut HashMap<String, usize>,
) -> String {
    let key = name.to_lowercase();
    if taken.insert(key.clone()) {
        return name.to_string();
    }
    let number = next_numbers.entry(key).or_insert(2);
    loop {
        let suffix = format!(" {number}");
        *number += 1;
        let base: String = name.chars().take(MAX_NAME_CHARS - suffix.len()).collect();
        let candidate = format!("{}{suffix}", base.trim_end());
        if taken.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
}

/// The mesh service runs BackboneInterface only on Linux, so elsewhere a backbone node is
/// written as a TCP client of the same host and port.
fn for_platform(nodes: Vec<Node>, platform: Platform) -> Vec<Candidate> {
    nodes
        .into_iter()
        .map(|node| Candidate {
            written_as: match (node.kind, platform) {
                (Kind::Backbone, Platform::Linux) => Kind::Backbone,
                (Kind::Backbone, _) => Kind::Tcp,
                (kind, _) => kind,
            },
            hidden_reason: match node.network {
                Network::Clearnet => None,
                Network::I2p => Some(Hidden::I2p),
                Network::Yggdrasil => Some(Hidden::Yggdrasil),
            },
            supported_here: true,
            name: node.name,
            kind: node.kind,
            network: node.network,
            host: node.host,
            port: node.port,
            network_name: node.network_name,
            ifac: node.ifac,
        })
        .collect()
}

/// What adding the picked entries changes in the mesh service config.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AddPlan {
    /// Only what the file lacks: adding a block that already exists is refused.
    pub apply: Vec<Change>,
    /// Every pick's `Add` and both discovery settings, which the running service must show
    /// whether or not the file already has them.
    pub intended: Vec<Change>,
    /// The preview rows, in `apply` order; empty when the file already has everything.
    pub rows: Vec<PreviewRow>,
    /// The picked names Coyote already added to the file.
    pub already: Vec<String>,
    /// The discovery settings the file has no key for, which `apply` inserts.
    pub inserted: Vec<Setting>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PreviewRow {
    Add {
        name: String,
        host: String,
        port: Option<u16>,
        keep: bool,
    },
    Set {
        setting: Setting,
        now: Option<String>,
    },
    /// Deletes the key `setting` sets, which still holds what Coyote wrote.
    Unset { setting: Setting },
    Remove {
        name: String,
        host: String,
        port: Option<u16>,
    },
}

/// Interface discovery on, and as many discovered interfaces connected as the
/// recommended setup uses.
const DISCOVERY: [Setting; 2] = [
    Setting::DiscoverInterfaces(true),
    Setting::AutoconnectDiscoveredInterfaces(3),
];

/// The plan for adding `picks` to `rns`; `keep` writes them without `bootstrap_only`, so
/// the mesh service never drops them. Refuses a name the config cannot hold.
pub(crate) fn plan_add(rns: &RnsConfig, picks: &[&Candidate], keep: bool) -> Result<AddPlan> {
    let added: HashSet<&str> = rns.added().collect();
    let mut plan = AddPlan {
        apply: Vec::new(),
        intended: Vec::new(),
        rows: Vec::new(),
        already: Vec::new(),
        inserted: Vec::new(),
    };
    for pick in picks {
        block_name(&pick.name)?;
        let add = Change::Add {
            name: pick.name.clone(),
            settings: interface_settings(pick, keep),
        };
        plan.intended.push(add.clone());
        if added.contains(pick.name.as_str()) {
            plan.already.push(pick.name.clone());
            continue;
        }
        plan.apply.push(add);
        plan.rows.push(PreviewRow::Add {
            name: pick.name.clone(),
            host: pick.host.clone(),
            port: pick.port,
            keep,
        });
    }
    for setting in DISCOVERY {
        plan.intended.push(Change::Set(setting));
        if rns.has_setting(setting) {
            continue;
        }
        let now = rns.setting_now(setting);
        if now.is_none() {
            plan.inserted.push(setting);
        }
        plan.apply.push(Change::Set(setting));
        plan.rows.push(PreviewRow::Set { setting, now });
    }
    Ok(plan)
}

/// The settings of `c`'s config block, in the order the relay template writes them: the
/// type, `enabled`, then where to connect.
pub(crate) fn interface_settings(c: &Candidate, keep: bool) -> Vec<(String, String)> {
    let mut settings = vec![
        ("type", c.written_as.interface_type().to_string()),
        ("enabled", "Yes".to_string()),
    ];
    let port = c.port.map(|port| port.to_string()).unwrap_or_default();
    match c.written_as {
        Kind::Backbone => {
            settings.push(("remote", c.host.clone()));
            settings.push(("target_port", port));
        }
        Kind::Tcp => {
            settings.push(("target_host", c.host.clone()));
            settings.push(("target_port", port));
        }
        Kind::I2p => settings.push(("peers", c.host.clone())),
    }
    if let Some(name) = &c.network_name {
        settings.push(("network_name", name.clone()));
    }
    if !keep {
        settings.push(("bootstrap_only", "Yes".to_string()));
    }
    settings
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

/// A public entry Coyote added to the mesh service config, read back from its block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedEntry {
    pub name: String,
    pub host: String,
    /// `None` for an I2P entry.
    pub port: Option<u16>,
    /// Written without `bootstrap_only`, so the mesh service never drops it.
    pub keep: bool,
}

/// The public entries Coyote added to `rns`, in file order: what `interface_settings`
/// wrote, read back.
pub(crate) fn added_entries(rns: &RnsConfig) -> Vec<AddedEntry> {
    rns.added_blocks()
        .into_iter()
        .map(|(name, settings)| {
            let value = |key: &str| {
                settings
                    .iter()
                    .find(|(found, _)| found == key)
                    .map(|(_, value)| value.as_str())
            };
            AddedEntry {
                host: ["remote", "target_host", "peers"]
                    .into_iter()
                    .find_map(value)
                    .unwrap_or_default()
                    .to_string(),
                port: value("target_port").and_then(|port| port.parse().ok()),
                keep: value("bootstrap_only").and_then(config_bool) != Some(true),
                name,
            }
        })
        .collect()
}

/// How the running mesh service holds one added entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryState {
    Connected,
    NotConnected,
    /// The file has it but the running mesh service does not list it.
    WaitsForRestart,
    /// The mesh service did not answer.
    NotKnown,
}

/// The state of each of `entries` in `list`, the running mesh service's interfaces, or
/// `None` when it did not answer. An entry is matched by its block's name, which rnsd
/// reports as the interface's `short_name`.
pub(crate) fn entry_states(
    entries: &[AddedEntry],
    list: Option<&[InterfaceHosts]>,
) -> Vec<EntryState> {
    entries
        .iter()
        .map(|entry| {
            let Some(list) = list else {
                return EntryState::NotKnown;
            };
            let block = block_name(&entry.name).ok();
            let listed: Vec<&InterfaceHosts> = list
                .iter()
                .filter(|state| block.as_ref() == Some(&state.short_name))
                .collect();
            if listed.is_empty() {
                EntryState::WaitsForRestart
            } else if listed.iter().any(|state| state.online) {
                EntryState::Connected
            } else {
                EntryState::NotConnected
            }
        })
        .collect()
}

/// Whether this machine reaches beyond its own network through the entries Coyote added.
/// Entries the mesh service discovered by itself are not counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WiderNetwork {
    /// Coyote added no public entry.
    OnlyThis,
    /// The added entries online now, by name.
    Connected(Vec<String>),
    NoneConnected {
        added: usize,
    },
    /// The mesh service did not answer.
    NotKnown,
}

/// `states` being `entry_states` of `entries`.
pub(crate) fn wider_network(entries: &[AddedEntry], states: &[EntryState]) -> WiderNetwork {
    if entries.is_empty() {
        return WiderNetwork::OnlyThis;
    }
    let connected: Vec<String> = entries
        .iter()
        .zip(states)
        .filter(|(_, state)| **state == EntryState::Connected)
        .map(|(entry, _)| entry.name.clone())
        .collect();
    if !connected.is_empty() {
        WiderNetwork::Connected(connected)
    } else if states.contains(&EntryState::NotKnown) {
        WiderNetwork::NotKnown
    } else {
        WiderNetwork::NoneConnected {
            added: entries.len(),
        }
    }
}

/// The wider network of the config `rns`, or of none when it could not be read. The mesh
/// service is asked only when Coyote added an entry.
pub(crate) async fn read_wider(
    rns: Option<&RnsConfig>,
    probe: &dyn InterfaceProbe,
) -> WiderNetwork {
    let entries = rns.map(added_entries).unwrap_or_default();
    if entries.is_empty() {
        return WiderNetwork::OnlyThis;
    }
    let list = probe.interface_states().await;
    wider_network(&entries, &entry_states(&entries, list.as_deref()))
}

/// The entry Coyote added that `name` names: the exact name, else the one name that
/// matches it ignoring case.
pub(crate) fn added_entry(rns: &RnsConfig, name: &str) -> Option<AddedEntry> {
    let entries = added_entries(rns);
    if let Some(exact) = entries.iter().find(|entry| entry.name == name) {
        return Some(exact.clone());
    }
    let wanted = name.to_lowercase();
    let mut matches = entries
        .into_iter()
        .filter(|entry| entry.name.to_lowercase() == wanted);
    match (matches.next(), matches.next()) {
        (Some(entry), None) => Some(entry),
        _ => None,
    }
}

/// Whether `entry` is the only entry Coyote added while discovery is on, so removing it
/// leaves the mesh service finding entries nobody picked.
pub(crate) fn is_last_with_discovery(rns: &RnsConfig, entry: &AddedEntry) -> bool {
    rns.added().eq([entry.name.as_str()]) && rns.has_setting(Setting::DiscoverInterfaces(true))
}

/// What removing an added entry changes in the mesh service config.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RemovePlan {
    pub apply: Vec<Change>,
    /// The preview rows, in `apply` order.
    pub rows: Vec<PreviewRow>,
    /// The keys to drop from the record of what Coyote wrote once `apply` is written: the
    /// ones it deletes, and the ones no longer as Coyote wrote them.
    pub forget: Vec<String>,
}

/// The plan for removing `entry` from `rns`; `discovery_off` also turns discovery off.
/// Turning it off deletes each discovery key `written` says Coyote wrote while it still
/// holds that value; otherwise `discover_interfaces` is set to No and the count is left.
pub(crate) fn plan_remove(
    rns: &RnsConfig,
    entry: &AddedEntry,
    discovery_off: bool,
    written: &BTreeMap<String, String>,
) -> RemovePlan {
    let mut plan = RemovePlan {
        apply: vec![Change::Remove {
            name: entry.name.clone(),
        }],
        rows: vec![PreviewRow::Remove {
            name: entry.name.clone(),
            host: entry.host.clone(),
            port: entry.port,
        }],
        forget: Vec::new(),
    };
    if !discovery_off {
        return plan;
    }
    for setting in DISCOVERY {
        let now = rns.setting_now(setting);
        let wrote = written.get(setting.key());
        if wrote.is_some() {
            plan.forget.push(setting.key().to_string());
        }
        // A recorded key the user has deleted since is already gone, so nothing is written.
        if wrote.is_some() && now.is_none() {
            continue;
        }
        if wrote.is_some_and(|wrote| now.as_ref() == Some(wrote) && *wrote == setting.value()) {
            plan.apply.push(Change::Unset(setting));
            plan.rows.push(PreviewRow::Unset { setting });
        } else if let Setting::DiscoverInterfaces(_) = setting {
            let off = Setting::DiscoverInterfaces(false);
            plan.apply.push(Change::Set(off));
            plan.rows.push(PreviewRow::Set { setting: off, now });
        }
    }
    plan
}

/// Whether the list offers `c`: a hidden entry only when `show_all`, and never one whose
/// access code is a passphrase the list does not carry.
pub(crate) fn offerable(c: &Candidate, show_all: bool) -> bool {
    (show_all || c.hidden_reason.is_none()) && !(c.ifac && c.network_name.is_none())
}

/// Who most likely runs `host`: an IP address stands for itself, a name for its last two
/// labels. A name under a two-label public suffix such as `co.uk` therefore shares its
/// key with every other name there, which can only make two picks look more alike.
pub(crate) fn operator_key(host: &str) -> String {
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.parse::<IpAddr>().is_ok() {
        return host.to_string();
    }
    let labels: Vec<&str> = host.rsplitn(3, '.').collect();
    labels
        .iter()
        .take(2)
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join(".")
}

/// Up to two offerable entries run by different operators, walking `entries` from
/// `start` and wrapping around, so a random `start` spreads the load.
pub(crate) fn pick_for_me(entries: &[Candidate], start: usize) -> Vec<&Candidate> {
    let mut picked: Vec<&Candidate> = Vec::new();
    let mut operators = HashSet::new();
    let len = entries.len();
    for offset in 0..len {
        let entry = &entries[(start % len + offset) % len];
        if offerable(entry, false) && operators.insert(operator_key(&entry.host)) {
            picked.push(entry);
            if picked.len() == 2 {
                break;
            }
        }
    }
    picked
}

#[async_trait]
pub(crate) trait HostResolver: Send + Sync {
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<IpAddr>>;
}

pub(crate) struct SystemResolver;

#[async_trait]
impl HostResolver for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<IpAddr>> {
        // A test hands in a fake; this keeps one that forgets from resolving names.
        if cfg!(test) {
            return Err(io::Error::other("a test never resolves a host name"));
        }
        Ok(tokio::net::lookup_host((host, port))
            .await?
            .map(|addr| addr.ip())
            .collect())
    }
}

/// The first pick whose host name now resolves to an address off the public internet.
/// I2P names and IP addresses were checked when the list was cleaned, and a name that
/// does not resolve is let through: the mesh service fails to connect to it on its own.
pub(crate) async fn first_private<'a>(
    resolver: &dyn HostResolver,
    picks: &[&'a Candidate],
) -> Option<&'a Candidate> {
    for pick in picks {
        if pick.network == Network::I2p || pick.host.parse::<IpAddr>().is_ok() {
            continue;
        }
        let Ok(addresses) = resolver.resolve(&pick.host, pick.port.unwrap_or(0)).await else {
            continue;
        };
        if addresses.iter().any(|ip| !is_public_ip(*ip)) {
            return Some(pick);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::MeshRnsd;
    use crate::config::rns_block;
    use crate::mesh::RnsdLocator;
    use crate::mesh::test_support::TempDir;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WRITE_ENV: &str = "COYOTE_MESH_PUBLIC_NODES_WRITE";
    const REFRESH: &str =
        "COYOTE_MESH_PUBLIC_NODES_WRITE=1 cargo test --bin coyote -- --ignored mesh::public_nodes";

    fn backbone(name: &str, host: &str, port: u16) -> Value {
        json!({
            "id": 1, "name": name, "type": "backbone", "typeName": "BackboneInterface",
            "network": "clearnet", "host": host, "port": port, "status": "online",
            "config": format!(
                "[[{name}]]\n  type = BackboneInterface\n  enabled = yes\n  remote = {host}\n  target_port = {port}"
            ),
        })
    }

    fn tcp(name: &str, host: &str, port: u16) -> Value {
        json!({
            "id": 2, "name": name, "type": "tcp", "typeName": "TCPClientInterface",
            "network": "clearnet", "host": host, "port": port, "status": "online",
            "config": format!(
                "[[{name}]]\n  type = TCPClientInterface\n  enabled = yes\n  target_host = {host}\n  target_port = {port}"
            ),
        })
    }

    fn i2p(name: &str, host: &str) -> Value {
        json!({
            "id": 3, "name": name, "type": "i2p", "typeName": "I2PInterface",
            "network": "i2p", "host": host, "port": null, "status": "online",
            "config": format!("[[{name}]]\n  type = I2PInterface\n  enabled = yes\n  peers = {host}"),
        })
    }

    fn with(mut row: Value, key: &str, value: Value) -> Value {
        row[key] = value;
        row
    }

    fn without(mut row: Value, key: &str) -> Value {
        row.as_object_mut().unwrap().remove(key);
        row
    }

    fn directory(rows: Vec<Value>) -> String {
        json!({ "data": rows }).to_string()
    }

    fn kept(rows: Vec<Value>) -> Vec<Node> {
        clean(parse_directory(&directory(rows)).unwrap())
    }

    fn names(nodes: &[Node]) -> Vec<&str> {
        nodes.iter().map(|node| node.name.as_str()).collect()
    }

    #[test]
    fn a_directory_keeps_only_the_rows_that_agree_with_themselves() {
        let nodes = kept(vec![
            backbone("Backbone", "rns.example.org", 7242),
            tcp("Tcp", "tcp.example.org", 4242),
            i2p("I2P hub", "abcdef.b32.i2p"),
            without(tcp("No status", "a.example.org", 4242), "status"),
            without(tcp("No type name", "b.example.org", 4242), "typeName"),
            without(tcp("No config", "c.example.org", 4242), "config"),
            with(
                tcp("Config in another case", "d.example.org", 4242),
                "config",
                json!("type = TCPClientInterface\ntarget_host = D.Example.ORG\ntarget_port = 4242"),
            ),
            with(
                tcp("Offline", "e.example.org", 4242),
                "status",
                json!("offline"),
            ),
            without(
                with(
                    tcp("Unknown kind", "f.example.org", 4242),
                    "type",
                    json!("udp"),
                ),
                "typeName",
            ),
            with(
                tcp("Type name disagrees", "g.example.org", 4242),
                "typeName",
                json!("BackboneInterface"),
            ),
            with(
                tcp("Config type disagrees", "h.example.org", 4242),
                "config",
                json!("type = BackboneInterface\nremote = h.example.org\ntarget_port = 4242"),
            ),
            with(
                tcp("Config host disagrees", "i.example.org", 4242),
                "config",
                json!(
                    "type = TCPClientInterface\ntarget_host = other.example.org\ntarget_port = 4242"
                ),
            ),
            with(
                backbone("Config port disagrees", "j.example.org", 4242),
                "config",
                json!("type = BackboneInterface\nremote = j.example.org\ntarget_port = 4243"),
            ),
            with(tcp("No port", "k.example.org", 4242), "port", Value::Null),
            with(tcp("Port zero", "l.example.org", 4242), "port", json!(0)),
            with(
                tcp("Port out of range", "m.example.org", 4242),
                "port",
                json!(70000),
            ),
            with(
                tcp("Port as text", "n.example.org", 4242),
                "port",
                json!("4242"),
            ),
            i2p("I2P on an address", "202:4091:143d:7eec:c5d6:eaf4:8f6:aac1"),
            tcp("Tcp to an I2P name", "esej6zzo.b32.i2p", 4242),
            tcp("", "o.example.org", 4242),
            tcp(" [[ ]] ", "p.example.org", 4242),
            tcp("Empty host", "", 4242),
            tcp("Host with a space", "q example.org", 4242),
            tcp("Host with a slash", "r.example.org/x", 4242),
        ]);
        assert_eq!(
            names(&nodes),
            [
                "Backbone",
                "Tcp",
                "I2P hub",
                "No status",
                "No type name",
                "No config",
                "Config in another case",
            ]
        );
        assert_eq!(
            nodes[2],
            Node {
                name: "I2P hub".to_string(),
                kind: Kind::I2p,
                network: Network::I2p,
                host: "abcdef.b32.i2p".to_string(),
                port: None,
                network_name: None,
                ifac: false,
            }
        );
        assert_eq!(nodes[6].host, "d.example.org");
    }

    #[test]
    fn a_body_that_is_not_a_directory_is_an_error() {
        for body in ["not json", "{}", r#"{"data": 3}"#] {
            assert!(parse_directory(body).is_err(), "{body}");
        }
        assert!(
            parse_directory(r#"{"data": [], "extra": 1}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_first_row_for_an_address_wins_and_names_stay_unique() {
        let nodes = kept(vec![
            tcp("Hub", "rns.example.org", 4242),
            backbone("Hub again", "RNS.example.org.", 4242),
            tcp("hub", "other.example.org", 4242),
            tcp("HUB", "third.example.org", 4242),
            tcp("Hub 2", "fourth.example.org", 4242),
            tcp("Hub", "rns.example.org", 4343),
        ]);
        assert_eq!(names(&nodes), ["Hub", "hub 2", "HUB 3", "Hub 2 2", "Hub 4"]);
        assert_eq!(nodes[0].kind, Kind::Tcp);
        assert_eq!(nodes[4].port, Some(4343));
    }

    #[test]
    fn a_mapped_ipv4_address_is_the_same_address_as_its_plain_form() {
        let nodes = kept(vec![
            tcp("Mapped", "::ffff:1.2.3.4", 4242),
            tcp("Plain", "1.2.3.4", 4242),
            tcp("Other port", "[::FFFF:1.2.3.4]", 4343),
        ]);
        assert_eq!(names(&nodes), ["Mapped", "Other port"]);
        assert!(nodes.iter().all(|node| node.host == "1.2.3.4"));
    }

    #[test]
    fn names_lose_brackets_and_control_characters_and_are_capped() {
        assert_eq!(
            cleaned_name("  [[My]]\tnode\u{7}  x "),
            Some("My node x".to_string())
        );
        assert_eq!(
            cleaned_name("\u{212e} ecce \u{212e}"),
            Some("\u{212e} ecce \u{212e}".to_string())
        );
        assert_eq!(cleaned_name(" \u{1b} "), None);
        let long = "n".repeat(100);
        assert_eq!(cleaned_name(&long).unwrap().chars().count(), MAX_NAME_CHARS);
        let mut taken = HashSet::new();
        let mut next = HashMap::new();
        let capped = cleaned_name(&long).unwrap();
        assert_eq!(unique_name(&capped, &mut taken, &mut next), capped);
        let second = unique_name(&capped, &mut taken, &mut next);
        assert_eq!(second.chars().count(), MAX_NAME_CHARS);
        assert!(second.ends_with(" 2"));
    }

    #[test]
    fn many_duplicate_names_are_numbered_in_order() {
        let mut taken = HashSet::new();
        let mut next = HashMap::new();
        let numbered: Vec<String> = (0..500)
            .map(|_| unique_name("x", &mut taken, &mut next))
            .collect();
        assert_eq!(numbered[0], "x");
        assert_eq!(numbered[1], "x 2");
        assert_eq!(numbered[499], "x 500");
        assert!(
            numbered[1..]
                .iter()
                .zip(2..)
                .all(|(name, number)| *name == format!("x {number}"))
        );
    }

    #[test]
    fn a_numbered_name_already_taken_is_skipped() {
        let mut taken = HashSet::new();
        let mut next = HashMap::new();
        let numbered: Vec<String> = ["x", "X 2", "x", "x", "x 2"]
            .iter()
            .map(|name| unique_name(name, &mut taken, &mut next))
            .collect();
        assert_eq!(numbered, ["x", "X 2", "x 3", "x 4", "x 2 2"]);
    }

    #[test]
    fn names_lose_format_characters_quotes_and_hashes() {
        for c in [
            '\u{200b}',
            '\u{200f}',
            '\u{202a}',
            '\u{202e}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{2069}',
            '\u{feff}',
            '\u{61c}',
            '\u{ad}',
            '\u{34f}',
            '\u{180e}',
            '\u{e0000}',
            '\u{e0041}',
            '\u{e007f}',
            '"',
            '\'',
            '#',
        ] {
            assert_eq!(
                cleaned_name(&format!("a{c}b")),
                Some("ab".to_string()),
                "{c:?}"
            );
            assert_eq!(cleaned_name(&format!(" {c}{c} ")), None, "{c:?}");
        }
        assert_eq!(
            cleaned_name("Kor\u{2019}s \"#1\" node"),
            Some("Kor\u{2019}s 1 node".to_string())
        );
    }

    #[test]
    fn a_network_name_outside_the_safe_characters_is_dropped_but_the_node_kept() {
        let named = |value: &str| {
            with(
                tcp("Named", "a.example.org", 4242),
                "config",
                json!(format!(
                    "type = TCPClientInterface\ntarget_host = a.example.org\ntarget_port = 4242\nnetwork_name = {value}"
                )),
            )
        };
        let longest = "n".repeat(MAX_NETWORK_NAME_CHARS);
        for value in ["My net-1_x.y", longest.as_str()] {
            let nodes = kept(vec![named(value)]);
            assert_eq!(nodes[0].network_name.as_deref(), Some(value));
            assert!(nodes[0].ifac);
        }
        let overlong = "n".repeat(MAX_NETWORK_NAME_CHARS + 1);
        for value in [
            "mesh#1",
            "a,b",
            "\"q\"",
            "'q'",
            "[x]",
            "x]",
            overlong.as_str(),
        ] {
            let nodes = kept(vec![named(value)]);
            assert_eq!(nodes.len(), 1, "{value} dropped the node");
            assert_eq!(nodes[0].network_name, None, "{value} was kept");
            assert!(nodes[0].ifac, "{value}");
        }
    }

    #[test]
    fn hosts_off_the_public_internet_are_dropped() {
        for host in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "100.64.0.1",
            "100.127.255.254",
            "198.18.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "[::1]",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "febf::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "127.1",
            "2130706433",
            "0x7f000001",
            "0X7F000001",
            "0x7f.1",
            "10.1",
            "017700000001",
            "010.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
            "2002:a00:1::1",
            "2002:c0a8:101::1",
            "2001:0:4136:e378:8000:63bf:f5ff:fffe",
            "2001:0:a00:1:8000:63bf:f7f7:f7f7",
            "localhost",
            "localhost.localdomain",
            "ip6-localhost",
            "ip6-loopback",
            "127.1..",
            "localhost..",
            "x.onion..",
            "a..b",
            "box.local",
            "box.localhost",
            "box.internal",
            "abcdef.onion",
            "1:2:3",
            "host:4242",
        ] {
            assert!(
                kept(vec![tcp("Node", host, 4242)]).is_empty(),
                "{host} was kept"
            );
        }
        for (host, shown) in [
            ("46.17.104.181", "46.17.104.181"),
            ("100.128.0.1", "100.128.0.1"),
            ("2a01:4f8::1", "2a01:4f8::1"),
            ("[2A01:4F8::1]", "2a01:4f8::1"),
            ("::ffff:8.8.8.8", "8.8.8.8"),
            ("64:ff9b::808:808", "64:ff9b::808:808"),
            ("2002:808:808::1", "2002:808:808::1"),
            (
                "2001:0:4136:e378:8000:63bf:f7f7:f7f7",
                "2001:0:4136:e378:8000:63bf:f7f7:f7f7",
            ),
            ("Rns.Example.ORG.", "rns.example.org"),
            ("1password.example.com", "1password.example.com"),
        ] {
            let nodes = kept(vec![without(tcp("Node", host, 4242), "config")]);
            assert_eq!(nodes.len(), 1, "{host} was dropped");
            assert_eq!(nodes[0].host, shown);
            assert_eq!(nodes[0].network, Network::Clearnet);
        }
    }

    #[test]
    fn only_addresses_reachable_from_outside_count_as_public() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "::1",
            "fd00::1",
            "::ffff:192.168.1.1",
            "64:ff9b::a00:1",
            "2002:a00:1::1",
            "2001:0:4136:e378:8000:63bf:f5ff:fffe",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip} counted as public");
        }
        for ip in [
            "8.8.8.8",
            "2a01:4f8::1",
            "::ffff:8.8.8.8",
            "202:c6ff:5e33:94ca:512f:b192:36f3:1045",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip} counted as private");
        }
    }

    #[test]
    fn yggdrasil_and_i2p_nodes_are_kept_and_hidden() {
        let nodes = kept(vec![
            tcp("Ygg", "202:c6ff:5e33:94ca:512f:b192:36f3:1045", 4343),
            backbone("Ygg backbone", "[0200:0cea:0010::1]", 4242),
            i2p("I2P", "abcdef.b32.i2p"),
            tcp("Clearnet", "rns.example.org", 4242),
        ]);
        assert_eq!(nodes[1].host, "200:cea:10::1");
        let entries = for_platform(nodes, Platform::Linux);
        let shown: Vec<_> = entries
            .iter()
            .map(|entry| (entry.network, entry.hidden_reason, entry.supported_here))
            .collect();
        assert_eq!(
            shown,
            [
                (Network::Yggdrasil, Some(Hidden::Yggdrasil), true),
                (Network::Yggdrasil, Some(Hidden::Yggdrasil), true),
                (Network::I2p, Some(Hidden::I2p), true),
                (Network::Clearnet, None, true),
            ]
        );
    }

    #[test]
    fn backbone_is_written_as_tcp_off_linux() {
        let nodes = kept(vec![
            backbone("Backbone", "rns.example.org", 4242),
            tcp("Tcp", "tcp.example.org", 4242),
            i2p("I2P", "abcdef.b32.i2p"),
        ]);
        for (platform, backbone_as) in [
            (Platform::Linux, Kind::Backbone),
            (Platform::MacOs, Kind::Tcp),
            (Platform::Windows, Kind::Tcp),
            (Platform::Other, Kind::Tcp),
        ] {
            let written: Vec<_> = for_platform(nodes.clone(), platform)
                .iter()
                .map(|entry| (entry.kind, entry.written_as))
                .collect();
            assert_eq!(
                written,
                [
                    (Kind::Backbone, backbone_as),
                    (Kind::Tcp, Kind::Tcp),
                    (Kind::I2p, Kind::I2p),
                ],
                "{platform:?}"
            );
        }
        let expected = if cfg!(any(target_os = "linux", target_os = "android")) {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else {
            Platform::Other
        };
        assert_eq!(Platform::current(), expected);
    }

    #[test]
    fn an_interface_access_code_is_flagged_and_its_passphrase_never_kept() {
        let nodes = kept(vec![
            with(
                tcp("Named", "a.example.org", 4242),
                "config",
                json!(
                    "type = TCPClientInterface\ntarget_host = a.example.org\ntarget_port = 4242\nnetwork_name = meshnet\npassphrase = hunter2"
                ),
            ),
            with(
                tcp("Passphrase only", "b.example.org", 4242),
                "config",
                json!("type = TCPClientInterface\npassphrase = hunter2"),
            ),
            tcp("Open", "c.example.org", 4242),
        ]);
        let codes: Vec<_> = nodes
            .iter()
            .map(|node| (node.network_name.as_deref(), node.ifac))
            .collect();
        assert_eq!(
            codes,
            [(Some("meshnet"), true), (None, true), (None, false)]
        );
        let json = snapshot_json(&nodes, SystemTime::UNIX_EPOCH, DIRECTORY_URL);
        assert!(!json.contains("hunter2"), "{json}");
        let (_, raw) = parse_snapshot(&json).unwrap();
        assert_eq!(clean(raw), nodes);
    }

    #[test]
    fn a_snapshot_escapes_every_non_ascii_character() {
        let nodes = kept(vec![tcp(
            "\u{212e} Kor\u{2019}s \u{1f600}",
            "a.example.org",
            4242,
        )]);
        let json = snapshot_json(&nodes, SystemTime::UNIX_EPOCH, DIRECTORY_URL);
        assert!(json.is_ascii());
        assert!(
            json.contains(r#""name": "\u212e Kor\u2019s \ud83d\ude00""#),
            "{json}"
        );
        assert!(json.starts_with("{\n  \"fetched\": \"1970-01-01T00:00:00Z\",\n"));
        assert!(json.ends_with("}\n"));
        let (fetched, raw) = parse_snapshot(&json).unwrap();
        assert_eq!(fetched, Some(SystemTime::UNIX_EPOCH));
        assert_eq!(clean(raw), nodes);
    }

    #[test]
    fn the_bundled_list_is_clean_and_canonical() {
        let snapshot: Snapshot = serde_json::from_str(BUNDLED).unwrap();
        assert_eq!(snapshot.source, DIRECTORY_URL);
        let fetched = parse_rfc3339(&snapshot.fetched).expect("the fetched time parses");
        let (_, raw) = parse_snapshot(BUNDLED).unwrap();
        let listed = raw.len();
        let nodes = clean(raw);
        assert_eq!(
            nodes.len(),
            listed,
            "the bundled list holds a node cleaning drops"
        );
        assert!(
            nodes.iter().any(|node| node.network == Network::Clearnet),
            "the bundled list has no clearnet node"
        );
        assert!(
            snapshot_json(&nodes, fetched, &snapshot.source) == BUNDLED,
            "the bundled list is not in its canonical form; refresh it with `{REFRESH}`"
        );
        let list = bundled(Platform::Linux);
        assert_eq!(list.source, ListSource::Bundled);
        assert_eq!(list.fetched_at, Some(fetched));
        assert_eq!(list.live_error, None);
        assert_eq!(list.entries, for_platform(nodes, Platform::Linux));
    }

    #[test]
    fn the_sources_read_as_plain_words() {
        assert_eq!(ListSource::Live.to_string(), "the live directory");
        assert_eq!(ListSource::Bundled.to_string(), "the bundled list");
    }

    fn candidate(name: &str, host: &str) -> Candidate {
        Candidate {
            name: name.to_string(),
            kind: Kind::Tcp,
            written_as: Kind::Tcp,
            network: Network::Clearnet,
            host: host.to_string(),
            port: Some(4242),
            network_name: None,
            ifac: false,
            supported_here: true,
            hidden_reason: None,
        }
    }

    fn settings(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn each_kind_is_written_in_the_relay_templates_key_order() {
        let tcp = candidate("Tcp", "tcp.example.org");
        assert_eq!(
            interface_settings(&tcp, false),
            settings(&[
                ("type", "TCPClientInterface"),
                ("enabled", "Yes"),
                ("target_host", "tcp.example.org"),
                ("target_port", "4242"),
                ("bootstrap_only", "Yes"),
            ])
        );
        let backbone = Candidate {
            kind: Kind::Backbone,
            written_as: Kind::Backbone,
            network_name: Some("meshnet".to_string()),
            ifac: true,
            ..candidate("Backbone", "rns.example.org")
        };
        assert_eq!(
            interface_settings(&backbone, true),
            settings(&[
                ("type", "BackboneInterface"),
                ("enabled", "Yes"),
                ("remote", "rns.example.org"),
                ("target_port", "4242"),
                ("network_name", "meshnet"),
            ])
        );
        let backbone_as_tcp = Candidate {
            written_as: Kind::Tcp,
            ..backbone
        };
        assert_eq!(
            interface_settings(&backbone_as_tcp, true)[..4],
            settings(&[
                ("type", "TCPClientInterface"),
                ("enabled", "Yes"),
                ("target_host", "rns.example.org"),
                ("target_port", "4242"),
            ])
        );
        let i2p = Candidate {
            kind: Kind::I2p,
            written_as: Kind::I2p,
            network: Network::I2p,
            port: None,
            hidden_reason: Some(Hidden::I2p),
            ..candidate("I2P", "abcdef.b32.i2p")
        };
        assert_eq!(
            interface_settings(&i2p, false),
            settings(&[
                ("type", "I2PInterface"),
                ("enabled", "Yes"),
                ("peers", "abcdef.b32.i2p"),
                ("bootstrap_only", "Yes"),
            ])
        );
    }

    /// The template as the mesh service's config, read through `locate`.
    fn rns_config(dir: &TempDir, text: &str) -> RnsConfig {
        std::fs::write(dir.path.join("config"), text).unwrap();
        let locator = RnsdLocator {
            dir_override: Some(dir.path.clone()),
        };
        rns_block::locate(&locator, &MeshRnsd::default()).unwrap()
    }

    const TEMPLATE: &str = include_str!("../../scripts/reticulum.config.tmpl");

    #[test]
    fn a_plan_adds_only_what_the_file_lacks_but_intends_everything() {
        let dir = TempDir::new("public-nodes-plan");
        let a = candidate("A", "a.example.org");
        let b = candidate("B", "b.example.net");
        let discovery = [
            Change::Set(Setting::DiscoverInterfaces(true)),
            Change::Set(Setting::AutoconnectDiscoveredInterfaces(3)),
        ];
        let add = |c: &Candidate| Change::Add {
            name: c.name.clone(),
            settings: interface_settings(c, false),
        };
        let mut intended = vec![add(&a), add(&b)];
        intended.extend(discovery.clone());

        let rns = rns_config(&dir, TEMPLATE);
        let plan = plan_add(&rns, &[&a, &b], false).unwrap();
        assert_eq!(plan.apply, intended);
        assert_eq!(plan.intended, intended);
        assert!(plan.already.is_empty());
        assert_eq!(plan.inserted, DISCOVERY);
        assert_eq!(
            plan.rows,
            [
                PreviewRow::Add {
                    name: "A".to_string(),
                    host: "a.example.org".to_string(),
                    port: Some(4242),
                    keep: false,
                },
                PreviewRow::Add {
                    name: "B".to_string(),
                    host: "b.example.net".to_string(),
                    port: Some(4242),
                    keep: false,
                },
                PreviewRow::Set {
                    setting: Setting::DiscoverInterfaces(true),
                    now: None,
                },
                PreviewRow::Set {
                    setting: Setting::AutoconnectDiscoveredInterfaces(3),
                    now: None,
                },
            ]
        );
        rns.apply(&plan.apply).unwrap();

        let rns = rns_config(
            &dir,
            &std::fs::read_to_string(dir.path.join("config")).unwrap(),
        );
        let again = plan_add(&rns, &[&a, &b], false).unwrap();
        assert!(again.apply.is_empty());
        assert!(again.rows.is_empty());
        assert!(again.inserted.is_empty());
        assert_eq!(again.intended, intended);
        assert_eq!(again.already, ["A", "B"]);

        let text = TEMPLATE.replace(
            "instance_name = default\n",
            "instance_name = default\ndiscover_interfaces = No\n",
        );
        let rns = rns_config(&dir, &text);
        let plan = plan_add(&rns, &[&a], true).unwrap();
        assert_eq!(plan.inserted, [Setting::AutoconnectDiscoveredInterfaces(3)]);
        assert_eq!(
            plan.rows[1],
            PreviewRow::Set {
                setting: Setting::DiscoverInterfaces(true),
                now: Some("No".to_string()),
            }
        );
        let PreviewRow::Add { keep, .. } = &plan.rows[0] else {
            panic!("the first row is no add: {:?}", plan.rows);
        };
        assert!(*keep);
    }

    #[test]
    fn a_plan_refuses_a_name_the_config_cannot_hold() {
        let dir = TempDir::new("public-nodes-bad-name");
        let rns = rns_config(&dir, TEMPLATE);
        let bad = candidate("A, B", "a.example.org");
        assert!(plan_add(&rns, &[&bad], false).is_err());
    }

    /// `rns` with `picks` added by `plan_add`, read back from the written file.
    fn added(dir: &TempDir, text: &str, picks: &[&Candidate], keep: bool) -> RnsConfig {
        let rns = rns_config(dir, text);
        rns.apply(&plan_add(&rns, picks, keep).unwrap().apply)
            .unwrap();
        rns_config(
            dir,
            &std::fs::read_to_string(dir.path.join("config")).unwrap(),
        )
    }

    fn added_entry_of(name: &str, host: &str, port: Option<u16>, keep: bool) -> AddedEntry {
        AddedEntry {
            name: name.to_string(),
            host: host.to_string(),
            port,
            keep,
        }
    }

    #[test]
    fn every_kind_of_written_entry_reads_back_with_its_address_and_how_long_it_is_kept() {
        let dir = TempDir::new("public-nodes-added");
        let backbone = Candidate {
            written_as: Kind::Backbone,
            ..candidate("Back", "b.example.net")
        };
        let i2p = Candidate {
            written_as: Kind::I2p,
            port: None,
            ..candidate("Hidden", "abc.b32.i2p")
        };
        let tcp = candidate("Tcp", "t.example.org");
        let rns = added(&dir, TEMPLATE, &[&backbone, &i2p], false);
        let text = std::fs::read_to_string(dir.path.join("config")).unwrap();
        let rns_kept = added(&dir, &text, &[&tcp], true);

        assert_eq!(
            added_entries(&rns),
            [
                added_entry_of("Back", "b.example.net", Some(4242), false),
                added_entry_of("Hidden", "abc.b32.i2p", None, false),
            ]
        );
        assert_eq!(
            added_entries(&rns_kept)[2],
            added_entry_of("Tcp", "t.example.org", Some(4242), true)
        );
        assert!(added_entries(&rns_config(&dir, TEMPLATE)).is_empty());
    }

    fn listed(short_name: &str, online: bool) -> InterfaceHosts {
        InterfaceHosts {
            name: format!("TCPInterface[{short_name}]"),
            short_name: short_name.to_string(),
            kind: "TCPClientInterface".to_string(),
            hosts: None,
            online,
            spawned: false,
        }
    }

    #[test]
    fn an_entry_is_connected_when_any_of_its_listings_is_online() {
        let entries = [
            added_entry_of("A", "a.example.org", Some(4242), false),
            added_entry_of("B", "b.example.org", Some(4242), false),
            added_entry_of("C", "c.example.org", Some(4242), true),
        ];
        let list = [
            listed("Coyote: A", false),
            listed("Coyote: A", true),
            listed("Coyote: B", false),
            listed("C", true),
        ];
        assert_eq!(
            entry_states(&entries, Some(&list)),
            [
                EntryState::Connected,
                EntryState::NotConnected,
                EntryState::WaitsForRestart,
            ]
        );
        assert_eq!(
            entry_states(&entries, None),
            [EntryState::NotKnown; 3],
            "no answer leaves every state unknown"
        );
    }

    #[test]
    fn the_wider_network_counts_only_the_entries_coyote_added() {
        let a = added_entry_of("A", "a.example.org", Some(4242), false);
        let b = added_entry_of("B", "b.example.org", Some(4242), false);
        let both = [a.clone(), b.clone()];
        assert_eq!(wider_network(&[], &[]), WiderNetwork::OnlyThis);
        assert_eq!(
            wider_network(&both, &[EntryState::Connected, EntryState::Connected]),
            WiderNetwork::Connected(vec!["A".to_string(), "B".to_string()])
        );
        assert_eq!(
            wider_network(&both, &[EntryState::NotConnected, EntryState::Connected]),
            WiderNetwork::Connected(vec!["B".to_string()])
        );
        assert_eq!(
            wider_network(
                &both,
                &[EntryState::NotConnected, EntryState::WaitsForRestart]
            ),
            WiderNetwork::NoneConnected { added: 2 }
        );
        assert_eq!(
            wider_network(&both, &[EntryState::NotKnown, EntryState::NotKnown]),
            WiderNetwork::NotKnown
        );
    }

    /// Answers with `answer` and counts the questions.
    struct Probe {
        answer: Option<Vec<InterfaceHosts>>,
        asked: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl InterfaceProbe for Probe {
        async fn interface_states(&self) -> Option<Vec<InterfaceHosts>> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.answer.clone()
        }
    }

    fn probe(answer: Option<Vec<InterfaceHosts>>) -> Probe {
        Probe {
            answer,
            asked: Default::default(),
        }
    }

    #[tokio::test]
    async fn the_mesh_service_is_asked_only_when_coyote_added_an_entry() {
        let dir = TempDir::new("public-nodes-wider");
        let never = probe(Some(vec![listed("Coyote: A", true)]));
        assert_eq!(read_wider(None, &never).await, WiderNetwork::OnlyThis);
        let template = rns_config(&dir, TEMPLATE);
        assert_eq!(
            read_wider(Some(&template), &never).await,
            WiderNetwork::OnlyThis
        );
        assert_eq!(never.asked.into_inner(), 0);

        let rns = added(&dir, TEMPLATE, &[&candidate("A", "a.example.org")], false);
        let online = probe(Some(vec![listed("Coyote: A", true)]));
        assert_eq!(
            read_wider(Some(&rns), &online).await,
            WiderNetwork::Connected(vec!["A".to_string()])
        );
        assert_eq!(online.asked.into_inner(), 1);
        assert_eq!(
            read_wider(Some(&rns), &probe(None)).await,
            WiderNetwork::NotKnown
        );
    }

    #[test]
    fn an_exact_name_wins_and_otherwise_one_name_must_match_ignoring_case() {
        let dir = TempDir::new("public-nodes-lookup");
        let rns = added(
            &dir,
            TEMPLATE,
            &[
                &candidate("Hub", "a.example.org"),
                &candidate("hub", "b.example.org"),
                &candidate("Relay", "c.example.org"),
            ],
            false,
        );
        let host = |name: &str| added_entry(&rns, name).map(|entry| entry.host);
        assert_eq!(host("Hub").as_deref(), Some("a.example.org"));
        assert_eq!(host("hub").as_deref(), Some("b.example.org"));
        assert_eq!(host("HUB"), None, "two names match ignoring case");
        assert_eq!(host("relay").as_deref(), Some("c.example.org"));
        assert_eq!(host("Nope"), None);
    }

    #[test]
    fn removing_the_last_entry_with_discovery_on_can_turn_discovery_off_too() {
        let dir = TempDir::new("public-nodes-remove");
        let a = candidate("A", "a.example.org");
        let b = candidate("B", "b.example.org");
        let rns = added(&dir, TEMPLATE, &[&a], false);
        let entry = added_entry(&rns, "A").unwrap();
        assert!(is_last_with_discovery(&rns, &entry));
        let remove = Change::Remove {
            name: "A".to_string(),
        };
        let row = PreviewRow::Remove {
            name: "A".to_string(),
            host: "a.example.org".to_string(),
            port: Some(4242),
        };
        assert_eq!(
            plan_remove(&rns, &entry, true, &BTreeMap::new()),
            RemovePlan {
                apply: vec![
                    remove.clone(),
                    Change::Set(Setting::DiscoverInterfaces(false))
                ],
                rows: vec![
                    row.clone(),
                    PreviewRow::Set {
                        setting: Setting::DiscoverInterfaces(false),
                        now: Some("Yes".to_string()),
                    },
                ],
                forget: Vec::new(),
            }
        );
        assert_eq!(
            plan_remove(&rns, &entry, false, &BTreeMap::new()),
            RemovePlan {
                apply: vec![remove],
                rows: vec![row],
                forget: Vec::new(),
            }
        );

        let two = added(&dir, TEMPLATE, &[&a, &b], false);
        assert!(!is_last_with_discovery(&two, &entry));
        let text = std::fs::read_to_string(dir.path.join("config"))
            .unwrap()
            .replace("discover_interfaces = Yes", "discover_interfaces = No");
        let rns = rns_config(&dir, &text);
        let only_b_gone = rns_config(
            &dir,
            &rns.edited(&[Change::Remove {
                name: "B".to_string(),
            }])
            .unwrap(),
        );
        assert!(!is_last_with_discovery(&only_b_gone, &entry));
    }

    /// What `find` records after writing both discovery keys into the template.
    fn both_written() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("discover_interfaces".to_string(), "Yes".to_string()),
            (
                "autoconnect_discovered_interfaces".to_string(),
                "3".to_string(),
            ),
        ])
    }

    #[test]
    fn turning_discovery_off_writes_nothing_for_a_recorded_key_the_user_deleted() {
        let dir = TempDir::new("public-nodes-remove-deleted");
        let a = candidate("A", "a.example.org");
        let rns = added(&dir, TEMPLATE, &[&a], false);
        let entry = added_entry(&rns, "A").unwrap();
        let deleted = std::fs::read_to_string(dir.path.join("config"))
            .unwrap()
            .replace("discover_interfaces = Yes\n", "");
        assert!(!deleted.contains("discover_interfaces"), "{deleted}");
        let rns = rns_config(&dir, &deleted);
        assert_eq!(
            plan_remove(&rns, &entry, true, &both_written()),
            RemovePlan {
                apply: vec![
                    Change::Remove {
                        name: "A".to_string(),
                    },
                    Change::Unset(Setting::AutoconnectDiscoveredInterfaces(3)),
                ],
                rows: vec![
                    PreviewRow::Remove {
                        name: "A".to_string(),
                        host: "a.example.org".to_string(),
                        port: Some(4242),
                    },
                    PreviewRow::Unset {
                        setting: Setting::AutoconnectDiscoveredInterfaces(3),
                    },
                ],
                forget: vec![
                    "discover_interfaces".to_string(),
                    "autoconnect_discovered_interfaces".to_string(),
                ],
            }
        );
    }

    #[test]
    fn turning_discovery_off_deletes_the_keys_coyote_wrote_while_still_as_written() {
        let dir = TempDir::new("public-nodes-remove-written");
        let a = candidate("A", "a.example.org");
        let rns = added(&dir, TEMPLATE, &[&a], false);
        let entry = added_entry(&rns, "A").unwrap();
        let remove = Change::Remove {
            name: "A".to_string(),
        };
        let row = PreviewRow::Remove {
            name: "A".to_string(),
            host: "a.example.org".to_string(),
            port: Some(4242),
        };
        let keys = vec![
            "discover_interfaces".to_string(),
            "autoconnect_discovered_interfaces".to_string(),
        ];
        assert_eq!(
            plan_remove(&rns, &entry, true, &both_written()),
            RemovePlan {
                apply: vec![
                    remove.clone(),
                    Change::Unset(Setting::DiscoverInterfaces(true)),
                    Change::Unset(Setting::AutoconnectDiscoveredInterfaces(3)),
                ],
                rows: vec![
                    row.clone(),
                    PreviewRow::Unset {
                        setting: Setting::DiscoverInterfaces(true),
                    },
                    PreviewRow::Unset {
                        setting: Setting::AutoconnectDiscoveredInterfaces(3),
                    },
                ],
                forget: keys.clone(),
            }
        );
        assert_eq!(
            plan_remove(&rns, &entry, false, &both_written()),
            RemovePlan {
                apply: vec![remove.clone()],
                rows: vec![row.clone()],
                forget: Vec::new(),
            }
        );

        let changed = std::fs::read_to_string(dir.path.join("config"))
            .unwrap()
            .replace("discover_interfaces = Yes", "discover_interfaces = yes");
        let rns = rns_config(&dir, &changed);
        assert_eq!(
            plan_remove(&rns, &entry, true, &both_written()),
            RemovePlan {
                apply: vec![
                    remove.clone(),
                    Change::Set(Setting::DiscoverInterfaces(false)),
                    Change::Unset(Setting::AutoconnectDiscoveredInterfaces(3)),
                ],
                rows: vec![
                    row.clone(),
                    PreviewRow::Set {
                        setting: Setting::DiscoverInterfaces(false),
                        now: Some("yes".to_string()),
                    },
                    PreviewRow::Unset {
                        setting: Setting::AutoconnectDiscoveredInterfaces(3),
                    },
                ],
                forget: keys.clone(),
            }
        );

        let user_count = changed.replace(
            "autoconnect_discovered_interfaces = 3",
            "autoconnect_discovered_interfaces = 5",
        );
        let rns = rns_config(&dir, &user_count);
        assert_eq!(
            plan_remove(&rns, &entry, true, &both_written()),
            RemovePlan {
                apply: vec![remove, Change::Set(Setting::DiscoverInterfaces(false))],
                rows: vec![
                    row,
                    PreviewRow::Set {
                        setting: Setting::DiscoverInterfaces(false),
                        now: Some("yes".to_string()),
                    },
                ],
                forget: keys,
            }
        );
    }

    #[test]
    fn the_bundled_list_says_when_it_was_fetched() {
        let (fetched, _) = parse_snapshot(BUNDLED).unwrap();
        assert!(fetched.is_some());
        assert_eq!(bundled_fetched_at(), fetched);
    }

    #[test]
    fn an_entry_is_offered_unless_hidden_or_behind_a_passphrase() {
        let open = candidate("Open", "a.example.org");
        let hidden = Candidate {
            hidden_reason: Some(Hidden::Yggdrasil),
            ..candidate("Ygg", "200:cea:10::1")
        };
        let passphrase = Candidate {
            ifac: true,
            ..candidate("Passphrase", "b.example.org")
        };
        let named = Candidate {
            ifac: true,
            network_name: Some("meshnet".to_string()),
            ..candidate("Named", "c.example.org")
        };
        let offered = |show_all| {
            [&open, &hidden, &passphrase, &named]
                .into_iter()
                .filter(|c| offerable(c, show_all))
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(false), ["Open", "Named"]);
        assert_eq!(offered(true), ["Open", "Ygg", "Named"]);
    }

    #[test]
    fn an_operator_is_an_address_or_the_last_two_labels() {
        for (host, key) in [
            ("rns.example.org", "example.org"),
            ("a.b.example.org", "example.org"),
            ("example.org", "example.org"),
            ("hub.example.co.uk", "co.uk"),
            ("localhost", "localhost"),
            ("46.17.104.181", "46.17.104.181"),
            ("2a01:4f8::1", "2a01:4f8::1"),
        ] {
            assert_eq!(operator_key(host), key, "{host}");
        }
    }

    #[test]
    fn a_fully_qualified_name_shares_its_operator_with_the_bare_name() {
        assert_eq!(operator_key("rns.example.org."), "example.org");
        assert_eq!(operator_key("example.org."), "example.org");
    }

    #[test]
    fn pick_for_me_takes_two_operators_from_the_start_wrapping_around() {
        let entries = vec![
            candidate("A1", "a1.alpha.org"),
            candidate("A2", "a2.alpha.org"),
            Candidate {
                hidden_reason: Some(Hidden::I2p),
                ..candidate("Hidden", "abcdef.b32.i2p")
            },
            candidate("B1", "b1.beta.net"),
            candidate("C1", "c1.gamma.io"),
        ];
        let names = |start| {
            pick_for_me(&entries, start)
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(0), ["A1", "B1"]);
        assert_eq!(names(1), ["A2", "B1"]);
        assert_eq!(names(2), ["B1", "C1"]);
        assert_eq!(names(4), ["C1", "A1"]);
        assert_eq!(names(9), ["C1", "A1"]);
        assert_eq!(names(usize::MAX), names(usize::MAX % entries.len()));

        let one_operator = vec![
            candidate("A1", "a1.alpha.org"),
            candidate("A2", "a2.alpha.org"),
        ];
        assert_eq!(pick_for_me(&one_operator, 0).len(), 1);
        assert!(pick_for_me(&[], 3).is_empty());
    }

    /// Answers each name from `answers` and records the names asked; a name it has no
    /// answer for fails to resolve.
    struct FakeResolver {
        answers: HashMap<&'static str, Vec<IpAddr>>,
        asked: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HostResolver for FakeResolver {
        async fn resolve(&self, host: &str, _port: u16) -> io::Result<Vec<IpAddr>> {
            self.asked.lock().unwrap().push(host.to_string());
            self.answers
                .get(host)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
    }

    #[tokio::test]
    async fn a_pick_that_now_resolves_to_a_private_address_is_found() {
        let resolver = FakeResolver {
            answers: HashMap::from([
                ("public.example.org", vec!["8.8.8.8".parse().unwrap()]),
                (
                    "private.example.org",
                    vec!["8.8.4.4".parse().unwrap(), "10.0.0.1".parse().unwrap()],
                ),
            ]),
            asked: std::sync::Mutex::new(Vec::new()),
        };
        let public = candidate("Public", "public.example.org");
        let private = candidate("Private", "private.example.org");
        let unknown = candidate("Unknown", "unknown.example.org");
        let address = candidate("Address", "46.17.104.181");
        let i2p = Candidate {
            network: Network::I2p,
            ..candidate("I2P", "abcdef.b32.i2p")
        };

        assert_eq!(
            first_private(&resolver, &[&address, &i2p, &unknown, &public]).await,
            None
        );
        let found = first_private(&resolver, &[&public, &private]).await;
        assert_eq!(found.map(|c| c.name.as_str()), Some("Private"));
        assert_eq!(
            *resolver.asked.lock().unwrap(),
            [
                "unknown.example.org",
                "public.example.org",
                "public.example.org",
                "private.example.org"
            ]
        );
    }

    #[tokio::test]
    async fn the_system_resolver_refuses_in_tests() {
        let refused = SystemResolver.resolve("localhost", 4242).await.unwrap_err();
        assert_eq!(refused.to_string(), "a test never resolves a host name");
    }

    async fn serve(head: String, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..n]);
            }
            // The client may hang up once it hits the cap, so write errors are expected.
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });
        format!("http://{addr}/api/directory")
    }

    async fn serve_json(status: &str, body: Vec<u8>) -> String {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        serve(head, body).await
    }

    async fn fetch(url: &str) -> CandidateList {
        candidates(&directory_client().unwrap(), url, Platform::MacOs).await
    }

    #[tokio::test]
    async fn a_live_directory_that_answers_is_used() {
        let body = directory(vec![
            backbone("Backbone", "rns.example.org", 4242),
            with(
                tcp("Offline", "b.example.org", 4242),
                "status",
                json!("offline"),
            ),
        ]);
        let before = SystemTime::now();
        let list = fetch(&serve_json("200 OK", body.into_bytes()).await).await;
        assert_eq!(list.source, ListSource::Live);
        assert_eq!(list.live_error, None);
        assert!(list.fetched_at.is_some_and(|at| at >= before));
        let entries: Vec<_> = list
            .entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.written_as))
            .collect();
        assert_eq!(entries, [("Backbone", Kind::Tcp)]);
    }

    #[tokio::test]
    async fn a_live_directory_that_fails_falls_back_to_the_bundled_list() {
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        let unusable = directory(vec![tcp("Private", "10.0.0.1", 4242)]);
        let over_cap = vec![b' '; MAX_BODY_BYTES as usize + 1];
        let unsized_head =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
        let elsewhere = serve_json(
            "200 OK",
            directory(vec![tcp("Elsewhere", "rns.example.org", 4242)]).into_bytes(),
        )
        .await;
        let redirect = serve(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            Vec::new(),
        )
        .await;
        let cases = [
            (closed, "could not be reached"),
            (
                serve_json("500 Internal Server Error", b"{}".to_vec()).await,
                "HTTP 500",
            ),
            (redirect, "HTTP 302"),
            (
                serve_json("200 OK", b"<html>".to_vec()).await,
                "cannot read",
            ),
            (
                serve_json("200 OK", over_cap.clone()).await,
                "more than 1 MiB",
            ),
            (
                serve(unsized_head.to_string(), over_cap).await,
                "more than 1 MiB",
            ),
            (
                serve_json("200 OK", unusable.into_bytes()).await,
                "listed nothing usable",
            ),
        ];
        for (url, reason) in cases {
            let list = fetch(&url).await;
            let error = list.live_error.clone().unwrap_or_default();
            assert!(error.contains(reason), "{url}: {error:?} lacks {reason:?}");
            assert_eq!(
                CandidateList {
                    live_error: None,
                    ..list
                },
                bundled(Platform::MacOs),
                "{url}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "fetches the live directory and rewrites assets/mesh/public_nodes.json; needs COYOTE_MESH_PUBLIC_NODES_WRITE=1"]
    async fn refresh_the_bundled_list() {
        // A broad `--ignored` sweep must not reach the network or rewrite the bundled list.
        match std::env::var_os(WRITE_ENV) {
            Some(value) if value == "1" => {}
            Some(value) => {
                eprintln!(
                    "skipping: {WRITE_ENV}={value:?} is not 1; set it to 1 and run {REFRESH}"
                );
                return;
            }
            None => {
                eprintln!("skipping: {WRITE_ENV} is unset; set it to 1 and run {REFRESH}");
                return;
            }
        }
        let nodes = fetch_live(&directory_client().unwrap(), DIRECTORY_URL)
            .await
            .unwrap();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/mesh/public_nodes.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            snapshot_json(&nodes, SystemTime::now(), DIRECTORY_URL),
        )
        .unwrap();
    }
}
