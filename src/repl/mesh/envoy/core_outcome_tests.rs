use super::*;
use crate::config::WorkingMode;
use crate::config::mesh_config::EnvoyMemoryConfig;
use crate::mesh::envoy_sessions::{EnvoyRole, EnvoyTurn, TEST_DESTINATION};
use crate::testing::TestConfigDirGuard;
use serial_test::serial;
use std::time::SystemTime;

const IDENTITY: &str = "0123456789abcdef0123456789abcdef";

fn assert_send<T: Send>(_: &T) {}

#[tokio::test]
async fn the_brief_mode_core_future_is_send_and_sets_the_mode_for_the_session() {
    let mut ctx = RequestContext::new(AppState::test_with(|_| {}), WorkingMode::Repl);

    let future = brief_mode_core(&mut ctx, MeshBrief::Manual, Consent::Yes);
    assert_send(&future);
    let outcome = future.await.unwrap();

    assert_eq!(ctx.app.config.mesh.brief, MeshBrief::Manual);
    assert_eq!(outcome.text.plain(), BRIEF_MODE_MANUAL_LINE);
    assert!(outcome.warnings.is_empty());
}

#[tokio::test]
async fn the_note_core_sets_the_note_by_mode_and_clears_it() {
    for (mode, line) in [
        (MeshBrief::Auto, NOTE_SET_LINE),
        (MeshBrief::Manual, NOTE_SET_LINE),
        (MeshBrief::Off, NOTE_HELD_LINE),
    ] {
        let app = AppState::test_with(|config| config.mesh.brief = mode);
        let abort = crate::utils::create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let outcome = brief_note_core(&cx, Some("back at 3"), Consent::Yes)
            .await
            .unwrap();
        assert_eq!(
            app.mesh.user_brief().as_deref().map(String::as_str),
            Some("back at 3"),
            "{mode}"
        );
        assert_eq!(outcome.text.plain(), line, "{mode}");

        let outcome = brief_note_core(&cx, None, Consent::Yes).await.unwrap();
        assert_eq!(app.mesh.user_brief(), None, "{mode}");
        assert_eq!(outcome.text.plain(), NOTE_CLEARED_LINE, "{mode}");
    }
}

#[tokio::test]
#[serial]
async fn the_forget_core_reports_the_forgotten_conversation_and_leaves_the_store_empty() {
    let _guard = TestConfigDirGuard::new("envoy-core-forget");
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let cache_dir = memory_cache_dir(&app);
    let enabled = EnvoyMemoryConfig {
        enabled: true,
        ..Default::default()
    };
    EnvoySessions::open(&cache_dir, "inst-a", &enabled)
        .unwrap()
        .save(
            IDENTITY,
            TEST_DESTINATION,
            "a-first",
            vec![EnvoyTurn {
                role: EnvoyRole::User,
                text: "where were we?".into(),
            }],
            SystemTime::now(),
        )
        .unwrap();
    let scope = ForgetScope::Identity(IDENTITY.to_string());
    let reach = ForgetReach::read(&cx, &scope).unwrap();
    assert_eq!(reach.nothing_text(&scope), None);

    let outcome = memory_forget_core(&cx, &scope, &reach, Consent::Yes)
        .await
        .unwrap();

    assert_eq!(
        outcome.text.plain(),
        format!(
            "Forgot 1 remembered conversation of user {}.",
            short(IDENTITY)
        )
    );
    assert!(outcome.warnings.is_empty());
    assert!(
        EnvoySessions::remembered_everywhere(&cache_dir, &app.config.mesh.envoy_memory)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[serial]
async fn with_nothing_remembered_the_forget_core_says_so() {
    let _guard = TestConfigDirGuard::new("envoy-core-forget-nothing");
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let all = ForgetScope::All;
    let reach = ForgetReach::read(&cx, &all).unwrap();
    let outcome = memory_forget_core(&cx, &all, &reach, Consent::Yes)
        .await
        .unwrap();
    assert_eq!(outcome.text.plain(), "The envoy remembers nothing.");
    assert!(outcome.warnings.is_empty());

    let identity = ForgetScope::Identity(IDENTITY.to_string());
    let reach = ForgetReach::read(&cx, &identity).unwrap();
    let outcome = memory_forget_core(&cx, &identity, &reach, Consent::Yes)
        .await
        .unwrap();
    assert_eq!(
        outcome.text.plain(),
        format!("The envoy remembers nothing of user {}.", short(IDENTITY))
    );
}
