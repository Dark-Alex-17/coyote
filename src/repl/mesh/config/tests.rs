use super::*;
use crate::config::mesh_config::MeshRnsd;
use crate::mesh::test_support::PropagationNode;
use crate::repl::mesh::tests::INFO_SNAPSHOT;
use rns_transport::destination::{DestinationName, SingleOutputDestination};
use rns_transport::identity::PrivateIdentity as TransportIdentity;
use rns_transport::rand_core::OsRng;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn the_status_lan_line_counts_hosts_and_is_left_out_without_a_count() {
    assert_eq!(
        render_lan_line(Some(0)).as_deref(),
        Some("other machines on this network: 0")
    );
    assert_eq!(
        render_lan_line(Some(1)).as_deref(),
        Some("other machines on this network: 1")
    );
    assert_eq!(
        render_lan_line(Some(12)).as_deref(),
        Some("other machines on this network: 12")
    );
    assert_eq!(render_lan_line(None), None);
}

/// The `rnsd:` line of `.mesh status` names the endpoint the node dials, not the
/// interface label, followed by the state in the words `.mesh config show` uses.
#[test]
fn the_status_rnsd_line_names_the_endpoint_and_each_state() {
    let status = |state: InterfaceState| InterfaceStatus {
        label: "local rnsd at 127.0.0.1:37428".into(),
        endpoint: "127.0.0.1:37428".into(),
        state,
    };
    let dial_failed = |advice| InterfaceState::Connecting {
        dial_failure: Some(DialFailure {
            reason: "nothing is listening at 127.0.0.1:37428".into(),
            advice,
        }),
    };
    assert_eq!(
        render_rnsd_line(&status(InterfaceState::Connected)),
        "rnsd: 127.0.0.1:37428 connected"
    );
    assert_eq!(
        render_rnsd_line(&status(InterfaceState::Connecting { dial_failure: None })),
        "rnsd: 127.0.0.1:37428 connecting"
    );
    assert_eq!(
        render_rnsd_line(&status(dial_failed(DialAdvice::StartRnsd))),
        "rnsd: 127.0.0.1:37428 not running, retrying: nothing is listening at 127.0.0.1:37428"
    );
    assert_eq!(
        render_rnsd_line(&status(dial_failed(DialAdvice::Redialing))),
        "rnsd: 127.0.0.1:37428 connecting, retrying: nothing is listening at 127.0.0.1:37428"
    );
    assert_eq!(
        render_rnsd_line(&InterfaceStatus {
            label: "local rnsd at @rns/default".into(),
            endpoint: "@rns/default".into(),
            state: InterfaceState::Disconnected {
                reason: "rnsd closed the socket".into(),
            },
        }),
        "rnsd: @rns/default lost, retrying: rnsd closed the socket"
    );
}

mod turn_off_line_tests {
    use super::*;

    #[test]
    fn mesh_off_names_mesh_on_once_with_the_mesh_off_in_config() {
        for (already_off, line) in [
            (
                false,
                "Mesh is off for this session; `.mesh on` joins again.",
            ),
            (
                true,
                "Mesh is already off for this session; `.mesh on` joins again.",
            ),
        ] {
            let shown = turn_off_line(already_off, false);
            assert_eq!(shown, line);
            assert_eq!(shown.matches(".mesh on").count(), 1, "{shown}");
        }
    }

    #[test]
    fn mesh_off_names_mesh_on_once_with_the_mesh_on_in_config() {
        for (already_off, line) in [
            (
                false,
                "Mesh is off for this session (it stays off for the rest of this run); `.mesh on` joins again.",
            ),
            (
                true,
                "Mesh is already off for this session (it stays off for the rest of this run); `.mesh on` joins again.",
            ),
        ] {
            let shown = turn_off_line(already_off, true);
            assert_eq!(shown, line);
            assert_eq!(shown.matches(".mesh on").count(), 1, "{shown}");
        }
    }
}

#[test]
fn the_confirmation_names_the_local_rnsd_it_joins_through() {
    let config = MeshConfig {
        rnsd: MeshRnsd {
            port: Some(37429),
            instance: None,
        },
        ..MeshConfig::default()
    };
    assert_eq!(
        on_question(&config),
        "Join the mesh through the mesh service at 127.0.0.1:37429, visible to everyone it reaches?"
    );
}

