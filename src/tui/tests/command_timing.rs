use super::*;
use crate::config::CommandPrefix;
use crate::mesh::message::{PeerKind, PeerMessage, PeerVia, RawPeerMessage};
#[cfg(unix)]
use crate::mesh::test_support::{closed_port, rnsd_config};
use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
use crate::repl::mesh::{self, COMMANDS, capture};
use crate::repl::{repl_command_names, repl_help_text};
use crate::tui::command_timing::{COMMAND_TIMINGS, Timing, lookup};
use crate::tui::run_now::{CommandOutput, replay_deferred, run_now};
use std::collections::BTreeSet;

/// The forms only the dispatcher knows by a word after the first.
const DISPATCHER_ONLY: &[&str] = &[
    ".list roles",
    ".list sessions",
    ".list agents",
    ".list rags",
    ".list macros",
    ".list skills",
    ".list prompts",
    ".list tools",
    ".list mcp-servers",
    ".list bundles",
    ".list todo",
    ".list runs",
    ".vault add",
    ".vault get",
    ".vault update",
    ".vault delete",
    ".vault list",
    ".client add",
    ".clear messages",
    ".macro enable",
    ".macro disable",
    ".mesh envoy brief auto",
    ".mesh envoy brief manual",
    ".mesh envoy brief off",
    ".mesh steering exclude",
    ".mesh steering include",
    ".mesh steering on",
    ".mesh steering off",
    ".mesh steering autonomous",
    ".mesh config rotate-identity",
];

/// The `.set` keys whose update writes files, starts processes, prints or
/// rebuilds the tools.
const SIDE_EFFECT_SET_KEYS: &[&str] = &[
    "skills_enabled",
    "enabled_mcp_servers",
    "mcp_server_support",
    "mcp_tools.github",
    "rag_top_k",
    "rag_reranker_model",
];

/// The `.set` keys that change how the lines held behind a turn are read.
const READING_SET_KEYS: &[&str] = &["command_prefix"];

/// The reasons a command that switches what the turn runs with gives.
const SWITCHING_REASONS: &[&str] = &[
    "changes the agent",
    "changes the conversation",
    "changes the model",
    "changes the RAG",
    "changes the role",
    "changes the session",
    "changes the tools the model is offered",
];

/// The first words of commands that switch what the turn runs with.
const SWITCHING_COMMANDS: &[&str] = &[
    ".agent",
    ".session",
    ".role",
    ".temp-role",
    ".model",
    ".rag",
    ".fork",
    ".undo",
    ".compress",
    ".empty",
    ".recover",
    ".exit",
    ".clear",
    ".mcp",
    ".tool",
];

fn timing(line: &str) -> Option<Timing> {
    lookup(line, CommandPrefix::Dot).map(|(_, timing)| *timing)
}

#[test]
fn every_command_has_exactly_one_timing_and_every_timing_a_command() {
    let commands: BTreeSet<&str> = repl_command_names()
        .chain([".keys", ".threads", ".notifications"])
        .chain(DISPATCHER_ONLY.iter().copied())
        .chain(
            COMMAND_TIMINGS
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| {
                    name.strip_prefix(".set ").is_some_and(|key| {
                        SIDE_EFFECT_SET_KEYS
                            .iter()
                            .chain(READING_SET_KEYS)
                            .any(|known| {
                                *known == key || (key.ends_with('.') && known.starts_with(key))
                            })
                    })
                }),
        )
        .collect();
    let mut table = BTreeSet::new();
    for (name, _) in COMMAND_TIMINGS {
        assert!(table.insert(*name), "{name} has two entries");
    }
    let unclassified: Vec<_> = commands.difference(&table).collect();
    assert!(unclassified.is_empty(), "no timing for {unclassified:?}");
    let unknown: Vec<_> = table.difference(&commands).collect();
    assert!(unknown.is_empty(), "not a command: {unknown:?}");
}

#[test]
fn every_queued_command_says_why() {
    for (name, timing) in COMMAND_TIMINGS {
        if let Timing::Queue(reason) = timing {
            assert!(!reason.trim().is_empty(), "{name} queues without a reason");
        }
    }
}

#[test]
fn the_longest_matching_entry_wins() {
    let name = |line: &str| lookup(line, CommandPrefix::Dot).map(|(name, _)| *name);
    assert_eq!(name(".info mcp-server foo"), Some(".info mcp-server"));
    assert_eq!(name(".info"), Some(".info"));
    assert_eq!(name(".info bogus"), Some(".info"));
    assert_eq!(name("  .skill   loaded  "), Some(".skill loaded"));
    assert_eq!(name(".skill my-skill"), Some(".skill"));
    assert_eq!(name(".edit role"), Some(".edit role"));
    assert_eq!(name(".edit"), None);
    assert_eq!(
        lookup("/info role", CommandPrefix::Slash).map(|(name, _)| *name),
        Some(".info role")
    );
}

