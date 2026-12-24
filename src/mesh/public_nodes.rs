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
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "the network find verb is the first caller")
)]

use crate::mesh::{parse_rfc3339, rfc3339_utc};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl Platform {
    pub(crate) fn current() -> Self {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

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
fn snapshot_json(nodes: &[Node], fetched: SystemTime, source: &str) -> String {
    let snapshot = Snapshot {
        fetched: rfc3339_utc(fetched),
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

#[cfg(test)]
mod tests {
    use super::*;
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
