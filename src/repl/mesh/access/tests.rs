use super::*;
use crate::config::{AppState, WorkingMode};
use crate::mesh::invite::{CodeError, CodeKind, ReplyCode};
use crate::repl::mesh::tests::{
    KNOCKS_SNAPSHOT, fixed_now, knock, table_footer, table_header, table_rows,
};
use crate::utils::create_abort_signal;
use serial_test::serial;
use std::future::Future;
use std::time::Duration;

/// `run_verb`'s poll frame is far larger than a test thread's stack, so the body runs on an
/// 8 MiB thread; two workers keep a node's tasks moving meanwhile.
fn run_async<F>(f: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn_scoped(scope, || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(f)
            })
            .unwrap()
            .join()
            .unwrap()
    })
}

fn connect_ctx() -> RequestContext {
    RequestContext::new(
        AppState::test_with(|config| config.mesh = MeshConfig::default()),
        WorkingMode::Repl,
    )
}

/// What `.mesh <line>` printed, and how it ended.
async fn connect_line(ctx: &mut RequestContext, line: &str) -> (String, Result<()>) {
    run_captured(ctx, create_abort_signal(), Some(line)).await
}

#[test]
#[serial]
fn connect_refuses_a_mistyped_code_with_the_reason_before_the_mesh_is_needed() {
    let _script = prompt_script::install_non_interactive();
    let mut ctx = connect_ctx();
    let code = InviteCode::new([7; 16], [9; 10]).to_string();
    for (line, reason) in [
        ("connect mesh-0400-20G3".to_string(), CodeError::TooShort),
        (format!("connect {code}0"), CodeError::TooLong),
        (
            format!("connect {}", code.replace('0', "U")),
            CodeError::BadCharacter('U'),
        ),
        (
            format!("connect {}", ReplyCode::new([7; 16], [9; 10])),
            CodeError::WrongKind {
                found: CodeKind::Reply,
            },
        ),
    ] {
        let (out, result) = run_async(connect_line(&mut ctx, &line));
        assert_eq!(
            result.unwrap_err().to_string(),
            reason.to_string(),
            "{line}"
        );
        assert!(out.is_empty(), "{line}: {out}");
    }
    let (_, result) = run_async(connect_line(&mut ctx, &format!("connect {code}")));
    assert_eq!(result.unwrap_err().to_string(), MESH_OFF);
}

#[test]
#[serial]
fn connect_without_a_code_prints_its_usage_and_refuses_both_scopes_at_once() {
    let _script = prompt_script::install_non_interactive();
    let mut ctx = connect_ctx();
    let usage = render_verb_help("", "connect");
    for line in ["connect", "connect --user"] {
        let (out, result) = run_async(connect_line(&mut ctx, line));
        result.unwrap();
        assert_eq!(out, format!("{usage}\n"), "{line}");
    }
    assert!(usage.starts_with("Usage: .mesh connect <code> [--user|--session]"));
    let code = InviteCode::new([7; 16], [9; 10]);
    for (line, flag) in [
        (format!("connect {code} --user --session"), "--session"),
        (format!("connect --session {code} --user"), "--user"),
        (format!("connect {code} --yes"), "--yes"),
    ] {
        let (_, result) = run_async(connect_line(&mut ctx, &line));
        assert_eq!(
            result.unwrap_err().to_string(),
            unexpected(flag, "", "connect").to_string(),
            "{line}"
        );
    }
}

#[cfg(unix)]
mod with_a_node {
    use super::*;
    use crate::mesh::MeshSlot;
    use crate::mesh::message::unanswered_path_request;
    use crate::mesh::test_support::{
        Announced, PeerSighting, StartedRuntime, announced, pair_where_b_has_not_heard_a,
        started_runtime,
    };
    use crate::testing::TestConfigDirGuard;
    use std::sync::Arc;

    const TOKEN: [u8; 10] = [0x5a; 10];

    struct Connecting {
        started: StartedRuntime,
        ctx: RequestContext,
        inviter: Announced,
    }

