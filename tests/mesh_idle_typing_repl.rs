//! Keys typed at an idle REPL prompt while the envoy works on a peer's message, and
//! while that message's notifications print above the prompt, all reach the line the
//! user submits. Two real `coyote` binaries in ptys meet on an in-process Reticulum
//! transport node this test owns, bound to an ephemeral loopback port. The receiving
//! session's model is a local fake whose first answer (the envoy's) is held by a gate,
//! so the envoy's model call is in flight for as long as the test types.
//!
//! **Unix only**, for the same reasons as `mesh_autostart_repl.rs`.

#![cfg(unix)]

// By path rather than `mod common;`, whose runs module loads support/bin.rs a
// second time beside `mod support;`.
#[path = "common/fake_llm.rs"]
#[allow(dead_code)] // the suite uses only FakeLlm and Reply
mod fake_llm;
mod support;

use std::fs;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use expectrl::{Eof, Expect, Regex};
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::iface::tcp_server::TcpServer;
use rns_transport::rand_core::OsRng;
use rns_transport::stamp::StampPolicy;
use rns_transport::transport::{Transport, TransportConfig};

use fake_llm::{FakeLlm, Reply};
use support::bin::{DryRunConfig, coyote_command};
use support::pty::{
    EXPECT_TIMEOUT, Probe, Target, answer_cursor_queries, spawn_repl, strip_escapes, wait_for_text,
};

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
/// stripped) or `window` passes, answering cursor queries on the way.
fn read_until(session: &mut Target, window: Duration, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + window;
    let mut raw = Vec::new();
    session.set_expect_timeout(Some(Duration::from_millis(50)));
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
    session: Target,
    addr8: String,
    _probe: Probe,
}

impl Node {
    /// `config` renders the session's whole `config.yaml` from its probe.
    fn start(name: &'static str, config: impl FnOnce(&Probe) -> String) -> Self {
        let probe = Probe::fresh("coyote-mesh-idle-typing", name);
        fs::write(probe.config_dir.join("config.yaml"), config(&probe)).unwrap();
        let mut cmd = coyote_command(&probe.dirs());
        cmd.args(["--repl", "--session", name]);
        cmd.env("XDG_CACHE_HOME", &probe.temp_root)
            .env("TERM", "xterm-256color")
            .env_remove("IS_SANDBOX")
            .env_remove("NO_COLOR")
            .current_dir(&probe.home_dir);
        let mut session = spawn_repl(cmd);
        // A refused join prints its error and goes straight to the prompt, so the wait
        // ends on either line rather than running out its budget on a join that is over.
        let joined = wait_for_text(
            &mut session,
            &format!(r"Joined the mesh as you / {name} \([0-9a-f]{{8}}\)|Error: [^\r\n]+"),
        );
        assert!(
            joined.contains("Joined the mesh as you"),
            "{name} did not join the mesh:\n{}",
            strip_escapes(joined.as_bytes())
        );
        let at = joined.rfind('(').unwrap();
        let addr8 = joined[at + 1..at + 9].to_string();
        let mut node = Self {
            name,
            session,
            addr8,
            _probe: probe,
        };
        node.settle(Duration::from_secs(3));
        node
    }

    fn settle(&mut self, window: Duration) -> String {
        read_until(&mut self.session, window, |_| false)
    }

    /// Runs `line` and returns its output once a fresh prompt follows the echo.
    fn run(&mut self, line: &str, secs: u64) -> String {
        let prompt = format!("{})", self.name);
        self.session.send(format!("{line}\r")).unwrap();
        read_until(&mut self.session, Duration::from_secs(secs), |text| {
            // The editor redraws the line on every keystroke, so only the last copy is the
            // submitted one.
            text.rfind(line)
                .is_some_and(|at| text[at + line.len()..].contains(&prompt))
        })
    }