#[test]
fn macros_shell_lines_and_prompts_have_no_entry() {
    for line in [".my-macro arg", "!ls -la", "explain this", ".infox"] {
        assert_eq!(lookup(line, CommandPrefix::Dot), None, "{line}");
    }
}

#[test]
fn reading_and_editor_commands_run_now_and_switches_wait() {
    for line in [
        ".help",
        ".info tools",
        ".list roles",
        ".list runs reviews",
        ".edit config",
        ".sources rag",
    ] {
        assert_eq!(timing(line), Some(Timing::Now), "{line}");
    }
    assert_eq!(timing(".set temperature 0.2"), Some(Timing::Deferred));
    for line in [".agent coder", ".model x", ".edit role", ".vault list"] {
        assert!(matches!(timing(line), Some(Timing::Queue(_))), "{line}");
    }
}

#[test]
fn commands_that_switch_the_context_wait_for_the_turn() {
    for line in [
        ".session x",
        ".exit session",
        ".clear messages",
        ".undo",
        ".compress session",
        ".fork",
        ".model x",
        ".agent x",
        ".role x",
        ".rag x",
    ] {
        match timing(line) {
            Some(Timing::Queue(reason)) => assert!(
                SWITCHING_REASONS.contains(&reason),
                "{line} queues for {reason:?}"
            ),
            other => panic!("{line} does not queue: {other:?}"),
        }
    }
    for (name, timing) in COMMAND_TIMINGS {
        let first = name.split_whitespace().next().unwrap_or_default();
        if SWITCHING_COMMANDS.contains(&first) {
            assert!(matches!(timing, Timing::Queue(_)), "{name} does not queue");
        }
    }
}

#[test]
fn set_keys_with_side_effects_wait_and_other_settings_defer() {
    for key in SIDE_EFFECT_SET_KEYS {
        let line = format!(".set {key} x");
        let entry = lookup(&line, CommandPrefix::Dot).map(|(name, _)| *name);
        assert_ne!(entry, Some(".set"), "{line} has no entry of its own");
        assert!(matches!(timing(&line), Some(Timing::Queue(_))), "{line}");
    }
    for line in [
        ".set enabled_mcp_servers x",
        ".set rag_top_k 3",
        ".set skills_enabled false",
    ] {
        assert!(matches!(timing(line), Some(Timing::Queue(_))), "{line}");
    }
    assert_eq!(timing(".set temperature 0.5"), Some(Timing::Deferred));
    assert_eq!(timing(".set mcp_tools null"), Some(Timing::Deferred));
    assert_eq!(timing(".reasoning high"), Some(Timing::Deferred));
}

#[test]
fn a_prefix_change_waits_so_the_held_lines_read_as_typed() {
    for key in READING_SET_KEYS {
        let line = format!(".set {key} slash");
        assert_eq!(
            timing(&line),
            Some(Timing::Queue("changes how lines are read")),
            "{line}"
        );
    }
}

