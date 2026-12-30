//! `.mesh messaging send` to a session that has not accepted this session's reply code,
//! through two real `coyote` binaries (two users, each with their own config and cache)
//! in ptys:
//!
//! - With a pending connection on file for the session (a `connects.jsonl` row, as
//!   `.mesh connect` writes one), a send the session takes over a link is its answer:
//!   the row is spent and no warning is printed.
//! - With no row on file the same send prints no such warning either.
//!
//! The two nodes meet on an in-process Reticulum transport node this test owns, bound
//! to an ephemeral loopback port, so nothing outside the test is touched. Every wait is
//! bounded.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

mod support;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use expectrl::{Eof, Expect, Regex};
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::iface::tcp_server::TcpServer;
use rns_transport::rand_core::OsRng;
use rns_transport::stamp::StampPolicy;
use rns_transport::transport::{Transport, TransportConfig};

use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    EXPECT_TIMEOUT, Probe, Target, answer_cursor_queries, spawn_repl, strip_escapes, wait_for_text,
};

const WARNING_TAIL: &str = " has not accepted your reply code yet, so they cannot hear you and this will not reach them. Send them the reply code again: `.mesh connect <code>` with their invite code shows it again.";

/// A Reticulum transport node in this process, listening on an ephemeral loopback
/// port; it lives as long as its runtime.
struct Relay {
    _runtime: tokio::runtime::Runtime,
    port: u16,
}

fn relay() -> Relay {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    runtime.block_on(async {
        let mut config =
            TransportConfig::new("relay", &TransportIdentity::new_from_rand(OsRng), false);
        config.set_stamp_policy(StampPolicy::python_1_6_2());
        config.set_transport_enabled(true);
        config.set_announce_retry_limit(4);
        let transport = Transport::new(config);
        let tcp = TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
            .with_client_mtu(TcpServer::DEFAULT_CLIENT_MTU);
        transport
            .iface_manager()
            .lock()
            .await
            .spawn(tcp, TcpServer::spawn);
        // The transport's tasks run on the runtime, which the relay keeps.
        std::mem::forget(transport);
    });
    thread::sleep(Duration::from_millis(500));
    Relay {
        _runtime: runtime,
        port,
    }
}

/// Reads what the session prints until `done` holds for the text so far (escapes
/// stripped) or `secs` pass, answering cursor queries on the way.
fn read_until(session: &mut Target, secs: u64, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut raw = Vec::new();
    session.set_expect_timeout(Some(Duration::from_millis(500)));
    while Instant::now() < deadline {
        if let Ok(found) = session.expect(Regex(r"(?s).+")) {
            answer_cursor_queries(session, found.as_bytes());
            raw.extend_from_slice(found.as_bytes());
            if done(&strip_escapes(&raw)) {
                break;
            }
        }
    }
    session.set_expect_timeout(Some(EXPECT_TIMEOUT));
    strip_escapes(&raw)
}

/// One user with their own config, cache and project dir, joined to the relay.
struct Node {
    name: &'static str,
    probe: Probe,
    session: Target,
    addr8: String,
}

impl Node {
    fn start(name: &'static str, port: u16) -> Self {
        let probe = Probe::fresh("coyote-send-reply-code", name);
        DryRunConfig::default()
            .vault_password_file(&probe.vault_pass())
            .setting("function_calling_support: true")
            .append(&format!(
                "save_session: false\n\
                 mesh:\n\
                 \x20 enabled: true\n\
                 \x20 rnsd: {{port: {port}}}\n"
            ))
            .write(&probe.config_dir);
        let mut cmd = coyote_command(&probe.dirs());
        cmd.args(["--repl", "--session", name]);
        cmd.env("XDG_CACHE_HOME", &probe.temp_root)
            .env("TERM", "xterm-256color")
            .env_remove("IS_SANDBOX")
            .env_remove("NO_COLOR")
            .current_dir(&probe.home_dir);
        let mut session = spawn_repl(cmd);
        let joined = wait_for_text(
            &mut session,
            &format!(r"Joined the mesh as you / {name} \([0-9a-f]{{8}}\)"),
        );
        let at = joined.rfind('(').unwrap();
        let addr8 = joined[at + 1..at + 9].to_string();
        let mut node = Self {
            name,
            probe,
            session,
            addr8,
        };
        node.settle(3);
        node
    }

    fn prompt(&self) -> String {
        format!("dry-model){})", self.name)
    }

    /// Reads until the session is quiet at its prompt again, or `secs` pass.
    fn settle(&mut self, secs: u64) -> String {
        read_until(&mut self.session, secs, |_| false)
    }

    /// Runs `line` and returns its output once a fresh prompt follows the echo.
    fn run(&mut self, line: &str, secs: u64) -> String {
        let prompt = self.prompt();
        self.session.send(format!("{line}\r")).unwrap();
        read_until(&mut self.session, secs, |text| {
            // The editor redraws the line on every keystroke, so only the last copy is the
            // submitted one.
            text.rfind(line)
                .is_some_and(|at| text[at + line.len()..].contains(&prompt))
        })
    }