    fn address(&mut self) -> String {
        let overview = self.run(".mesh", 10);
        let line = overview
            .lines()
            .find_map(|line| line.trim().strip_prefix("session address: "))
            .unwrap_or_else(|| panic!("no session address: {overview}"));
        line.trim().to_string()
    }

    /// Types `text` one key at a time at a fast typist's pace, reading the screen
    /// (and answering its cursor queries) between keys.
    fn type_slowly(&mut self, text: &str) -> String {
        let mut shown = String::new();
        for key in text.chars() {
            self.session.send(key.to_string()).unwrap();
            shown.push_str(&self.settle(Duration::from_millis(40)));
        }
        shown
    }

    fn exit(&mut self) {
        self.session.send(".exit\r").expect("leave the REPL");
        self.session
            .expect(Eof)
            .expect("the REPL exits after .exit");
        let _ = self.session.get_process().wait();
    }
}

fn mesh_block(port: u16) -> String {
    format!(
        "save_session: false\n\
         mesh:\n\
         \x20 enabled: true\n\
         \x20 rnsd: {{port: {port}}}\n"
    )
}

/// The receiving session: its only client is `fake`.
fn fake_model_config(probe: &Probe, fake: &FakeLlm, port: u16) -> String {
    let vault_pass = probe.vault_pass();
    format!(
        "model: fake:fake-model\n\
         function_calling_support: true\n\
         vault_password_file: '{vault}'\n\
         clients:\n\
         \x20 - type: openai-compatible\n\
         \x20   name: fake\n\
         \x20   api_base: '{api_base}'\n\
         \x20   api_key: 'unused'\n\
         \x20   models:\n\
         \x20     - name: fake-model\n\
         \x20       max_input_tokens: 100000\n\
         \x20       supports_function_calling: true\n\
         workspace_instructions: false\n\
         memory: false\n\
         {mesh}",
        vault = vault_pass.display(),
        api_base = fake.api_base(),
        mesh = mesh_block(port),
    )
}

fn wait_until(node: &mut Node, what: &str, mut done: impl FnMut() -> bool) -> String {
    let deadline = Instant::now() + EXPECT_TIMEOUT;
    let mut shown = String::new();
    while !done() {
        assert!(Instant::now() < deadline, "{what}:\n{shown}");
        shown.push_str(&node.settle(Duration::from_millis(100)));
    }
    shown
}

/// Two joined, mutually trusted sessions where alice has sent bob a message and bob's
/// envoy is waiting on its model, which answers only once `gate` exists.
struct EnvoyInFlight {
    fake: FakeLlm,
    _relay: Relay,
    sender: Node,
    receiver: Node,
    gate_dir: std::path::PathBuf,
    gate: std::path::PathBuf,
    screen: String,
}

impl EnvoyInFlight {
    fn finish(mut self) {
        self.receiver.settle(Duration::from_secs(2));
        self.receiver.exit();
        self.sender.exit();
        let _ = fs::remove_dir_all(&self.gate_dir);
    }
}