/// A `.mesh` line runs beside the turn unless it switches the node on or
/// off, the brief mode the session's context holds, or the mesh identity.
#[test]
fn mesh_verbs_run_now_unless_they_switch_the_node_the_brief_mode_or_the_identity() {
    for line in [
        ".mesh",
        ".mesh help",
        ".mesh help people",
        ".mesh status",
        ".mesh status \"ship the release\"",
        ".mesh status clear",
        ".mesh session name ab12cd34 \"laptop\"",
        ".mesh connect ab12-cd34",
        ".mesh connect ab12-cd34 --user",
        ".mesh doctor",
        ".mesh people",
        ".mesh people list",
        ".mesh people info ab12cd34",
        ".mesh people status ab12cd34",
        ".mesh people name ab12cd34 \"Sam\"",
        ".mesh access trust session ab12cd34",
        ".mesh access revoke ab12cd34",
        ".mesh access block session ab12cd34",
        ".mesh access unblock session ab12cd34",
        ".mesh access forget ab12cd34",
        ".mesh access requests",
        ".mesh access ask ab12cd34",
        ".mesh invite",
        ".mesh invite create --uses 2",
        ".mesh invite list",
        ".mesh invite cancel ab12-cd34",
        ".mesh invite accept ab12-cd34",
        ".mesh messaging send ab12cd34 \"hi\"",
        ".mesh messaging broadcast \"hi\"",
        ".mesh messaging inbox",
        ".mesh messaging inbox clear",
        ".mesh messaging sync",
        ".mesh messaging sent",
        ".mesh messaging follow-up p1 \"yes\"",
        ".mesh envoy brief",
        ".mesh envoy brief note \"off until noon\"",
        ".mesh envoy brief note clear",
        ".mesh envoy memory",
        ".mesh envoy questions",
        ".mesh envoy answer p1 \"yes\"",
        ".mesh envoy dismiss p1",
        ".mesh files list",
        ".mesh files allow docs/*.md",
        ".mesh files deny secrets/*",
        ".mesh files unshare docs/*.md",
        ".mesh files requests",
        ".mesh files grant r1",
        ".mesh files refuse r1",
        ".mesh files request ab12cd34 docs/a.md",
        ".mesh files fetch ab12cd34 docs/a.md",
        ".mesh work grant ab12cd34 --profiles review --yes",
        ".mesh work revoke ab12cd34 --yes",
        ".mesh work grants",
        ".mesh work profiles",
        ".mesh work queue",
        ".mesh work queue ab12cd34",
        ".mesh work cancel t0001abc --yes",
        ".mesh task send ab12cd34 \"say hi\"",
        ".mesh task cancel t0001abc",
        ".mesh task list",
        ".mesh config",
        ".mesh config show",
        ".mesh network",
        ".mesh network find --keep --yes",
        ".mesh network list",
        ".mesh network remove Hub --yes",
    ] {
        assert_eq!(timing(line), Some(Timing::Now), "{line}");
    }
    for (line, reason) in [
        (".mesh setup", "asks questions while it runs"),
        (".mesh on", "changes the tools the model is offered"),
        (".mesh on --fresh", "changes the tools the model is offered"),
        (
            ".mesh on --yes --fresh",
            "changes the tools the model is offered",
        ),
        (".mesh off", "changes the tools the model is offered"),
        (".mesh envoy brief auto", "changes the brief mode"),
        (".mesh envoy brief manual", "changes the brief mode"),
        (".mesh envoy brief off", "changes the brief mode"),
        (
            ".mesh config rotate-identity",
            "changes this session's mesh identity",
        ),
        (
            ".mesh config rotate-identity --confirm rotate-ab12cd34",
            "changes this session's mesh identity",
        ),
    ] {
        assert_eq!(timing(line), Some(Timing::Queue(reason)), "{line}");
    }
    assert_eq!(
        lookup("/mesh off", CommandPrefix::Slash).map(|(_, timing)| *timing),
        Some(Timing::Queue("changes the tools the model is offered"))
    );
}

/// The `.mesh` commands that run beside a turn, by (group, verb).
const MESH_NOW: &[(&str, &str)] = &[
    ("", "connect"),
    ("", "status"),
    ("", "session"),
    ("", "doctor"),
    ("", "help"),
    ("people", "list"),
    ("people", "name"),
    ("people", "info"),
    ("people", "status"),
    ("access", "trust"),
    ("access", "revoke"),
    ("access", "block"),
    ("access", "unblock"),
    ("access", "forget"),
    ("access", "requests"),
    ("access", "ask"),
    ("invite", "create"),
    ("invite", "list"),
    ("invite", "cancel"),
    ("invite", "accept"),
    ("network", "find"),
    ("network", "list"),
    ("network", "remove"),
    ("steering", "grant"),
    ("steering", "revoke"),
    ("steering", "list"),
    ("steering", "log"),
    ("messaging", "send"),
    ("messaging", "broadcast"),
    ("messaging", "inbox"),
    ("messaging", "sync"),
    ("messaging", "sent"),
    ("messaging", "follow-up"),
    ("envoy", "brief"),
    ("envoy", "memory"),
    ("envoy", "questions"),
    ("envoy", "answer"),
    ("envoy", "dismiss"),
    ("files", "list"),
    ("files", "allow"),
    ("files", "deny"),
    ("files", "unshare"),
    ("files", "requests"),
    ("files", "grant"),
    ("files", "refuse"),
    ("files", "request"),
    ("files", "fetch"),
    ("work", "grant"),
    ("work", "revoke"),
    ("work", "grants"),
    ("work", "profiles"),
    ("work", "queue"),
    ("work", "cancel"),
    ("task", "send"),
    ("task", "cancel"),
    ("task", "list"),
    ("config", "show"),
];