    impl Connecting {
        /// A started node that has seen the inviting session.
        async fn start(tag: &str) -> Self {
            let started = started_runtime(tag).await;
            let ctx = connect_ctx();
            ctx.app.mesh.install(started.runtime.clone()).unwrap();
            let inviter = announced(tag);
            started.runtime.peers().observe(
                PeerSighting {
                    destination_hash: inviter.destination_hash.clone(),
                    identity_hash: inviter.identity_hash.clone(),
                    name_hash: inviter.name_hash.clone(),
                    public_key: None,
                    display_name: Some("Ann".to_string()),
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            Self {
                started,
                ctx,
                inviter,
            }
        }

        fn own_session(&self) -> [u8; 16] {
            decode_hex(&self.started.runtime.current_destination_hash())
                .unwrap()
                .try_into()
                .unwrap()
        }

        fn invite_line(&self, tail: &str) -> String {
            let address = decode_hex(&self.inviter.destination_hash)
                .unwrap()
                .try_into()
                .unwrap();
            format!("connect {} {tail}", InviteCode::new(address, TOKEN))
        }

        fn standing(&self) -> IdentityStanding {
            self.started
                .runtime
                .trust()
                .identity_standing(&self.inviter.identity_hash)
        }

        fn records(&self) -> Vec<TrustRecord> {
            self.started.runtime.trust().records()
        }

        async fn stop(self) {
            assert!(self.ctx.app.mesh.stop().await.unwrap());
            self.started.relay_handle.abort();
        }
    }

    /// The reply code a successful connect printed, decoded.
    fn printed_reply(out: &str) -> ReplyCode {
        let line = out
            .lines()
            .find_map(|line| line.strip_prefix("Your reply code: "))
            .unwrap_or_else(|| panic!("no reply code: {out}"));
        ReplyCode::decode(line).unwrap()
    }

    fn invite_line_for(destination: &str, tail: &str) -> String {
        let address = decode_hex(destination).unwrap().try_into().unwrap();
        format!("connect {} {tail}", InviteCode::new(address, TOKEN))
    }

    /// What the lookup prints: its line, then the blank line left before the result.
    fn looking_for(destination: &str) -> String {
        format!(
            "{ANNOUNCE_WAIT_LEAD}{}{ANNOUNCE_WAIT_TAIL}\n\n",
            short(destination)
        )
    }

    #[test]
    #[serial]
    fn connect_looks_for_an_unseen_inviter_before_asking_for_the_scope() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-unseen");
        let _script = prompt_script::install_picks(&[
            PromptAnswer::Cancelled,
            PromptAnswer::Selected(CONNECT_ONLY_SESSION.to_string()),
        ]);
        run_async(async {
            let (relay, a, b) = pair_where_b_has_not_heard_a("repl-connect-unseen").await;
            let to_a = a.runtime.current_destination_hash();
            let slot_a = Arc::new(MeshSlot::default());
            slot_a.install(a.runtime.clone()).unwrap();
            let mut ctx = connect_ctx();
            ctx.app.mesh.install(b.runtime.clone()).unwrap();
            let line = invite_line_for(&to_a, "");
            let before = b.runtime.trust().records();

            let (out, result) = connect_line(&mut ctx, &line).await;
            result.unwrap();
            assert_eq!(out, looking_for(&to_a));
            assert_eq!(prompt_script::prompts_asked(), 1);
            assert!(b.runtime.peers().get(&to_a).is_some());
            assert_eq!(b.runtime.trust().records(), before);

            let (out, result) = connect_line(&mut ctx, &line).await;
            result.unwrap();
            assert!(!out.contains(ANNOUNCE_WAIT_LEAD), "{out}");
            let identity_of_a = b.runtime.peers().get(&to_a).unwrap().identity_hash;
            assert_eq!(
                b.runtime.trust().identity_standing(&identity_of_a),
                IdentityStanding::Trusted {
                    all_destinations: false
                }
            );
            let own: [u8; 16] = decode_hex(&b.runtime.current_destination_hash())
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(printed_reply(&out), ReplyCode::new(own, TOKEN));

            assert!(ctx.app.mesh.stop().await.unwrap());
            assert!(slot_a.stop().await.unwrap());
            relay.stop().await;
        });
    }