/// The fresh id row counts the invites still open, which name the old address, and
/// keeps to its plain sentence when there are none.
#[test]
fn the_fresh_id_preview_row_counts_the_invites_still_open() {
    let config = MeshConfig::default();
    let row = |text: &str| {
        text.lines()
            .find(|line| line.starts_with("  fresh id: "))
            .map(str::to_string)
    };
    let plain = "  fresh id: this session gets a new mesh id and address; whoever trusted the old address must trust the new one, and invite codes made before it name the old address";
    assert_eq!(
        row(&render_on_preview(&config, "work", Some(0), None)).as_deref(),
        Some(plain)
    );
    assert_eq!(
        row(&render_on_preview(&config, "work", Some(2), None)),
        Some(format!("{plain} (2 still open: `.mesh invite list`)"))
    );
    assert_eq!(row(&render_on_preview(&config, "work", None, None)), None);
}

#[test]
fn on_preview_names_what_leaves_to_whom_and_the_off_command() {
    let config = MeshConfig {
        display_name: Some("Ann".into()),
        ..MeshConfig::default()
    };
    let text = render_on_preview(&config, "work", None, None);
    assert!(text.contains("session 'work'"), "{text}");
    assert!(text.contains("config.yaml is not changed"), "{text}");
    assert!(text.contains("online notice:"), "{text}");
    assert!(
        text.contains(
            "\n  mailbox sync: your session identifies itself to the nearest mailbox server seen, at join and every 300 s; .mesh messaging sync runs one now\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("\n  display name: 'Ann', in every online notice\n"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "\n  the mesh service on this machine at {}: {LOCAL_RNSD_AUDIENCE}\n",
            config.rnsd.endpoint()
        )),
        "{text}"
    );
    assert!(
        text.contains(
            "\n  status card: this session's objective, state, repo and todo, served to trusted sessions on request\n  brief: what your envoy answers trusted sessions from (the card, the session digest in auto mode, your note and the todo list); it is never sent as such\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with("Turn it off again with `.mesh off`."),
        "{text}"
    );
    assert!(!text.contains("fresh id:"), "{text}");

    let quiet = MeshConfig {
        announce: false,
        ..MeshConfig::default()
    };
    let text = render_on_preview(&quiet, "work", Some(0), None);
    assert!(text.contains("online notice: nothing until"), "{text}");
    assert!(
        text.contains(
            "\n  mailbox sync: off (`announce` is false); .mesh messaging sync runs one\n"
        ),
        "{text}"
    );
    assert!(text.contains("display name: none"), "{text}");
    assert!(
        text.contains("fresh id: this session gets a new mesh id and address"),
        "{text}"
    );

    let manual = MeshConfig {
        propagation_sync_interval_secs: 0,
        ..MeshConfig::default()
    };
    let text = render_on_preview(&manual, "work", None, None);
    assert!(
        text.contains(
            "\n  mailbox sync: off (propagation_sync_interval_secs: 0); .mesh messaging sync runs one\n"
        ),
        "{text}"
    );
    let quiet_and_manual = MeshConfig {
        announce: false,
        ..manual
    };
    let text = render_on_preview(&quiet_and_manual, "work", None, None);
    assert!(
        text.contains("mailbox sync: off (`announce` is false)"),
        "`announce` is false is the reason given when both are off: {text}"
    );
}

#[test]
fn on_preview_brief_row_follows_the_brief_mode() {
    let manual = MeshConfig {
        brief: MeshBrief::Manual,
        ..MeshConfig::default()
    };
    let text = render_on_preview(&manual, "work", None, None);
    assert!(
        text.contains(
            "\n  status card: this session's objective, state, repo and todo, served to trusted sessions on request\n  brief: what your envoy answers trusted sessions from (the card, your note and the todo list); it is never sent as such\n"
        ),
        "{text}"
    );
    assert!(!text.contains("session digest"), "{text}");

    let off = MeshConfig {
        brief: MeshBrief::Off,
        ..MeshConfig::default()
    };
    let text = render_on_preview(&off, "work", None, None);
    assert!(
        text.contains(
            "\n  status card: this session's objective, state, repo and todo, served to trusted sessions on request\n  brief: none (brief mode is off): your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card; .mesh envoy brief auto or .mesh envoy brief manual turns it on\n"
        ),
        "{text}"
    );
    assert!(!text.contains("never sent as such"), "{text}");
}