    /// This session's full address, as `.mesh` shows it.
    fn address(&mut self) -> String {
        let overview = self.run(".mesh", 10);
        let line = overview
            .lines()
            .find_map(|line| line.trim().strip_prefix("session address: "))
            .unwrap_or_else(|| panic!("no session address: {overview}"));
        line.trim().to_string()
    }

    fn connects_file(&self) -> PathBuf {
        self.probe.dirs().cache.join("mesh").join("connects.jsonl")
    }

    fn exit(&mut self) {
        self.session.send(".exit\r").expect("leave the REPL");
        self.session
            .expect(Eof)
            .expect("the REPL exits after .exit");
        let _ = self.session.get_process().wait();
    }
}

/// Starts both users and has each trust the other's session, so a message between them
/// is delivered.
fn pair() -> (Relay, Node, Node) {
    let relay = relay();
    let mut sender = Node::start("alice", relay.port);
    let mut inviter = Node::start("bob", relay.port);
    let (sender_addr, inviter_addr) = (sender.address(), inviter.address());
    for (from, to) in [(&mut sender, inviter_addr), (&mut inviter, sender_addr)] {
        // A node that joined after the relay's last announce rebroadcast does not hear the
        // other one for an hour; trusting by full address sends a path request instead,
        // which the relay answers from its table.
        let mut trusted = String::new();
        for _ in 0..6 {
            trusted = from.run(&format!(".mesh access trust session {to} --yes"), 30);
            if trusted.contains("Trusted ") {
                break;
            }
            assert!(trusted.contains("did not answer within"), "{trusted}");
            thread::sleep(Duration::from_secs(2));
        }
        assert!(trusted.contains("Trusted "), "{trusted}");
    }
    (relay, sender, inviter)
}

/// The line of `out` that carries the reply code warning, if any.
fn warning_line(out: &str) -> Option<&str> {
    out.lines().find(|line| line.contains(WARNING_TAIL))
}

/// Sends until the message goes out: the inviter's envoy answers one message per user
/// at a time, so a send right after another may be turned away for a while.
fn send_until_sent(sender: &mut Node, line: &str) -> String {
    let mut out = String::new();
    for _ in 0..12 {
        out = sender.run(line, 60);
        if out.contains("Sent ") {
            break;
        }
        thread::sleep(Duration::from_secs(5));
    }
    out
}

#[test]
fn a_direct_send_to_a_session_holding_the_reply_code_clears_it_and_does_not_warn() {
    let (_relay, mut sender, mut inviter) = pair();
    let inviter_addr = inviter.address();
    let send = format!(".mesh messaging send {} --yes \"hello\"", inviter.addr8);
    // Any answer from the inviter spends the row, so whatever the trusts set off is let
    // settle before the row is filed.
    sender.settle(5);

    let path = sender.connects_file();
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    fs::write(
        &path,
        format!(
            "{{\"version\":1,\"destination\":\"{inviter_addr}\",\"identity\":null,\"scope\":\"session\",\"created\":\"{created}\"}}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let sent = sender.run(&send, 60);
    assert!(sent.contains("Sent "), "the send did not go out: {sent}");
    assert!(sent.contains("via direct"), "{sent}");
    assert_eq!(warning_line(&sent), None, "{sent}");
    let rows = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        !rows.contains(&inviter_addr),
        "the row was not spent: {rows}"
    );

    let plain = send_until_sent(&mut sender, &send);
    assert!(plain.contains("Sent "), "{plain}");
    assert_eq!(warning_line(&plain), None, "{plain}");

    sender.exit();
    inviter.exit();
}

/// With the inviter gone and a row on file, a send that gets no answer over a link (it
/// fails, or a mailbox server holds it) is followed by the reply code warning naming the
/// inviter, and the row stays. `.mesh doctor` on the inviter then gives the reply code
/// step exactly once.
#[test]
fn a_send_to_a_gone_session_holding_the_reply_code_warns() {
    let (_relay, mut sender, mut inviter) = pair();
    let inviter_addr = inviter.address();
    let addr8 = inviter.addr8.clone();
    inviter.exit();
    sender.settle(5);

    let path = sender.connects_file();
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    fs::write(
        &path,
        format!(
            "{{\"version\":1,\"destination\":\"{inviter_addr}\",\"identity\":null,\"scope\":\"session\",\"created\":\"{created}\"}}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let out = sender.run(
        &format!(".mesh messaging send {addr8} --yes \"hello\""),
        120,
    );
    let doctor = sender.run(&format!(".mesh doctor {addr8}"), 60);
    sender.exit();

    eprintln!("--- send\n{out}\n--- doctor\n{doctor}");
    assert!(!out.contains("via direct"), "{out}");
    let line = warning_line(&out).unwrap_or_else(|| panic!("no warning: {out}"));
    assert!(line.contains(&addr8) || line.contains("bob"), "{line}");
    let rows = fs::read_to_string(&path).unwrap_or_default();
    assert!(rows.contains(&inviter_addr), "the row was spent: {rows}");
    let report = doctor
        .rfind(&format!(".mesh doctor {addr8}"))
        .map(|at| &doctor[at..])
        .unwrap_or(&doctor);
    assert_eq!(
        report
            .matches("with their invite code shows it again")
            .count(),
        1,
        "the reply code step does not show exactly once:\n{report}"
    );
}
