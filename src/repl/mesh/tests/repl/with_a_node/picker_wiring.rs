use super::*;

fn picked(choice: &str) -> PromptAnswer {
    PromptAnswer::Selected(choice.to_string())
}

fn usage(group: &str, verb: &str) -> String {
    NoticeText::from(render_verb_help(group, verb)).render(live_prefix())
}

/// The label the session pickers give `destination`, seen ten minutes ago.
fn session_label(runtime: &MeshRuntime, destination: &str) -> String {
    format!(
        "{} ({}), seen 10m ago",
        runtime.who_at(destination),
        short(destination)
    )
}

fn user_label(runtime: &MeshRuntime, identity: &str) -> String {
    format!(
        "{} ({})",
        runtime.namer().user(Some(identity)),
        short(identity)
    )
}

fn ten_minutes_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(600)
}

/// With no terminal, a verb typed without its target prints the usage it always did
/// and asks nothing, even with sessions and users on offer.
#[test]
#[serial]
fn a_bare_verb_without_a_terminal_prints_the_usage_and_asks_nothing() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-no-terminal");
    let _capture = capture::install();
    let _script = prompt_script::install_non_interactive();
    run_async(async {
        let started = started_runtime("repl-mesh-picker-no-terminal").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        heard_peer(&started.runtime, "Kip", ten_minutes_ago());

        for (line, group, verb) in [
            ("access ask", "access", "ask"),
            ("access trust", "access", "trust"),
            ("access trust --yes", "access", "trust"),
            ("access trust session", "access", "trust"),
            ("access revoke", "access", "revoke"),
            ("access block", "access", "block"),
            ("access unblock", "access", "unblock"),
            ("access forget", "access", "forget"),
            ("people info", "people", "info"),
        ] {
            let out = out_of(&mut ctx, &format!(".mesh {line}")).await.unwrap();
            assert_eq!(out, usage(group, verb), "{line}");
        }
        assert_eq!(prompt_script::prompts_asked(), 0);

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}

/// A bare `.mesh access trust` asks whom, then which session, then the confirmation
/// the typed form asks; `--yes` on the line is kept and skips the confirmation.
#[test]
#[serial]
fn a_bare_trust_asks_the_reach_then_the_session_then_confirms() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-trust");
    let _capture = capture::install();
    run_async(async {
        let started = started_runtime("repl-mesh-picker-trust").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let runtime = started.runtime.clone();
        let (first, first_identity) = heard_peer(&runtime, "Kip", ten_minutes_ago());
        let label = session_label(&runtime, &first);

        {
            let _script = prompt_script::install_picks_and_answers(
                &[picked("One session"), picked(&label)],
                &[true],
            );
            let out = out_of(&mut ctx, ".mesh access trust").await.unwrap();

            assert!(out.contains("Trusted "), "{out}");
            assert_eq!(prompt_script::prompts_asked(), 3);
            let requests = prompt_script::requests();
            assert_eq!(requests[0].question, "Trust whom?");
            assert_eq!(
                requests[0].options,
                ["One session", "A user and every session of theirs"]
            );
            assert_eq!(requests[1].question, "Trust which session?");
            assert_eq!(requests[1].options, std::slice::from_ref(&label));
            assert_eq!(
                requests[2].question,
                format!("Trust {}?", runtime.who_at(&first))
            );
            assert_eq!(
                runtime.trust().authorize(&first_identity, &first).decision,
                Decision::Allow
            );
        }

        let (second, second_identity) = heard_peer(&runtime, "Lou", ten_minutes_ago());
        let label = session_label(&runtime, &second);
        let _script = prompt_script::install_picks(&[picked("One session"), picked(&label)]);
        let out = out_of(&mut ctx, ".mesh access trust --yes").await.unwrap();

        assert!(out.contains("Trusted "), "{out}");
        assert_eq!(prompt_script::prompts_asked(), 2);
        assert_eq!(
            prompt_script::requests()[1].options,
            [label],
            "the session trusted already is not offered again"
        );
        assert_eq!(
            runtime
                .trust()
                .authorize(&second_identity, &second)
                .decision,
            Decision::Allow
        );

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}

/// With the reach typed the reach step is skipped; Esc on either picker, or no at the
/// confirmation, leaves the trust list as it was.
#[test]
#[serial]
fn esc_or_no_on_a_picked_block_changes_nothing() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-block-esc");
    let _capture = capture::install();
    run_async(async {
        let started = started_runtime("repl-mesh-picker-block-esc").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let runtime = started.runtime.clone();
        let (destination, _) = heard_peer(&runtime, "Kip", ten_minutes_ago());
        let label = session_label(&runtime, &destination);

        {
            let _script = prompt_script::install_picks(&[PromptAnswer::Cancelled]);
            let out = out_of(&mut ctx, ".mesh access block").await.unwrap();
            assert_eq!(out, "");
            assert_eq!(prompt_script::prompts_asked(), 1);
            assert_eq!(prompt_script::requests()[0].question, "Block whom?");
        }
        {
            let _script = prompt_script::install_picks(&[PromptAnswer::Cancelled]);
            let out = out_of(&mut ctx, ".mesh access block session")
                .await
                .unwrap();
            assert_eq!(out, "");
            assert_eq!(prompt_script::prompts_asked(), 1);
            assert_eq!(
                prompt_script::requests()[0].question,
                "Block which session?"
            );
        }
        let _script = prompt_script::install_picks_and_answers(&[picked(&label)], &[false]);
        out_of(&mut ctx, ".mesh access block session")
            .await
            .unwrap();
        assert_eq!(prompt_script::prompts_asked(), 2);
        assert!(records_of_others(&runtime).is_empty());

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}

/// A picker with nothing to offer is never opened: the usage is printed as before.
#[test]
#[serial]
fn nothing_to_offer_prints_the_usage_and_asks_nothing() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-empty");
    let _capture = capture::install();
    let _script = prompt_script::install_picks(&[]);
    run_async(async {
        let started = started_runtime("repl-mesh-picker-empty").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        heard_peer(&started.runtime, "Kip", ten_minutes_ago());

        for (line, verb) in [
            ("access unblock", "unblock"),
            ("access unblock session", "unblock"),
            ("access unblock user", "unblock"),
            ("access revoke session", "revoke"),
            ("access revoke user", "revoke"),
        ] {
            let out = out_of(&mut ctx, &format!(".mesh {line}")).await.unwrap();
            assert_eq!(out, usage("access", verb), "{line}");
        }
        assert_eq!(prompt_script::prompts_asked(), 0);

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}

/// `.mesh access forget` acts on users only, so it goes straight to the user picker and
/// then prints the dry run the typed form prints.
#[test]
#[serial]
fn a_bare_forget_skips_the_reach_step() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-forget");
    let _capture = capture::install();
    run_async(async {
        let started = started_runtime("repl-mesh-picker-forget").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let runtime = started.runtime.clone();
        let (_, identity) = heard_peer(&runtime, "Kip", ten_minutes_ago());
        let label = user_label(&runtime, &identity);
        let _script = prompt_script::install_picks(&[picked(&label)]);

        let out = out_of(&mut ctx, ".mesh access forget").await.unwrap();

        assert!(
            out.contains(&format!("--confirm forget-{}", short(&identity))),
            "{out}"
        );
        assert_eq!(prompt_script::prompts_asked(), 1);
        let requests = prompt_script::requests();
        assert_eq!(requests[0].question, "Forget which user?");
        assert_eq!(requests[0].options, [label]);

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}

/// `.mesh access ask` picks a seen session, then asks the confirmation it always asks;
/// `.mesh people info` offers sessions and users alike and shows the one picked.
#[test]
#[serial]
fn a_bare_ask_and_a_bare_info_pick_their_target() {
    let _guard = TestConfigDirGuard::new("repl-mesh-picker-ask-info");
    let _capture = capture::install();
    run_async(async {
        let started = started_runtime("repl-mesh-picker-ask-info").await;
        let mut ctx = test_ctx(CtxMode::Tools, MeshConfig::default());
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let runtime = started.runtime.clone();
        let (destination, identity) = heard_peer(&runtime, "Kip", ten_minutes_ago());
        let session = session_label(&runtime, &destination);
        let user = user_label(&runtime, &identity);

        {
            let _script = prompt_script::install_picks_and_answers(&[picked(&session)], &[false]);
            let out = out_of(&mut ctx, ".mesh access ask").await.unwrap();
            assert!(out.contains("Nothing was sent."), "{out}");
            assert_eq!(prompt_script::prompts_asked(), 2);
            let requests = prompt_script::requests();
            assert_eq!(requests[0].question, "Ask which session to trust you?");
            assert_eq!(requests[0].options, std::slice::from_ref(&session));
            assert_eq!(requests[1].question, "Ask to be trusted?");
        }

        let _script = prompt_script::install_picks(&[picked(&user)]);
        let out = out_of(&mut ctx, ".mesh people info").await.unwrap();

        assert!(out.contains(&format!("user ID: {identity}")), "{out}");
        assert_eq!(prompt_script::prompts_asked(), 1);
        let requests = prompt_script::requests();
        assert_eq!(requests[0].question, "Show which session or user?");
        assert_eq!(requests[0].options, [session, user]);

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    });
}