/// The config arm names the endpoint `mesh.rnsd` resolves to, and the live arm the
/// endpoint of the node's connected rnsd row.
#[test]
fn reach_line_names_the_local_rnsd_endpoint() {
    let default_endpoint = MeshConfig::default().rnsd.endpoint();
    assert_eq!(
        reach_line(&reach_facts_of_config(&MeshConfig::default())),
        format!("via the mesh service at {default_endpoint} - rnstatus shows what it reaches")
    );
    for endpoint in ["@rns/default", "127.0.0.1:37428"] {
        let local = InterfaceStatus {
            label: format!("local rnsd at {endpoint}"),
            endpoint: endpoint.to_string(),
            state: InterfaceState::Connected,
        };
        assert_eq!(
            reach_line(&reach_facts_of_states(&[local])),
            format!("via the mesh service at {endpoint} - rnstatus shows what it reaches")
        );
    }
    let lab = MeshConfig {
        rnsd: MeshRnsd {
            port: Some(37429),
            instance: Some("lab".to_string()),
        },
        ..MeshConfig::default()
    };
    assert_eq!(
        reach_facts_of_config(&lab),
        vec!["127.0.0.1:37429".to_string()]
    );
}

/// Only a connected rnsd reaches anything: with nothing connected the row `info`
/// shows is the nothing-reachable line, worded in the states' own vocabulary.
#[test]
fn reach_row_of_states_reads_connected_interfaces_only_and_says_nothing_reachable_otherwise() {
    let local = |state: InterfaceState| InterfaceStatus {
        label: "local rnsd at 127.0.0.1:4242".into(),
        endpoint: "127.0.0.1:4242".into(),
        state,
    };
    assert_eq!(
        reach_row_of_states(&[local(InterfaceState::Connected)]),
        "via the mesh service at 127.0.0.1:4242 - rnstatus shows what it reaches"
    );
    assert_eq!(
        reach_row_of_states(&[local(InterfaceState::Connecting { dial_failure: None })]),
        NOTHING_REACHABLE_YET_LINE
    );
    assert_eq!(
        NOTHING_REACHABLE_YET_LINE,
        "nothing reachable yet (the mesh service is not connected; the `rnsd` row below says why)"
    );
}

/// The rows cover every shape of `Connecting`: a dial failure whose kind says nothing
/// listens (start rnsd), one the client's redials may get past (no answer in time),
/// and no reason while the attached client has neither connected nor failed a dial
/// (neither tells the user to start rnsd); `Disconnected` carries the sentence for the
/// client's drop, and a connected rnsd warns of nothing.
#[test]
fn interface_warnings_name_the_tail_for_each_rnsd_state() {
    let states = [
        InterfaceStatus {
            label: "local rnsd at 127.0.0.1:4242".into(),
            endpoint: "127.0.0.1:4242".into(),
            state: InterfaceState::Connected,
        },
        InterfaceStatus {
            label: "local rnsd at 127.0.0.1:37428".into(),
            endpoint: "127.0.0.1:37428".into(),
            state: InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    reason: "nothing is listening at 127.0.0.1:37428".into(),
                    advice: DialAdvice::StartRnsd,
                }),
            },
        },
        InterfaceStatus {
            label: "local rnsd at 127.0.0.1:37428".into(),
            endpoint: "127.0.0.1:37428".into(),
            state: InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    reason: "rnsd did not answer".into(),
                    advice: DialAdvice::Redialing,
                }),
            },
        },
        InterfaceStatus {
            label: "local rnsd at @rns/default".into(),
            endpoint: "@rns/default".into(),
            state: InterfaceState::Connecting { dial_failure: None },
        },
        InterfaceStatus {
            label: "local rnsd at @rns/default".into(),
            endpoint: "@rns/default".into(),
            state: InterfaceState::Disconnected {
                reason: "rnsd closed the socket".into(),
            },
        },
        InterfaceStatus {
            label: "local rnsd at @rns/default".into(),
            endpoint: "@rns/default".into(),
            state: InterfaceState::Disconnected {
                reason: "the connection ended".into(),
            },
        },
    ];

    assert_eq!(
        interface_warnings(&states),
        vec![
            "WARNING: local rnsd at 127.0.0.1:37428 is not reachable yet: nothing is listening at 127.0.0.1:37428; start the mesh service (`rnsd`), and `.mesh config show` shows when it connects".to_string(),
            "WARNING: local rnsd at 127.0.0.1:37428 is not reachable yet: rnsd did not answer; the transport keeps redialing it, and `.mesh config show` shows when it connects".to_string(),
            "WARNING: local rnsd at @rns/default has not finished connecting; mesh traffic through it waits until it does".to_string(),
            "WARNING: local rnsd at @rns/default lost its connection: rnsd closed the socket; the transport is redialing it, and `.mesh config show` shows when it reconnects".to_string(),
            "WARNING: local rnsd at @rns/default lost its connection: the connection ended; the transport is redialing it, and `.mesh config show` shows when it reconnects".to_string(),
        ]
    );
}

