use super::*;
use crate::mesh::service_restart::ToolOutput;
use async_trait::async_trait;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;

const CONTROL_PORT: u16 = 37429;

/// rnsd has accepted one connection, from lxmd on port 50001. Three coyote clients wait in
/// the backlog, so only their client side is listed. The listener row and an IPv6 row
/// match nothing.
const LSOF_ONE_ACCEPTED: &str = "\
p69060
cPython
f71
n127.0.0.1:37429
f9
n127.0.0.1:37429->127.0.0.1:50001
p4242
clxmd
f5
n127.0.0.1:50001->127.0.0.1:37429
p5001
ccoyote
f12
n127.0.0.1:50002->127.0.0.1:37429
p5002
ccoyote
f12
n127.0.0.1:50003->127.0.0.1:37429
p5003
ccoyote
f12
n127.0.0.1:50004->127.0.0.1:37429
p6000
cnomadnet
f3
n[::1]:50005->[::1]:37429
";

/// rnsd has accepted connections from ports 50001 (coyote, pid 777) and 50002 (lxmd).
const LSOF_TWO_ACCEPTED: &str = "\
p69060
cPython
f9
n127.0.0.1:37429->127.0.0.1:50001
f10
n127.0.0.1:37429->127.0.0.1:50002
p777
ccoyote
f5
n127.0.0.1:50001->127.0.0.1:37429
p4242
clxmd
f5
n127.0.0.1:50002->127.0.0.1:37429
";