fn envoy_in_flight() -> EnvoyInFlight {
    let gate_dir = support::pty::fresh_dir("coyote-mesh-idle-typing", "gate");
    let gate = gate_dir.join("envoy.gate");
    let mut replies = vec![Reply::After {
        gate: gate.clone(),
        reply: Box::new(Reply::Text("Thanks, noted r8e.".to_string())),
    }];
    replies.extend((0..8).map(|_| Reply::Text("got the line l9x".to_string())));
    let fake = FakeLlm::start(replies);

    let relay = relay();
    let mut sender = Node::start("alice", |probe| {
        DryRunConfig::default()
            .vault_password_file(&probe.vault_pass())
            .setting("function_calling_support: true")
            .append(&mesh_block(relay.port))
            .render()
    });
    let mut receiver = Node::start("bob", |probe| fake_model_config(probe, &fake, relay.port));
    let (sender_addr, receiver_addr) = (sender.address(), receiver.address());
    for (from, to) in [(&mut sender, receiver_addr), (&mut receiver, sender_addr)] {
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
    receiver.settle(Duration::from_secs(3));
    let asked_before = fake.served();

    let sent = sender.run(
        &format!(
            ".mesh messaging send {} --yes \"hello there\"",
            receiver.addr8
        ),
        60,
    );
    assert!(sent.contains("Sent "), "the send did not go out: {sent}");
    let screen = wait_until(&mut receiver, "the envoy never asked its model", || {
        fake.served() > asked_before
    });
    EnvoyInFlight {
        fake,
        _relay: relay,
        sender,
        receiver,
        gate_dir,
        gate,
        screen,
    }
}

fn last_user_message(body: &str) -> &str {
    body.rsplit(r#""role":"user""#).next().unwrap_or(body)
}

#[test]
fn keys_typed_while_the_envoy_answers_a_message_all_reach_the_submitted_line() {
    let mut scene = envoy_in_flight();
    let EnvoyInFlight {
        fake,
        receiver,
        gate,
        screen,
        ..
    } = &mut scene;

    let held = "typed at the prompt while the envoy thinks about the message t5q";
    screen.push_str(&receiver.type_slowly(held));
    fs::write(gate, "").unwrap();
    let after = " and while its lines print b3z";
    screen.push_str(&receiver.type_slowly(after));
    screen.push_str(&receiver.settle(Duration::from_secs(3)));
    let asked_at_submit = fake.served();
    receiver.session.send("\r").unwrap();

    screen.push_str(&wait_until(
        receiver,
        "the typed line never reached the model",
        || fake.served() > asked_at_submit,
    ));
    let bodies = fake.bodies();
    let submitted = &bodies[asked_at_submit];
    let line = format!("{held}{after}");
    assert!(
        submitted.contains(&line),
        "the submitted line lost keys; wanted {line:?} in:\n{}\n--- screen\n{screen}",
        last_user_message(submitted),
    );

    scene.finish();
}

/// Ctrl-C at the prompt stays with the line editor while the envoy works: it drops
/// only the draft, the REPL prints its exit hint and keeps going, and every key typed
/// after it reaches the next submitted line.
#[test]
fn ctrl_c_at_the_prompt_while_the_envoy_works_drops_only_the_draft() {
    let mut scene = envoy_in_flight();
    let EnvoyInFlight {
        fake,
        receiver,
        gate,
        screen,
        ..
    } = &mut scene;

    screen.push_str(&receiver.type_slowly("a draft the user abandons k4w"));
    receiver.session.send("\x03").unwrap();
    // Keys typed before the editor is back at its prompt land between two line reads,
    // outside what the editor owns, so the next line starts once the prompt is painted.
    let prompt = format!("{})", receiver.name);
    let hint = read_until(&mut receiver.session, EXPECT_TIMEOUT, |text| {
        text.find("To exit, press Ctrl+D")
            .is_some_and(|at| text[at..].contains(&prompt))
    });
    screen.push_str(&hint);
    assert!(
        hint.find("To exit, press Ctrl+D")
            .is_some_and(|at| hint[at..].contains(&prompt)),
        "Ctrl-C at the prompt never reached the line editor, or no prompt followed:\n{screen}"
    );

    let line = "the line typed after ctrl-c while the envoy still works m2v";
    screen.push_str(&receiver.type_slowly(line));
    fs::write(gate, "").unwrap();
    screen.push_str(&receiver.settle(Duration::from_secs(3)));
    let asked_at_submit = fake.served();
    receiver.session.send("\r").unwrap();

    screen.push_str(&wait_until(
        receiver,
        "the line typed after Ctrl-C never reached the model",
        || fake.served() > asked_at_submit,
    ));
    let bodies = fake.bodies();
    let submitted = last_user_message(&bodies[asked_at_submit]);
    assert!(
        submitted.contains(line) && !submitted.contains("k4w"),
        "wanted {line:?} submitted without the dropped draft, in:\n{submitted}\n\
         --- screen\n{screen}"
    );

    scene.finish();
}