#[test]
fn the_rnsd_row_shows_the_endpoint_and_its_state() {
    let lost = InterfaceStatus {
        label: "local rnsd at 127.0.0.1:4242".into(),
        endpoint: "127.0.0.1:4242".into(),
        state: InterfaceState::Disconnected {
            reason: "rnsd closed the socket".into(),
        },
    };
    let connected = InterfaceStatus {
        state: InterfaceState::Connected,
        ..lost.clone()
    };
    let not_running = InterfaceStatus {
        state: InterfaceState::Connecting {
            dial_failure: Some(DialFailure {
                reason: "nothing is listening at 127.0.0.1:4242".into(),
                advice: DialAdvice::StartRnsd,
            }),
        },
        ..lost.clone()
    };

    assert_eq!(RNSD_KEY, "rnsd");
    assert_eq!(
        rnsd_row_value(&lost),
        "127.0.0.1:4242  lost, retrying: rnsd closed the socket"
    );
    assert_eq!(rnsd_row_value(&connected), "127.0.0.1:4242  connected");
    assert_eq!(
        rnsd_row_value(&not_running),
        "127.0.0.1:4242  not running, retrying: nothing is listening at 127.0.0.1:4242"
    );
}

#[test]
fn cwd_warning_fires_for_home_and_roots_only() {
    let home = PathBuf::from("/Users/ann");
    assert!(cwd_warning(&home, Some(&home)).is_some());
    assert!(cwd_warning(Path::new("/"), Some(&home)).is_some());
    assert!(cwd_warning(&home.join("code").join("app"), Some(&home)).is_none());
    assert!(cwd_warning(Path::new("/srv/app"), None).is_none());
}

#[cfg(unix)]
#[test]
fn cwd_warning_sees_through_a_symlinked_home() {
    let tmp = crate::mesh::test_support::TempDir::new("cwd-symlink-home");
    let home = tmp.path.join("home");
    let link = tmp.path.join("home-link");
    std::fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&home, &link).unwrap();
    assert!(cwd_warning(&link, Some(&home)).is_some());
    assert!(cwd_warning(&home, Some(&link)).is_some());
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    assert!(cwd_warning(&project, Some(&link)).is_none());
}

/// The node facts of a `.mesh config show` with the node on, the shipped default (the
/// local rnsd, as a non-Linux host labels it) connected, nothing retired or heard yet:
/// the rows the Commands page carries, the ages the page cannot know as placeholders.
#[test]
fn info_table_snapshot() {
    let rows = [
        ("user ID", "<user ID>"),
        ("session address", "<session address>"),
        ("session id", "<session id>"),
        ("rnsd", "127.0.0.1:37428  connected"),
        ("joined", "<age>"),
        ("last seen", "<age> (next in <span>)"),
        ("envoy memory", "0 conversations, 0 users"),
        ("propagation_nodes", "none heard yet"),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()));
    assert_eq!(render_info_table(rows.to_vec()), INFO_SNAPSHOT);
}