/// rnsd has accepted lxmd on `rns/default/rpc`. coyote's connection is not accepted yet,
/// so its server end has no owner, and nomadnet holds another instance's rnsd.
const SS_OUTPUT: &str = "\
Netid State Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
u_str ESTAB 0      0      /run/systemd/journal/stdout 20001 * 20002 users:((\"systemd\",pid=1,fd=40))
u_str ESTAB 0      0      * 20002 * 20001 users:((\"sshd\",pid=610,fd=2))
u_str ESTAB 0      0      @rns/default/rpc 123456 * 123457 users:((\"rnsd\",pid=900,fd=12))
u_str ESTAB 0      0      * 123457 * 123456 users:((\"lxmd\",pid=4242,fd=5),(\"lxmd\",pid=4243,fd=5))
u_str ESTAB 0      0      @rns/default/rpc 123460 * 123461
u_str ESTAB 0      0      * 123461 * 123460 users:((\"coyote\",pid=777,fd=9))
u_str ESTAB 0      0      @rns/other/rpc 123470 * 123471 users:((\"rnsd\",pid=901,fd=12))
u_str ESTAB 0      0      * 123471 * 123470 users:((\"nomadnet\",pid=5555,fd=7))
";

fn holder(pid: u32, program: &str) -> Option<Holder> {
    Some(Holder {
        pid,
        program: program.to_string(),
    })
}

fn control_endpoint() -> RpcEndpoint {
    RpcEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)))
}

enum Reply {
    Answer(ToolOutput),
    Spawn(io::ErrorKind),
    Hang,
}

fn answer(code: i32, stdout: &str) -> Reply {
    Reply::Answer(ToolOutput {
        code: Some(code),
        stdout: stdout.to_string(),
        stderr: String::new(),
    })
}

/// Answers the one expected call with its reply and records the program and args.
struct ScriptedTools {
    reply: Mutex<Option<Reply>>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl ScriptedTools {
    fn new(reply: Reply) -> Self {
        Self {
            reply: Mutex::new(Some(reply)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServiceTools for ScriptedTools {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
    ) -> io::Result<ToolOutput> {
        self.calls.lock().unwrap().push((
            program.to_string(),
            args.iter().map(|arg| arg.to_string()).collect(),
        ));
        let reply = self
            .reply
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| panic!("unscripted call: {program} {args:?}"));
        match reply {
            Reply::Answer(output) => Ok(output),
            Reply::Spawn(kind) => Err(io::Error::from(kind)),
            Reply::Hang => std::future::pending().await,
        }
    }
}

struct NoTools;

#[async_trait]
impl ServiceTools for NoTools {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        _env: &[(&str, &str)],
    ) -> io::Result<ToolOutput> {
        panic!("no tool should run: {program} {args:?}");
    }
}

#[test]
fn lsof_names_only_the_accepted_peer() {
    assert_eq!(
        parse_lsof(LSOF_ONE_ACCEPTED, CONTROL_PORT, 1),
        holder(4242, "lxmd")
    );
}

#[test]
fn lsof_skips_our_own_process() {
    assert_eq!(parse_lsof(LSOF_ONE_ACCEPTED, CONTROL_PORT, 4242), None);
    assert_eq!(
        parse_lsof(LSOF_TWO_ACCEPTED, CONTROL_PORT, 777),
        holder(4242, "lxmd")
    );
}

#[test]
fn lsof_with_two_holders_names_neither() {
    assert_eq!(parse_lsof(LSOF_TWO_ACCEPTED, CONTROL_PORT, 1), None);
}

#[test]
fn lsof_counts_a_process_with_two_accepted_connections_once() {
    let output = LSOF_TWO_ACCEPTED.replace("p777\nccoyote", "p4242\nclxmd");
    assert_eq!(parse_lsof(&output, CONTROL_PORT, 1), holder(4242, "lxmd"));
}

#[test]
fn ss_names_the_peer_of_the_accepted_server_socket() {
    assert_eq!(
        parse_ss(SS_OUTPUT, "rns/default/rpc", 1),
        holder(4242, "lxmd")
    );
    assert_eq!(
        parse_ss(SS_OUTPUT, "rns/other/rpc", 1),
        holder(5555, "nomadnet")
    );
}

#[test]
fn ss_skips_our_own_process() {
    assert_eq!(parse_ss(SS_OUTPUT, "rns/default/rpc", 4242), None);
}

#[tokio::test]
async fn macos_runs_lsof_on_the_control_port() {
    let tools = ScriptedTools::new(answer(0, LSOF_ONE_ACCEPTED));
    let found = find_holder(&tools, Platform::MacOs, &control_endpoint(), 1).await;
    assert_eq!(found, holder(4242, "lxmd"));
    assert_eq!(
        tools.calls(),
        vec![(
            "lsof".to_string(),
            ["-nP", "-iTCP:37429", "-sTCP:ESTABLISHED", "-F", "pcn"]
                .map(String::from)
                .to_vec()
        )]
    );
}

#[tokio::test]
async fn platforms_without_a_tool_run_nothing() {
    for platform in [Platform::Windows, Platform::Other, Platform::Linux] {
        assert_eq!(
            find_holder(&NoTools, platform, &control_endpoint(), 1).await,
            None
        );
    }
}

#[tokio::test]
async fn a_failed_tool_names_no_holder() {
    for reply in [
        answer(1, ""),
        answer(1, LSOF_ONE_ACCEPTED),
        Reply::Spawn(io::ErrorKind::NotFound),
    ] {
        let tools = ScriptedTools::new(reply);
        assert_eq!(
            find_holder(&tools, Platform::MacOs, &control_endpoint(), 1).await,
            None
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_tool_names_no_holder() {
    let tools = ScriptedTools::new(Reply::Hang);
    let started = tokio::time::Instant::now();
    assert_eq!(
        find_holder(&tools, Platform::MacOs, &control_endpoint(), 1).await,
        None
    );
    assert_eq!(started.elapsed(), HOLDER_TOOL_TIMEOUT);
}

#[cfg(unix)]
#[tokio::test]
async fn linux_runs_ss_for_the_abstract_socket() {
    use rns_transport::iface::local::LocalUnixEndpoint;
    let endpoint = RpcEndpoint::Unix(LocalUnixEndpoint::abstract_name("rns/default/rpc"));
    let tools = ScriptedTools::new(answer(0, SS_OUTPUT));
    assert_eq!(
        find_holder(&tools, Platform::Linux, &endpoint, 1).await,
        holder(4242, "lxmd")
    );
    assert_eq!(
        tools.calls(),
        vec![("ss".to_string(), vec!["-xpn".to_string()])]
    );
}