/// The `.mesh` commands that wait for the turn, by (group, verb).
const MESH_QUEUED: &[(&str, &str)] = &[
    ("", "setup"),
    ("", "on"),
    ("", "off"),
    ("steering", "exclude"),
    ("steering", "include"),
    ("steering", "on"),
    ("steering", "off"),
    ("steering", "autonomous"),
    ("config", "rotate-identity"),
];

/// Every `.mesh` command is classified here on purpose, so one added to the
/// mesh dispatch fails until someone decides whether it may run beside a turn.
#[test]
fn every_mesh_command_has_the_timing_it_was_classified_with() {
    for spec in COMMANDS {
        let (group, verb) = (&spec.group, &spec.verb);
        let line = if group.is_empty() {
            format!(".mesh {verb}")
        } else {
            format!(".mesh {group} {verb}")
        };
        let now = MESH_NOW.contains(&(*group, *verb));
        let queued = MESH_QUEUED.contains(&(*group, *verb));
        match timing(&line) {
            Some(Timing::Now) => assert!(now && !queued, "{line} runs now unclassified"),
            Some(Timing::Queue(_)) => assert!(queued && !now, "{line} queues unclassified"),
            other => panic!("{line} has no expected timing: {other:?}"),
        }
    }
    for (group, verb) in MESH_NOW.iter().chain(MESH_QUEUED) {
        assert!(
            COMMANDS
                .iter()
                .any(|spec| spec.group == *group && spec.verb == *verb),
            "{group} {verb} is not a .mesh command"
        );
    }
}

#[test]
#[serial]
fn run_now_gives_what_the_repl_prints() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now");
        let mut ctx = chat_ctx();
        let sysinfo = ctx.sysinfo(&ctx.app.config).unwrap();
        assert_eq!(
            run_now(&mut ctx, ".info", create_abort_signal())
                .await
                .unwrap(),
            CommandOutput::Text(sysinfo)
        );
        assert_eq!(
            run_now(&mut ctx, ".help", create_abort_signal())
                .await
                .unwrap(),
            CommandOutput::Text(format!("{}\n", repl_help_text(CommandPrefix::Dot)))
        );
        assert_eq!(
            run_now(&mut ctx, ".cost", create_abort_signal())
                .await
                .unwrap(),
            CommandOutput::Text(ctx.cost_report())
        );
        let err = run_now(&mut ctx, ".info bogus", create_abort_signal())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unknown command"), "{err}");
    });
}

/// Inside a macro `.edit` is refused before any editor opens, as the
/// REPL refuses it.
#[test]
#[serial]
fn run_now_refuses_an_editor_inside_a_macro() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-macro-edit");
        let mut ctx = chat_ctx();
        ctx.macro_flag = true;
        let err = run_now(&mut ctx, ".edit config", create_abort_signal())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Cannot perform this operation because you are in a macro"
        );
    });
}

/// A `.mesh` line beside a turn returns what the REPL prints for it, and
/// its error, and prints none of it.
#[test]
#[serial]
fn run_now_returns_what_a_mesh_line_prints_without_printing_it() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-mesh");
        let _capture = capture::install();
        let mut ctx = chat_ctx();
        mesh::run(&mut ctx, create_abort_signal(), Some("help"))
            .await
            .unwrap();
        let printed: String = capture::lines()
            .into_iter()
            .map(|(_, text)| format!("{text}\n"))
            .collect();
        assert!(printed.contains("mesh"), "{printed}");
        let before = capture::lines().len();
        assert_eq!(
            run_now(&mut ctx, ".mesh help", create_abort_signal())
                .await
                .unwrap(),
            CommandOutput::Text(printed)
        );
        let err = run_now(&mut ctx, ".mesh status", create_abort_signal())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Mesh is off"), "{err}");
        assert_eq!(capture::lines().len(), before, "{:?}", capture::lines());
    });
}

/// Inside a macro a `.mesh` line is refused before it runs, and nothing it
/// would print is captured or printed.
#[test]
#[serial]
fn run_now_refuses_a_mesh_line_inside_a_macro() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-macro-mesh");
        let _capture = capture::install();
        let mut ctx = chat_ctx();
        ctx.macro_flag = true;
        let err = run_now(&mut ctx, ".mesh help", create_abort_signal())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Cannot perform this operation because you are in a macro"
        );
        assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    });
}

