//! Names the local process holding an RPC connection rnsd has accepted, read from `lsof`
//! on macOS and `ss` on Linux. Only an accepted connection counts: clients still waiting
//! in the listener's backlog are not holding rnsd. The tool is chosen from `Platform` at
//! run time, so both parsers build and are tested on every host.

use crate::mesh::platform::Platform;
use crate::mesh::service_restart::ServiceTools;

#[cfg(unix)]
use rns_transport::iface::local::LocalUnixEndpoint;
use rns_transport::transport::shared_instance_rpc::RpcEndpoint;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::time::timeout;

const HOLDER_TOOL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Holder {
    pub pid: u32,
    pub program: String,
}

/// Runs lsof for a TCP endpoint on macOS and ss for an abstract socket on Linux. Every
/// other pairing is None without running a tool, Linux with a TCP control port included.
pub(crate) async fn find_holder(
    tools: &dyn ServiceTools,
    platform: Platform,
    endpoint: &RpcEndpoint,
    own_pid: u32,
) -> Option<Holder> {
    match (platform, endpoint) {
        (Platform::MacOs, RpcEndpoint::Tcp(addr)) => {
            let port = addr.port();
            let filter = format!("-iTCP:{port}");
            let args = ["-nP", filter.as_str(), "-sTCP:ESTABLISHED", "-F", "pcn"];
            let stdout = run(tools, "lsof", &args).await?;
            parse_lsof(&stdout, port, own_pid)
        }
        (Platform::Linux, endpoint) => {
            let name = abstract_socket(endpoint)?;
            let stdout = run(tools, "ss", &["-xpn"]).await?;
            parse_ss(&stdout, name, own_pid)
        }
        _ => None,
    }
}

#[cfg(unix)]
fn abstract_socket(endpoint: &RpcEndpoint) -> Option<&str> {
    match endpoint {
        RpcEndpoint::Unix(LocalUnixEndpoint::Abstract(name)) => Some(name),
        _ => None,
    }
}

#[cfg(not(unix))]
fn abstract_socket(_endpoint: &RpcEndpoint) -> Option<&str> {
    None
}

/// The tool's stdout when it exits 0 within `HOLDER_TOOL_TIMEOUT`. lsof exits 1 when
/// nothing matches, which is None like any other failure.
async fn run(tools: &dyn ServiceTools, program: &str, args: &[&str]) -> Option<String> {
    let output = timeout(HOLDER_TOOL_TIMEOUT, tools.run(program, args, &[]))
        .await
        .ok()?
        .ok()?;
    (output.code == Some(0)).then_some(output.stdout)
}

/// Reads `lsof -nP -iTCP:<control_port> -sTCP:ESTABLISHED -F pcn`. rnsd's accepted
/// connections show as `127.0.0.1:<control_port>->127.0.0.1:<peer>` rows; a backlog
/// connection has no server-side fd, so only its client side is listed.
pub(crate) fn parse_lsof(output: &str, control_port: u16, own_pid: u32) -> Option<Holder> {
    let mut accepted = HashSet::new();
    let mut clients = Vec::new();
    let mut pid = None;
    let mut program = String::new();
    for line in output.lines() {
        let Some(field) = line.chars().next() else {
            continue;
        };
        let value = &line[field.len_utf8()..];
        match field {
            'p' => {
                pid = value.parse::<u32>().ok();
                program.clear();
            }
            'c' => program = value.to_string(),
            'n' => {
                let Some((local, remote)) = value.split_once("->") else {
                    continue;
                };
                let (Some(local), Some(remote)) = (loopback_port(local), loopback_port(remote))
                else {
                    continue;
                };
                if local == control_port {
                    accepted.insert(remote);
                } else if remote == control_port
                    && let Some(pid) = pid
                {
                    clients.push((
                        local,
                        Holder {
                            pid,
                            program: program.clone(),
                        },
                    ));
                }
            }
            _ => {}
        }
    }
    sole_holder(
        clients
            .into_iter()
            .filter(|(port, _)| accepted.contains(port))
            .map(|(_, holder)| holder),
        own_pid,
    )
}

fn loopback_port(address: &str) -> Option<u16> {
    address.strip_prefix("127.0.0.1:")?.parse().ok()
}

/// Reads `ss -xpn` for the abstract socket `name` (written `@<name>` by ss). An accepted
/// server row has a `users:` owner, and its peer inode is the local inode of the client
/// end; a socket rnsd has not accepted yet has no owner.
pub(crate) fn parse_ss(output: &str, name: &str, own_pid: u32) -> Option<Holder> {
    let rows: Vec<SsRow> = output.lines().filter_map(SsRow::parse).collect();
    let server = format!("@{name}");
    let peers: HashSet<u64> = rows
        .iter()
        .filter(|row| row.local == server && row.owner.is_some())
        .map(|row| row.peer_inode)
        .collect();
    sole_holder(
        rows.into_iter()
            .filter(|row| peers.contains(&row.local_inode))
            .filter_map(|row| row.owner),
        own_pid,
    )
}

struct SsRow<'a> {
    local: &'a str,
    local_inode: u64,
    peer_inode: u64,
    owner: Option<Holder>,
}

impl<'a> SsRow<'a> {
    /// Columns: Netid State Recv-Q Send-Q Local Port Peer Port [Process].
    fn parse(line: &'a str) -> Option<Self> {
        let columns: Vec<&str> = line.split_whitespace().collect();
        let [_, _, _, _, local, local_inode, _, peer_inode, process @ ..] = columns.as_slice()
        else {
            return None;
        };
        Some(Self {
            local,
            local_inode: local_inode.parse().ok()?,
            peer_inode: peer_inode.parse().ok()?,
            owner: process.first().and_then(|users| first_user(users)),
        })
    }
}

/// The first entry of `users:(("<program>",pid=<pid>,fd=<fd>),...)`.
fn first_user(users: &str) -> Option<Holder> {
    let rest = users.strip_prefix("users:((\"")?;
    let (program, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(",pid=")?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    Some(Holder {
        pid: rest[..digits].parse().ok()?,
        program: program.to_string(),
    })
}

/// A holder is named only when exactly one process other than ours remains.
fn sole_holder(candidates: impl Iterator<Item = Holder>, own_pid: u32) -> Option<Holder> {
    let by_pid: BTreeMap<u32, Holder> = candidates
        .filter(|holder| holder.pid != own_pid)
        .map(|holder| (holder.pid, holder))
        .collect();
    if by_pid.len() != 1 {
        return None;
    }
    by_pid.into_values().next()
}

#[cfg(test)]
mod tests;