    #[test]
    #[serial]
    fn connect_to_a_silent_inviter_is_refused_without_asking_or_trusting() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-silent");
        let _script = prompt_script::install_picks(&[]);
        run_async(async {
            let mut fx = Connecting::start("connect-silent").await;
            let silent = hex_lower(&[0x6e; 16]);
            let before = fx.records();

            let (out, result) = connect_line(&mut fx.ctx, &invite_line_for(&silent, "")).await;

            assert_eq!(
                result.unwrap_err().to_string(),
                unanswered_path_request(&silent)
            );
            assert_eq!(out, looking_for(&silent));
            assert_eq!(prompt_script::prompts_asked(), 0);
            assert_eq!(fx.records(), before);
            fx.stop().await;
        });
    }

    #[test]
    #[serial]
    fn connect_to_a_session_you_blocked_is_refused_before_any_question_or_lookup() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-session-blocked");
        for tail in ["--session", "--user", ""] {
            let _script = prompt_script::install_picks(&[]);
            run_async(async {
                let mut fx = Connecting::start(&format!("connect-session-blocked{tail}")).await;
                let destination = fx.inviter.destination_hash.clone();
                let store = fx.started.runtime.trust();
                store
                    .deny_destination(
                        &*fx.ctx.app.mesh,
                        &destination,
                        None,
                        SystemTime::now(),
                        false,
                    )
                    .unwrap();
                let who = session_who(&fx.ctx, &store, &destination);
                let before = fx.records();
                let line = fx.invite_line(tail);

                let (out, result) = connect_line(&mut fx.ctx, &line).await;

                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!(
                        "You blocked this session ({who}). Unblock it with `.mesh access unblock session {}` first if you want to connect.",
                        short(&destination)
                    ),
                    "{tail}"
                );
                assert!(who.to_string().contains(short(&destination)), "{who}");
                assert!(out.is_empty(), "{tail}: {out}");
                assert_eq!(prompt_script::prompts_asked(), 0, "{tail}");
                assert_eq!(fx.records(), before, "{tail}");
                fx.stop().await;
            });
        }
    }

    #[test]
    #[serial]
    fn connect_with_a_scope_flag_trusts_without_asking_and_prints_the_reply_code() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-flags");
        for (flag, all_destinations) in [("--session", false), ("--user", true)] {
            let _script = prompt_script::install_picks(&[]);
            run_async(async {
                let mut fx = Connecting::start(&format!("connect{flag}")).await;
                let line = fx.invite_line(flag);

                let (out, result) = connect_line(&mut fx.ctx, &line).await;

                result.unwrap();
                assert_eq!(prompt_script::prompts_asked(), 0, "{flag}");
                assert_eq!(
                    fx.standing(),
                    IdentityStanding::Trusted { all_destinations },
                    "{flag}"
                );
                assert!(out.starts_with("Trusted "), "{flag}: {out}");
                assert_eq!(
                    out.contains("now and later - added."),
                    all_destinations,
                    "{flag}: {out}"
                );
                assert_eq!(printed_reply(&out), ReplyCode::new(fx.own_session(), TOKEN));
                assert!(
                    out.ends_with(&format!("{CONNECT_WAITING}\n")),
                    "{flag}: {out}"
                );
                fx.stop().await;
            });
        }
    }

    #[test]
    #[serial]
    fn connect_without_a_flag_asks_for_the_scope_and_esc_changes_nothing() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-pick");
        let _script = prompt_script::install_picks(&[
            PromptAnswer::Cancelled,
            PromptAnswer::Selected(CONNECT_EVERY_SESSION.to_string()),
        ]);
        run_async(async {
            let mut fx = Connecting::start("connect-pick").await;
            let line = fx.invite_line("");
            let before = fx.records();

            let (out, result) = connect_line(&mut fx.ctx, &line).await;
            result.unwrap();
            assert!(out.is_empty(), "{out}");
            assert_eq!(fx.records(), before);

            let (out, result) = connect_line(&mut fx.ctx, &line).await;
            result.unwrap();
            assert_eq!(
                fx.standing(),
                IdentityStanding::Trusted {
                    all_destinations: true
                }
            );
            assert_eq!(printed_reply(&out), ReplyCode::new(fx.own_session(), TOKEN));
            let requests = prompt_script::requests();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                requests[0].question,
                "Trust only the session that invited you, or every session of its user?"
            );
            assert_eq!(
                requests[0].options,
                [CONNECT_ONLY_SESSION, CONNECT_EVERY_SESSION]
            );
            let help = requests[0].help.clone().unwrap();
            assert!(
                help.contains("--session") && help.contains("--user"),
                "{help}"
            );
            fx.stop().await;
        });
    }

    #[test]
    #[serial]
    fn connect_without_a_flag_or_a_terminal_prints_the_usage_and_changes_nothing() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-quiet");
        let _script = prompt_script::install_non_interactive();
        run_async(async {
            let mut fx = Connecting::start("connect-quiet").await;
            let line = fx.invite_line("");
            let before = fx.records();

            let (out, result) = connect_line(&mut fx.ctx, &line).await;

            result.unwrap();
            assert_eq!(out, format!("{}\n", render_verb_help("", "connect")));
            assert_eq!(fx.records(), before);
            assert_eq!(fx.standing(), IdentityStanding::Unknown);
            fx.stop().await;
        });
    }

    #[test]
    #[serial]
    fn connect_refuses_an_invite_from_this_session_before_asking() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-own");
        let _script = prompt_script::install_picks(&[]);
        run_async(async {
            let mut fx = Connecting::start("connect-own").await;
            let own = fx.started.runtime.current_destination_hash();
            let line = format!("connect {}", InviteCode::new(fx.own_session(), TOKEN));
            let before = fx.records();

            let (out, result) = connect_line(&mut fx.ctx, &line).await;

            assert_eq!(result.unwrap_err().to_string(), own_session_refusal(&own));
            assert!(out.is_empty(), "{out}");
            assert_eq!(prompt_script::prompts_asked(), 0);
            assert_eq!(fx.records(), before);
            fx.stop().await;
        });
    }

    #[test]
    #[serial]
    fn connect_to_a_blocked_inviter_keeps_the_trust_refusal() {
        let _guard = TestConfigDirGuard::new("repl-mesh-connect-blocked");
        let _script = prompt_script::install_picks(&[]);
        run_async(async {
            let mut fx = Connecting::start("connect-blocked").await;
            let store = fx.started.runtime.trust();
            let mesh: &dyn LiveMesh = &*fx.ctx.app.mesh;
            store
                .block_identity(mesh, &fx.inviter.identity_hash, None, SystemTime::now())
                .unwrap();
            let direct = store
                .trust_destination(
                    mesh,
                    &fx.inviter.destination_hash,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap_err()
                .to_string();
            let before = fx.records();
            assert!(direct.contains("unblock user"), "{direct}");
            for flag in ["--session", "--user"] {
                let line = fx.invite_line(flag);

                let (out, result) = connect_line(&mut fx.ctx, &line).await;

                assert_eq!(result.unwrap_err().to_string(), direct, "{flag}");
                assert!(!out.contains("Your reply code"), "{flag}: {out}");
                assert_eq!(fx.records(), before, "{flag}");
                assert_eq!(fx.standing(), IdentityStanding::Blocked, "{flag}");
            }
            fx.stop().await;
        });
    }
}