/// A `.mesh` line that prints and then fails keeps what it printed, shown
/// before the error as the REPL shows it: a join prints its preview before
/// the start is refused by a relay nobody listens on.
#[test]
#[serial]
#[cfg(unix)]
fn run_now_keeps_what_a_failing_mesh_line_printed() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-mesh-failed");
        let _capture = capture::install();
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            mesh: rnsd_config(closed_port().await),
            function_calling_support: true,
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        ctx.session = Some(serde_yaml::from_str("model: provider:test\nmessages: []").unwrap());
        let output = run_now(&mut ctx, ".mesh on --yes", create_abort_signal())
            .await
            .unwrap();
        let CommandOutput::Failed { text, error } = output else {
            panic!("the refused join did not fail with its text: {output:?}");
        };
        assert!(text.contains("What leaves this machine"), "{text}");
        assert!(!text.contains("Joined the mesh as "), "{text}");
        assert!(!error.trim().is_empty());
        assert!(ctx.app.mesh.get().is_none());
        assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    });
}

/// A `.mesh` verb that confirms asks through the prompter, the dialog
/// the turn's own questions use: a no changes nothing and a yes applies.
#[test]
#[serial]
fn run_now_asks_a_mesh_confirmation_through_the_prompter() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-mesh-confirm");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _capture = capture::install();
        let mut ctx = chat_ctx();
        let prompter = Arc::new(ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(false),
            PromptAnswer::Confirmed(true),
        ]));
        ctx.prompter = prompter.clone();
        ctx.app
            .mesh
            .peer_inbox()
            .deliver(PeerMessage::new(RawPeerMessage {
                source_identity: "cd".repeat(16),
                source_destination: "ab".repeat(16),
                destination: "01".repeat(16),
                title: None,
                content: "hello".to_string(),
                content_lossy: false,
                fields: None,
                timestamp: 0.0,
                message_id: "m1".repeat(16),
                in_reply_to: None,
                kind: PeerKind::Message,
                via: PeerVia::Direct,
                thread: None,
                disposition: None,
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            }));
        assert_eq!(
            run_now(
                &mut ctx,
                ".mesh messaging inbox clear",
                create_abort_signal()
            )
            .await
            .unwrap(),
            CommandOutput::Text("Nothing was changed.\n".to_string())
        );
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert!(
            req.question.starts_with("Clear 1 message from your inbox?"),
            "{}",
            req.question
        );
        assert_eq!(ctx.app.mesh.peer_inbox().human_view().shown, 1);

        let CommandOutput::Text(cleared) = run_now(
            &mut ctx,
            ".mesh messaging inbox clear",
            create_abort_signal(),
        )
        .await
        .unwrap() else {
            panic!("the confirmed clear failed");
        };
        assert!(
            cleared.starts_with("Cleared 1 message from your inbox."),
            "{cleared}"
        );
        assert_eq!(prompter.requests().len(), 2);
        assert_eq!(ctx.app.mesh.peer_inbox().human_view().shown, 0);
        assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    });
}

/// A setting typed during a turn changes the snapshot it is checked on,
/// and a bad one fails there as an idle `.set` would; with no value it
/// gives the REPL's usage line and nothing to apply.
#[test]
#[serial]
fn run_now_checks_a_setting_on_the_snapshot() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-run-now-setting");
        let mut snapshot = chat_ctx();
        assert_eq!(
            run_now(&mut snapshot, ".set temperature 0.5", create_abort_signal())
                .await
                .unwrap(),
            CommandOutput::Deferred
        );
        assert_eq!(snapshot.app.config.temperature, Some(0.5));
        assert!(
            run_now(&mut snapshot, ".set bogus 1", create_abort_signal())
                .await
                .is_err()
        );
        let CommandOutput::Text(usage) = run_now(&mut snapshot, ".set", create_abort_signal())
            .await
            .unwrap()
        else {
            panic!("a bare .set was taken as a setting");
        };
        assert!(usage.contains("Usage: .set"), "{usage}");
    });
}

/// The replay applies each line in order and names the ones that fail,
/// a line that no longer reads as a setting among them.
#[test]
#[serial]
fn replaying_settings_applies_them_in_order_and_reports_failures() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-replay-deferred");
        let mut ctx = chat_ctx();
        let lines = [
            ".set temperature 0.5",
            ".set bogus 1",
            "/set temperature 0.6",
            ".set temperature 0.7",
        ];
        let failed = replay_deferred(&mut ctx, lines.map(String::from).to_vec()).await;
        assert_eq!(ctx.app.config.temperature, Some(0.7));
        let failed: Vec<&str> = failed.iter().map(|(line, _)| line.as_str()).collect();
        assert_eq!(failed, [".set bogus 1", "/set temperature 0.6"]);
    });
}