/// `joined` is the node's age; `last seen` is the age of its last announce of
/// any kind and how long until the heartbeat's next tick, which counts from the join
/// in whole periods, or `ANNOUNCE_OFF_ROW` for a node configured silent.
#[test]
fn liveness_rows_count_the_next_tick_from_the_join() {
    let now = SystemTime::now();
    let joined = now - Duration::from_secs(12 * 60);
    let announced = now - Duration::from_secs(3 * 60);
    assert_eq!(
        liveness_rows(joined, Some(announced), true, now),
        vec![
            ("joined".to_string(), "12m ago".to_string()),
            ("last seen".to_string(), "3m ago (next in 49m)".to_string()),
        ]
    );
    let silent = liveness_rows(joined, None, false, now);
    assert_eq!(silent[1].1, "never (`announce` is off)", "{silent:?}");
    let silent = liveness_rows(joined, Some(announced), false, now);
    assert_eq!(silent[1].1, "never (`announce` is off)", "{silent:?}");
    assert_eq!(
        liveness_rows(joined, None, true, now)[1].1,
        "none yet (next in 49m)"
    );
    let old = now - Duration::from_secs(2 * 3600);
    assert_eq!(
        liveness_rows(old, Some(announced), true, now),
        vec![
            ("joined".to_string(), "2h ago".to_string()),
            ("last seen".to_string(), "3m ago (next in 2m)".to_string()),
        ],
        "the ticker wraps every period"
    );
}

#[test]
fn predecessors_text_sanitises_an_unparsable_rotated_at() {
    let now = SystemTime::now();
    let raw = "yesterday\u{1b}[31m\nish";
    let all = [Predecessor {
        version: identity::PREDECESSOR_RECORD_VERSION,
        identity_hash: "ab".repeat(16),
        rotated_at: raw.to_string(),
        reason: "rotate".to_string(),
    }];

    let text = predecessors_text(Ok(&all), now).unwrap();

    let shown = display_text(raw, DISPLAY_NAME_MAX_CHARS).unwrap();
    assert_eq!(
        text,
        format!(
            "1 (latest {} rotated {shown})",
            short(&all[0].identity_hash)
        )
    );
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(!text.contains('\n'), "{text:?}");
}

#[test]
fn propagation_node_rows_list_nearest_first_or_say_none() {
    let now = SystemTime::now();
    let none = propagation_node_rows(Vec::new(), &[], now);
    assert_eq!(
        none,
        vec![(
            "propagation_nodes".to_string(),
            "none heard yet".to_string()
        )],
        "one row and no selection rule before a node is heard"
    );

    let record = |hops: u8, aspect: &str, last_seen: SystemTime| PropagationNodeRecord {
        node: PropagationNode {
            destination: SingleOutputDestination::new(
                *TransportIdentity::new_from_rand(OsRng).as_identity(),
                DestinationName::new("lxmf", aspect),
            )
            .desc,
            stamp_cost: 8,
            per_transfer_limit_kb: 256,
            propagation_enabled: true,
        },
        hops,
        last_seen,
    };
    let heard = now - Duration::from_secs(60);
    let far = record(3, "far", heard);
    let near = record(1, "near", heard);
    let aged_out = record(0, "aged", now - Duration::from_secs(365 * 24 * 60 * 60));
    let far_hex = far.node.destination.address_hash.to_hex_string();
    let near_hex = near.node.destination.address_hash.to_hex_string();
    let rows = propagation_node_rows(vec![far, near, aged_out], &[], now);
    assert_eq!(
        rows.len(),
        2,
        "one row per node heard, none for one aged out: {rows:?}"
    );
    assert!(
        rows[0].0 == "propagation_nodes[0]" && rows[0].1.contains(&near_hex),
        "the renderer itself puts the 1-hop node first: {rows:?}"
    );
    assert!(rows[0].1.ends_with(" (1 hop(s), 1m ago)"), "{rows:?}");
    assert!(
        rows[1].0 == "propagation_nodes[1]" && rows[1].1.contains(&far_hex),
        "{rows:?}"
    );

    let stale = now - PROPAGATION_NODE_TTL - Duration::from_secs(60);
    let rows = propagation_node_rows(
        vec![record(1, "old", stale), record(2, "older", stale)],
        &[],
        now,
    );
    assert_eq!(
        rows,
        vec![(
            "propagation_nodes".to_string(),
            "none seen in the last 24 h (2 aged out); .mesh messaging sync finds one once it comes online again"
                .to_string()
        )],
        "nodes that all aged out are counted, not reported as never heard"
    );

    let configured = record(2, "configured", now);
    let configured_hex = configured.node.destination.address_hash.to_hex_string();
    let heard_only = record(1, "heard", heard);
    let heard_hex = heard_only.node.destination.address_hash.to_hex_string();
    let unresolved_hex = "ab".repeat(16);
    let rows = propagation_node_rows(
        vec![configured, heard_only, record(5, "aged", stale)],
        &[configured_hex.clone(), unresolved_hex.clone()],
        now,
    );
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(
        rows[0],
        (
            "propagation_nodes[0]".to_string(),
            format!("{heard_hex} (1 hop(s), 1m ago)")
        ),
        "a node heard but not configured reads as before"
    );
    assert_eq!(
        rows[1],
        (
            "propagation_nodes[1]".to_string(),
            format!("{configured_hex} (configured, 2 hop(s), 0s ago)")
        ),
        "a configured node that is filed says so beside its hops and age"
    );
    assert_eq!(
        rows[2],
        (
            "propagation_nodes[2]".to_string(),
            format!("{unresolved_hex} (configured, not resolved yet; asking again every 30 s)")
        ),
        "a configured hash not filed is listed and flagged"
    );
    assert_eq!(
        propagation_node_rows(Vec::new(), std::slice::from_ref(&unresolved_hex), now),
        vec![(
            "propagation_nodes[0]".to_string(),
            format!("{unresolved_hex} (configured, not resolved yet; asking again every 30 s)")
        )],
        "with nothing filed the configured hash still shows, in place of none heard yet"
    );
}