/// The three reports a delivered knock can end with. A knock stored after the link
/// drew no reply says what a knock is for; a knock stored after the link never came up
/// keeps the plain store-and-forward line, since nothing about trust can be read from
/// a missing path.
#[test]
fn knock_report_tells_a_silent_peer_apart_from_an_unreachable_one() {
    let report =
        |outcome: &KnockOutcome| knock_report("Ida / abcd1234", outcome).render(CommandPrefix::Dot);
    let direct = KnockOutcome {
        via: KnockVia::Direct,
        fallback: None,
    };
    assert_eq!(
        report(&direct),
        "Asked Ida / abcd1234 to trust you directly; its user decides whether to trust you."
    );

    let unanswered = KnockOutcome {
        via: KnockVia::StoreAndForward,
        fallback: Some(KnockFallback::Unanswered),
    };
    assert_eq!(
        report(&unanswered),
        "Asked Ida / abcd1234 to trust you; no answer over the connection, so a mailbox server holds the request until the session fetches it. A request to be trusted is heard only by a session whose user already knows you (they trusted you, or another session of yours, before); for first contact, exchange session addresses and run `.mesh access trust session <who>` on both sides."
    );
    assert!(!report(&unanswered).contains("unreachable"));

    let unreachable = KnockOutcome {
        via: KnockVia::StoreAndForward,
        fallback: Some(KnockFallback::Unreachable),
    };
    assert_eq!(
        report(&unreachable),
        "Asked Ida / abcd1234 to trust you through a mailbox server, which holds the request until the session fetches it."
    );
}

