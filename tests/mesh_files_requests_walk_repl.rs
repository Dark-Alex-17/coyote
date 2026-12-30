//! End-to-end coverage of the in-place decisions `.mesh files requests` offers at a
//! terminal, through two real `coyote` binaries (two users, each with their own config
//! and cache) in ptys:
//!
//! - After the listing, each access request is asked about once with the menu
//!   `Grant once` / `Grant standing` / `Refuse` / `Skip`: once / standing / refuse in
//!   place, deciding as `.mesh files grant <id>`, `.mesh files grant <id> --standing`
//!   and `.mesh files refuse <id>` do (their help: "`--for` lets them fetch the paths
//!   for a while; `--standing` adds an allow rule that lasts until you unshare it";
//!   refuse: "The asker hears that you refused, and nothing is shared").
//! - Grant once: the asker hears the grant and may fetch the path once; no share rule
//!   is written. Grant standing: an allow rule for the asker's user is written to the
//!   shares file and the path stays fetchable. Refuse: the asker hears the refusal,
//!   nothing is fetchable and the shares file is untouched. Each decided request leaves
//!   the list.
//! - `Skip` leaves the request listed and moves on; Esc stops the walk and leaves every
//!   request listed. Neither tells the asker anything nor writes the shares file.
//! - No question uses words outside the owner glossary ("knock").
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