fn mesh_enabled_repl_ctx() -> RequestContext {
    let mut ctx = RequestContext::new(
        std::sync::Arc::new(crate::config::AppState::test_default()),
        crate::config::WorkingMode::Repl,
    );
    ctx.update_app_config(|app| app.mesh.enabled = true);
    ctx.mesh_enabled_in_config = true;
    ctx.session = Some(crate::config::Session::default());
    ctx
}

#[test]
#[serial_test::serial]
fn a_worker_run_never_wants_an_autostart_with_the_mesh_enabled() {
    let ctx = mesh_enabled_repl_ctx();
    {
        let _worker = crate::function::user_interaction::WorkerRunGuard::set(false);
        assert!(autostart_wanted(&ctx));
    }
    let _worker = crate::function::user_interaction::WorkerRunGuard::set(true);
    assert!(!autostart_wanted(&ctx));
}

#[tokio::test]
#[serial_test::serial]
async fn a_worker_run_refuses_to_join_the_mesh_before_starting_a_node() {
    let _worker = crate::function::user_interaction::WorkerRunGuard::set(true);
    let mut ctx = mesh_enabled_repl_ctx();

    let err = autostart(&mut ctx).await.unwrap_err();

    assert_eq!(err.to_string(), MESH_OFF_IN_WORKER_RUN);
    assert!(ctx.app.mesh.get().is_none());
}

fn autostart_ctx() -> RequestContext {
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    RequestContext::new(app, crate::config::WorkingMode::Cmd)
}

#[test]
fn autostart_is_wanted_by_any_top_level_session_and_no_other() {
    assert!(autostart_wanted(&autostart_ctx()), "a one-shot run joins");

    type Change = fn(&mut RequestContext);
    let cases: [(&str, Change); 5] = [
        ("an envoy run", |ctx| {
            ctx.current_depth = 1;
            ctx.self_agent_id = Some("envoy-1".into());
        }),
        ("a spawned child", |ctx| {
            ctx.current_depth = 2;
            ctx.self_agent_id = Some("child-1".into());
        }),
        ("an isolated macro", |ctx| ctx.macro_flag = true),
        ("a non-isolated macro", |ctx| {
            ctx.macro_flag = true;
            ctx.macro_non_isolated = true;
        }),
        ("mesh off in config.yaml", |ctx| {
            ctx.mesh_enabled_in_config = false
        }),
    ];
    for (case, change) in cases {
        let mut ctx = autostart_ctx();
        change(&mut ctx);
        assert!(!autostart_wanted(&ctx), "{case}");
    }
}

#[test]
#[serial_test::serial]
fn a_one_shot_worker_run_does_not_want_an_autostart() {
    let ctx = autostart_ctx();
    let _worker = crate::function::user_interaction::WorkerRunGuard::set(true);
    assert!(!autostart_wanted(&ctx));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autostart_is_not_wanted_while_a_node_runs() {
    let started = crate::mesh::test_support::started_runtime("autostart-node-running").await;
    let ctx = autostart_ctx();
    ctx.app.mesh.install(started.runtime.clone()).unwrap();

    assert!(!autostart_wanted(&ctx));

    ctx.app.mesh.stop().await.unwrap();
    started.relay_handle.abort();
}