#[test]
fn trust_argument_shapes_are_classified() {
    let hash = "ab".repeat(16);
    let trust_arg = |rest: &str| {
        let (reach, rest) = split_reach(rest);
        parse_mutation_args(rest, "access", "trust").and_then(|args| classify_trust(reach, args))
    };
    let untrust_arg = |rest: &str| {
        let (reach, rest) = split_reach(rest);
        parse_mutation_args(rest, "access", "revoke").and_then(|args| classify_untrust(reach, args))
    };

    let err = untrust_arg("--stale --yes").unwrap_err().to_string();
    assert!(err.contains("--confirm prune-<N>"), "{err}");
    let err = untrust_arg(&format!("--stale {hash}"))
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("Unexpected '{hash}'")), "{err}");
    let err = untrust_arg(&format!("user {hash} --stale"))
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("Unexpected '{hash}'")), "{err}");
    let err = trust_arg(&format!("session {hash} --dry-run"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--dry-run'"), "{err}");
    match trust_arg(&format!("user {hash} --yes")).unwrap() {
        Some(TrustArg::Identity { target, yes }) => {
            assert_eq!(target, hash);
            assert!(yes);
        }
        _ => panic!("`user` is the identity shape"),
    }
    assert!(matches!(
        trust_arg(&format!("session {hash}")).unwrap(),
        Some(TrustArg::Destination { target, yes: false }) if target == hash
    ));
    let err = trust_arg(&hash).unwrap_err().to_string();
    assert!(
        err.contains(&format!(".mesh access trust user {hash}"))
            && err.contains(&format!(".mesh access trust session {hash}")),
        "an address with no reach word is refused, naming both: {err}"
    );
    let err = trust_arg(&format!("user {hash} --label x"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--label'"), "{err}");
    assert!(matches!(
        untrust_arg("--stale --older-than 12h --confirm prune-2").unwrap(),
        Some(UntrustArg::Stale {
            older_than: Some(older_than),
            confirm: Some(confirm),
        }) if older_than == Duration::from_secs(12 * 3_600) && confirm == "prune-2"
    ));
    assert!(trust_arg("--yes").unwrap().is_none());
    assert!(trust_arg("user").unwrap().is_none());

    let err = untrust_arg(&format!("user {hash} --yes"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("--confirm revoke-"), "{err}");
    let err = untrust_arg(&format!("session {hash} --confirm x"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--confirm'"), "{err}");
    let err = untrust_arg(&format!("session {hash} --dry-run --yes"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--yes'"), "{err}");
    assert!(matches!(
        untrust_arg(&format!("session {hash} --yes")).unwrap(),
        Some(UntrustArg::Destination {
            target,
            yes: true,
            dry_run: false
        }) if target == hash
    ));
    assert!(matches!(
        untrust_arg(&format!("session {hash} --dry-run")).unwrap(),
        Some(UntrustArg::Destination {
            target,
            yes: false,
            dry_run: true
        }) if target == hash
    ));
    assert!(matches!(
        untrust_arg(&format!("user {hash} --confirm revoke-abababab")).unwrap(),
        Some(UntrustArg::Identity { target, confirm: Some(confirm) })
            if target == hash && confirm == "revoke-abababab"
    ));
}

fn walk_who() -> Who {
    Who {
        user: "80d38ac4".to_string(),
        session: "632c065c".to_string(),
    }
}

/// A nameless request reads `(no name, <age>)` with one pair of brackets; a named one
/// shows the name in their place.
#[test]
fn the_walk_question_names_a_nameless_session_with_one_pair_of_brackets() {
    let now = fixed_now();
    let nameless = knock(None, Some("hi"), "2026-09-21T14:15:12Z");
    assert_eq!(
        knock_question(&walk_who(), &nameless, 1, now),
        "Request to be trusted from 80d38ac4 / 632c065c (no name, 8s ago)"
    );
    let named = knock(Some("Bea"), Some("hi"), "2026-09-21T14:15:12Z");
    assert_eq!(
        knock_question(&walk_who(), &named, 2, now),
        "2 requests to be trusted from 80d38ac4 / 632c065c (Bea, newest 8s ago)"
    );
    let text = render_knocks(&Namer::default(), &[nameless], now, &[]).plain();
    assert!(text.contains("(no name)"), "{text}");
}

/// The walk's trust help says what `.mesh access trust session` says, including the
/// lifted block for a blocked session.
#[test]
fn the_walk_help_says_trusting_lifts_a_block_as_the_trust_verb_does() {
    let who = walk_who();
    let record = knock(None, Some("let me in"), "2026-09-21T14:15:12Z");
    let plain = trust_session_disclosure(&who, false);
    let lifting = trust_session_disclosure(&who, true);
    assert_eq!(
        plain,
        "This trusts 80d38ac4 / 632c065c: that session can message you, ask your envoy and fetch the files you share."
    );
    assert_eq!(lifting, format!("{plain} This also lifts the block on it."));

    let help = knock_help(&who, &record, true);
    assert!(help.contains(&lifting), "{help}");
    assert!(help.contains("Intro: \"let me in\""), "{help}");
    let help = knock_help(&who, &record, false);
    assert!(help.contains(&plain), "{help}");
    assert!(!help.contains("lifts the block"), "{help}");
    assert!(!help.to_lowercase().contains("knock"), "{help}");
}

/// The whole `.mesh access requests` text for two cached knocks and one identity's dropped knocks.
#[test]
fn knocks_table_snapshot() {
    let now = fixed_now();
    let records = vec![
        KnockRecord {
            identity_hash: "0c1d2e3f".repeat(4),
            destination_hash: "5e6f7a8b".repeat(4),
            ..knock(Some("bob"), Some("hello from bob"), "2026-09-21T14:11:20Z")
        },
        KnockRecord {
            identity_hash: "9a8b7c6d".repeat(4),
            destination_hash: "1e2f3a4b".repeat(4),
            ..knock(Some("carol"), None, "2026-09-21T14:03:20Z")
        },
    ];
    let dropped = vec![DroppedKnocks {
        identity_hash: "0c1d2e3f".repeat(4),
        count: 2,
        next_token_in: Duration::from_secs(6 * 60),
    }];
    assert_eq!(
        render_knocks(&Namer::default(), &records, now, &dropped).plain(),
        KNOCKS_SNAPSHOT
    );
}

#[test]
fn knock_listing_shows_label_identity_age_and_intro() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    assert!(
        render_knocks(&Namer::default(), &[], now, &[])
            .plain()
            .starts_with("No requests to be trusted")
    );
    let records = vec![
        knock(Some("Bea"), Some("hello there"), "2026-09-21T14:13:20Z"),
        knock(None, None, "not a time"),
    ];
    let text = render_knocks(&Namer::default(), &records, now, &[]).plain();
    assert_eq!(
        table_header(&text),
        ["who", "name", "age", "intro", "user", "session"],
        "{text}"
    );
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 2, "{text}");
    assert_eq!(rows[0][0], "efefefef / 12121212", "{text}");
    assert_eq!(rows[0][1], "Bea", "{text}");
    assert_eq!(rows[0][2], "2m ago", "{text}");
    assert_eq!(rows[0][3], "hello there", "{text}");
    assert_eq!(rows[0][4], "ef".repeat(4), "{text}");
    assert_eq!(rows[0][5], "12".repeat(4), "{text}");
    assert_eq!(rows[1][1], "(no name)", "{text}");
    assert_eq!(rows[1][2], "unknown", "{text}");
    assert_eq!(rows[1][3], "(no intro)", "{text}");
    assert_eq!(
        table_footer(&text),
        [
            "2 requests. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one."
        ],
        "{text}"
    );
}

/// The drop lines follow the footer, one per identity, with the window taken from the
/// refill interval and the wait rounded up to whole minutes; a token already back
/// says so instead of naming a wait. A count at the gate's cap reads `N+`. An identity
/// with a cached knock is served by trusting its newest one; the line names that
/// destination in full, and says when none of its knocks is on file.
#[test]
fn knock_listing_appends_the_rate_limit_drops_per_identity() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    let newest = knock(Some("Bea"), Some("hello there"), "2026-09-21T14:13:20Z");
    let mut older = knock(Some("Bea"), None, "2026-09-21T14:03:20Z");
    older.destination_hash = "34".repeat(16);
    let records = vec![newest, older];
    let dropped = vec![
        DroppedKnocks {
            identity_hash: "ab".repeat(16),
            count: 2,
            next_token_in: Duration::from_secs(6 * 60),
        },
        DroppedKnocks {
            identity_hash: "cd".repeat(16),
            count: 1,
            next_token_in: Duration::from_secs(5 * 60 + 1),
        },
        DroppedKnocks {
            identity_hash: "ef".repeat(16),
            count: KNOCK_DROPS_REMEMBERED,
            next_token_in: Duration::ZERO,
        },
    ];
    let text = render_knocks(&Namer::default(), &records, now, &dropped).plain();
    assert_eq!(table_rows(&text).len(), 2, "{text}");
    let footer = table_footer(&text);
    assert_eq!(footer.len(), 4, "{text}");
    assert_eq!(
        footer[0],
        "2 requests. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one.",
        "{text}"
    );
    assert_eq!(
        footer[1],
        "2 request(s) from abababab dropped in the last 10 min (rate limit; next accepted in 6m); none of their requests is on file"
    );
    assert_eq!(
        footer[2],
        "1 request(s) from cdcdcdcd dropped in the last 10 min (rate limit; next accepted in 6m); none of their requests is on file",
        "a second over five minutes rounds up"
    );
    assert_eq!(
        footer[3],
        format!(
            "{KNOCK_DROPS_REMEMBERED}+ request(s) from efefefef dropped in the last 10 min (rate limit; the next one is accepted now); their earlier requests are listed above, .mesh access trust session {} on one of them trusts it",
            "12".repeat(16)
        )
    );
}

/// An identity whose every knock was dropped has nothing in the cache, so the empty
/// sentence still opens the output and its drop line follows.
#[test]
fn knock_listing_shows_drops_under_the_empty_cache_sentence() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    let dropped = vec![DroppedKnocks {
        identity_hash: "ab".repeat(16),
        count: 2,
        next_token_in: Duration::from_secs(30),
    }];
    assert_eq!(
        render_knocks(&Namer::default(), &[], now, &dropped).plain(),
        "No requests to be trusted. A session that asks you to trust it appears here.\n2 request(s) from abababab dropped in the last 10 min (rate limit; next accepted in 1m); none of their requests is on file"
    );
}