const DOWN: &str = "\x1b[B";
const MENU_READY: &str = "type to filter";
const OPTIONS: [&str; 4] = ["Grant once", "Grant standing", "Refuse", "Skip"];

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
        let probe = Probe::fresh("coyote-files-requests-walk", name);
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

    /// Runs `line` and returns what it printed through the prompt that follows, or
    /// through the first text `done` accepts.
    fn run_until(&mut self, line: &str, secs: u64, done: impl Fn(&str) -> bool) -> String {
        self.session.send(format!("{line}\r")).unwrap();
        read_until(&mut self.session, secs, done)
    }

    /// Runs `line` and returns its output once a fresh prompt follows the echo.
    fn run(&mut self, line: &str, secs: u64) -> String {
        let prompt = self.prompt();
        self.run_until(line, secs, |text| {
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

    fn pick(&mut self, downs: usize) {
        for _ in 0..downs {
            self.session.send(DOWN).unwrap();
            thread::sleep(Duration::from_millis(150));
        }
        self.session.send("\r").unwrap();
    }

    fn files(&self, under: &[&PathBuf]) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack: Vec<PathBuf> = under.iter().map(|p| (*p).clone()).collect();
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().is_some_and(|n| n == "shares.yaml") {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    /// Every shares file under this user's config and project dirs, with its contents.
    fn shares(&self) -> Vec<(PathBuf, String)> {
        self.files(&[&self.probe.config_dir, &self.probe.home_dir])
            .into_iter()
            .map(|path| {
                let body = fs::read_to_string(&path).unwrap();
                (path, body)
            })
            .collect()
    }

    fn exit(&mut self) {
        self.session.send(".exit\r").expect("leave the REPL");
        self.session
            .expect(Eof)
            .expect("the REPL exits after .exit");
        let _ = self.session.get_process().wait();
    }
}

/// Starts both users and has each trust the other's session, the way a requester's
/// session must be trusted before its access request is filed.
fn pair() -> (Relay, Node, Node) {
    let relay = relay();
    let mut owner = Node::start("alice", relay.port);
    let mut asker = Node::start("bob", relay.port);
    let (owner_addr, asker_addr) = (owner.address(), asker.address());
    for (from, to) in [(&mut owner, asker_addr), (&mut asker, owner_addr)] {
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
    // The project the owner shares from.
    let src = owner.probe.home_dir.join("src");
    fs::create_dir_all(&src).unwrap();
    for name in ["once.rs", "standing.rs", "refused.rs", "skip.rs", "esc.rs"] {
        fs::write(src.join(name), format!("// {name}\n")).unwrap();
    }
    (relay, owner, asker)
}

/// The asker files a request for `path`; returns its id prefix as the asker saw it.
fn ask(asker: &mut Node, owner: &Node, path: &str) -> String {
    let out = asker.run(
        &format!(
            ".mesh files request {} {path} --reason \"need it\" --yes",
            owner.addr8
        ),
        60,
    );
    // The result line, not the echoed command: `request <id8> to <session>: pending`.
    let line = out
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("request ") && line.contains(": pending"))
        .unwrap_or_else(|| panic!("the request was not filed: {out}"));
    line.split_whitespace().nth(1).unwrap().to_string()
}

/// Waits until the owner's node has filed `id8` (its idle line names it).
fn filed(owner: &mut Node, id8: &str) {
    let out = read_until(&mut owner.session, 30, |text| text.contains(id8));
    assert!(out.contains(id8), "the owner never filed {id8}: {out}");
    owner.settle(2);
}

/// Opens `.mesh files requests` and returns the text through the first menu.
fn open_walk(owner: &mut Node) -> String {
    let out = owner.run_until(".mesh files requests", 30, |t| t.contains(MENU_READY));
    assert!(out.contains(MENU_READY), "no menu: {out}");
    out
}

fn fetch(asker: &mut Node, owner_addr8: &str, path: &str) -> String {
    asker.run(&format!(".mesh files fetch {owner_addr8} {path}"), 150)
}

/// Grant once, Grant standing and Refuse each decide the request as the typed verb
/// would, the asker sees the outcome, and only Grant standing writes a share rule.
#[test]
fn once_standing_and_refuse_decide_in_place_with_their_share_file_effects() {
    let (_relay, mut owner, mut asker) = pair();
    let owner_addr = owner.addr8.clone();

    // Empty state: no requests, no menu, the prompt comes back.
    let empty = owner.run(".mesh files requests", 30);
    assert!(
        !empty.contains(MENU_READY),
        "a menu with nothing to ask: {empty}"
    );
    assert!(!empty.contains("Error"), "{empty}");

    // Grant once.
    let id = ask(&mut asker, &owner, "src/once.rs");
    filed(&mut owner, &id);
    let walk = open_walk(&mut owner);
    assert!(walk.contains("Access requests (1)"), "{walk}");
    let question_at = walk
        .find("Access request from ")
        .unwrap_or_else(|| panic!("no question: {walk}"));
    let question = &walk[question_at..];
    assert!(question.contains("for 1 path ("), "{question}");
    let before_menu = &walk[..question_at];
    let paths_at = before_menu
        .find("Paths asked for: `src/once.rs`.")
        .unwrap_or_else(|| panic!("the paths are not shown before the menu: {walk}"));
    let reason_at = before_menu
        .find("Reason: \"need it\"")
        .unwrap_or_else(|| panic!("the reason is not shown before the menu: {walk}"));
    assert!(paths_at < reason_at, "{walk}");
    for option in OPTIONS {
        assert!(
            question.contains(option),
            "menu lacks {option:?}: {question}"
        );
    }
    assert!(!walk.to_lowercase().contains("knock"), "{walk}");
    let asker_user8 = question["Access request from ".len()..][..8].to_string();
    owner.pick(0);
    let decided = owner.settle(30);
    assert!(
        !decided.contains("Paths asked for:"),
        "the paths are shown again after Grant: {decided}"
    );
    assert!(
        decided.contains(&format!("Granted {id}: 1 path for {}", asker.addr8))
            && decided.contains("each fetchable once"),
        "{decided}"
    );
    let heard = read_until(&mut asker.session, 30, |t| t.contains("access granted"));
    assert!(heard.contains("access granted: 1 path until"), "{heard}");
    assert!(
        owner.shares().is_empty(),
        "Grant once wrote a share rule: {:?}",
        owner.shares()
    );
    let first = fetch(&mut asker, &owner_addr, "src/once.rs");
    assert!(first.contains("Staged `src/once.rs`"), "{first}");
    let second = fetch(&mut asker, &owner_addr, "src/once.rs");
    assert!(
        !second.contains("Staged `src/once.rs`"),
        "a once grant fetched twice: {second}"
    );

    // Grant standing.
    let id = ask(&mut asker, &owner, "src/standing.rs");
    filed(&mut owner, &id);
    open_walk(&mut owner);
    owner.pick(1);
    let decided = owner.settle(30);
    assert!(
        decided.contains(&format!(
            "Granted {id}: 1 path for {}, standing; written to ",
            asker.addr8
        )),
        "{decided}"
    );
    let shares = owner.shares();
    assert_eq!(shares.len(), 1, "{shares:?}");
    let (shares_path, after_standing) = shares[0].clone();
    assert!(
        decided.contains(&shares_path.display().to_string()),
        "the line names another file than the one written: {decided} vs {shares_path:?}"
    );
    assert!(
        after_standing.contains("src/standing.rs"),
        "{after_standing}"
    );
    assert!(after_standing.contains(&asker_user8), "{after_standing}");
    let heard = read_until(&mut asker.session, 30, |t| t.contains("access granted"));
    assert!(
        heard.contains("access granted: 1 path, standing"),
        "{heard}"
    );
    for _ in 0..2 {
        let got = fetch(&mut asker, &owner_addr, "src/standing.rs");
        assert!(got.contains("Staged `src/standing.rs`"), "{got}");
    }

    // Refuse.
    let id = ask(&mut asker, &owner, "src/refused.rs");
    filed(&mut owner, &id);
    open_walk(&mut owner);
    owner.pick(2);
    let decided = owner.settle(30);
    assert!(
        decided.contains(&format!("Refused {id}: 1 path for {}", asker.addr8)),
        "{decided}"
    );
    let heard = read_until(&mut asker.session, 30, |t| t.contains("access denied"));
    assert!(heard.contains("access denied: 1 path"), "{heard}");
    assert_eq!(
        owner.shares(),
        [(shares_path.clone(), after_standing.clone())],
        "Refuse touched the shares file"
    );
    let got = fetch(&mut asker, &owner_addr, "src/refused.rs");
    assert!(!got.contains("Staged `src/refused.rs`"), "{got}");

    // Every decided request has left the list.
    let left = owner.run(".mesh files requests", 30);
    assert!(!left.contains(MENU_READY), "{left}");
    assert!(!left.contains("Access requests ("), "{left}");

    owner.exit();
    asker.exit();
}

/// Skip moves on and keeps the request; Esc stops the walk and keeps every request.
/// Neither tells the asker anything nor writes a share rule.
#[test]
fn skip_then_esc_keep_every_request_and_decide_nothing() {
    let (_relay, mut owner, mut asker) = pair();

    let first = ask(&mut asker, &owner, "src/skip.rs");
    filed(&mut owner, &first);
    let second = ask(&mut asker, &owner, "src/esc.rs");
    filed(&mut owner, &second);

    let walk = open_walk(&mut owner);
    assert!(walk.contains("Access requests (2)"), "{walk}");
    owner.pick(3);
    let next = read_until(&mut owner.session, 30, |t| t.contains(MENU_READY));
    assert!(
        next.contains("Access request from ") && next.contains(MENU_READY),
        "Skip must move on to the next request: {next}"
    );
    owner.session.send("\x1b").unwrap();
    let after = owner.settle(10);
    assert!(
        !after.contains("Granted") && !after.contains("Refused") && !after.contains(MENU_READY),
        "Esc must stop the walk and decide nothing: {after}"
    );

    let again = open_walk(&mut owner);
    assert!(
        again.contains("Access requests (2)") && again.contains(&first) && again.contains(&second),
        "Skip or Esc took a request off: {again}"
    );
    owner.session.send("\x1b").unwrap();
    owner.settle(5);

    let heard = asker.settle(5);
    assert!(
        !heard.contains("access granted") && !heard.contains("access denied"),
        "{heard}"
    );
    assert!(owner.shares().is_empty(), "{:?}", owner.shares());

    owner.exit();
    asker.exit();
}

/// The request verb confirms naming the session `<user> / <session>` and the paths, and
/// a decline sends nothing. The owner's listing quotes each request's reason and never
/// its paths; the walk prints `Reason: "<reason>"` or `No reason.` before each question.
#[test]
fn the_listing_quotes_the_reason_and_the_walk_says_no_reason_before_asking() {
    let (_relay, mut owner, mut asker) = pair();

    let confirm = asker.run_until(
        &format!(".mesh files request {} src/skip.rs", owner.addr8),
        30,
        |t| t.contains("path(s): src/skip.rs?"),
    );
    let question = confirm
        .lines()
        .rev()
        .find(|l| l.contains("Ask "))
        .unwrap_or_else(|| panic!("no confirm question: {confirm}"));
    let named = question.split_once("Ask ").and_then(|(_, rest)| {
        rest.strip_suffix(" for 1 path(s): src/skip.rs?")
            .or_else(|| rest.split(" for 1 path(s): src/skip.rs?").next())
    });
    let who = named.unwrap_or_else(|| panic!("{question}"));
    assert!(
        who.contains(" / ") && who != owner.addr8,
        "the question does not name <user> / <session>: {question}"
    );
    asker.session.send("n\r").unwrap();
    let declined = asker.settle(5);
    assert!(declined.contains("Nothing was sent."), "{declined}");

    let with_reason = ask(&mut asker, &owner, "src/skip.rs");
    filed(&mut owner, &with_reason);
    let out = asker.run(
        &format!(".mesh files request {} src/esc.rs --yes", owner.addr8),
        60,
    );
    let without_reason = out
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("request ") && line.contains(": pending"))
        .unwrap_or_else(|| panic!("the request was not filed: {out}"))
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    filed(&mut owner, &without_reason);

    let walk = open_walk(&mut owner);
    let listing_end = walk
        .find("`.mesh files help` says")
        .unwrap_or_else(|| panic!("no listing footer: {walk}"));
    let listing = &walk[..listing_end];
    assert!(listing.contains("Access requests (2)"), "{walk}");
    assert!(
        listing.lines().any(|l| l.trim() == "\"need it\""),
        "the listing does not quote the reason: {listing}"
    );
    assert!(
        !listing.contains("src/skip.rs") && !listing.contains("src/esc.rs"),
        "the listing shows the paths: {listing}"
    );
    owner.pick(3);
    let next = read_until(&mut owner.session, 30, |t| t.contains(MENU_READY));
    let both = format!("{walk}\n{next}");
    let before_menus: String = [&walk[..], &next[..]]
        .iter()
        .map(|chunk| chunk.split(MENU_READY).next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        before_menus.contains("Reason: \"need it\"") && before_menus.contains("No reason."),
        "the walk does not give each reason before its question: {both}"
    );
    assert!(
        before_menus.contains("Paths asked for: `src/skip.rs`.")
            && before_menus.contains("Paths asked for: `src/esc.rs`."),
        "the walk does not give each request's paths before its question: {both}"
    );
    owner.session.send("\x1b").unwrap();
    owner.settle(5);

    owner.exit();
    asker.exit();
}

/// The asker's progress and result lines for a files request name the owner as
/// `<user> / <session>` (each a name, or its short hash when no name is known), not by
/// the bare short address.
#[test]
fn a_files_request_names_the_owner_by_user_and_session() {
    let (_relay, mut owner, mut asker) = pair();
    let out = asker.run(
        &format!(
            ".mesh files request {} src/once.rs --reason \"need it\" --yes",
            owner.addr8
        ),
        60,
    );
    owner.exit();
    asker.exit();

    eprintln!("--- request\n{out}");
    let asking = out
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("Asking "))
        .unwrap_or_else(|| panic!("no progress line: {out}"));
    let who = asking["Asking ".len()..]
        .split(" for 1 path(s); Ctrl-C cancels")
        .next()
        .unwrap_or("");
    assert!(
        asking.contains(" for 1 path(s); Ctrl-C cancels"),
        "{asking}"
    );
    let parts: Vec<&str> = who.split(" / ").collect();
    assert!(
        parts.len() == 2 && parts.iter().all(|p| !p.is_empty() && !p.contains(' ')),
        "the progress line does not name <user> / <session>: {asking}"
    );
    let result = out
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("request ") && l.contains(": pending"))
        .unwrap_or_else(|| panic!("the request was not filed: {out}"));
    let to = result
        .split_once(" to ")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    assert!(
        to.starts_with(&format!("{who}: pending")),
        "the result line does not name {who}: {result}"
    );
}
