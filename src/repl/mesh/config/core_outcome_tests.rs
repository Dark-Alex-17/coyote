use super::*;
use crate::config::{AppState, WorkingMode};
use crate::testing::TestConfigDirGuard;
use serial_test::serial;

#[tokio::test]
async fn the_objective_core_sets_the_override_and_clears_it() {
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let outcome = status_objective_core(&cx, Some("ship the parser"), Consent::Yes)
        .await
        .unwrap();
    assert_eq!(
        app.mesh.objective_override().as_deref().map(String::as_str),
        Some("ship the parser")
    );
    assert_eq!(
        outcome.text.plain(),
        format!("{OBJECTIVE_SET_LEAD}ship the parser{OBJECTIVE_SET_TAIL}")
    );
    assert!(outcome.warnings.is_empty());

    let outcome = status_objective_core(&cx, None, Consent::Yes)
        .await
        .unwrap();
    assert_eq!(app.mesh.objective_override(), None);
    assert_eq!(
        outcome.text.plain(),
        "Objective override cleared; the card shows the session's own objective."
    );
    assert!(outcome.warnings.is_empty());
}

#[tokio::test]
async fn config_show_with_the_node_off_says_so_and_returns_the_settings_table() {
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let (captured, outcome) = capture_core(show_config_core(&cx, Consent::Yes)).await;

    assert_eq!(captured.lines().collect::<Vec<_>>(), [NODE_OFF_LINE]);
    let text = outcome.unwrap().text.plain();
    for (name, _) in mesh_settings_rows(&app.config.mesh) {
        assert!(text.contains(&name), "{name} is missing: {text}");
    }
    assert!(!text.contains(USER_HASH_KEY), "{text}");
    assert!(!text.contains(SESSION_HASH_KEY), "{text}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn config_show_with_a_node_returns_the_node_rows_and_prints_nothing() {
    let _guard = TestConfigDirGuard::new("core-config-show-node");
    let started = crate::mesh::test_support::started_runtime("core-config-show-node").await;
    let app = AppState::test_default();
    app.mesh.install(started.runtime.clone()).unwrap();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };

    let (captured, outcome) = capture_core(show_config_core(&cx, Consent::Yes)).await;

    assert_eq!(captured, "");
    let text = outcome.unwrap().text.plain();
    for key in [
        USER_HASH_KEY,
        SESSION_HASH_KEY,
        SESSION_ID_KEY,
        RNSD_KEY,
        JOINED_KEY,
        LAST_ANNOUNCE_KEY,
        ENVOY_MEMORY_KEY,
    ] {
        assert!(text.contains(key), "{key} is missing: {text}");
    }
    assert!(
        text.contains(&started.runtime.current_destination_hash()),
        "{text}"
    );
    assert!(!text.contains(NODE_OFF_LINE), "{text}");

    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[tokio::test]
async fn mesh_off_with_no_node_says_already_off_and_turns_the_session_off() {
    let app = AppState::test_with(|config| config.mesh.enabled = true);
    let mut ctx = RequestContext::new(app, WorkingMode::Repl);

    let outcome = turn_off_core(&mut ctx, Consent::Yes).await.unwrap();

    assert_eq!(
        outcome.text.plain(),
        turn_off_line(true, ctx.mesh_enabled_in_config)
    );
    assert!(!ctx.app.config.mesh.enabled);
    assert!(outcome.warnings.is_empty());
}

#[tokio::test]
#[serial]
async fn a_trust_list_the_rotation_cannot_update_is_a_warning_beside_the_rotation() {
    let _guard = TestConfigDirGuard::new("rotate-core-trust-failure");
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let path = identity::identity_path();
    identity::load_or_mint_identity(&path).unwrap();
    let old = fingerprint(&identity::current_identity(&path).unwrap());
    let trust_path = trust_file_path(&MeshPaths::from_env().config_dir);
    // A directory where the trust list belongs cannot be read as one.
    fs::create_dir_all(&trust_path).unwrap();

    let (captured, outcome) = capture_core(rotate_identity_core(
        &cx,
        Consent::Token(format!("rotate-{}", short(&old))),
    ))
    .await;

    assert_eq!(captured, "", "the core prints nothing itself");
    let outcome = outcome.unwrap();
    let new = fingerprint(&identity::current_identity(&path).unwrap());
    assert_ne!(new, old);
    let text = outcome.text.plain();
    assert!(text.starts_with("Rotated your user ID: "), "{text}");
    assert!(text.contains(&format!(" -> {new}.")), "{text}");
    let [warning] = outcome.warnings.as_slice() else {
        panic!("expected one warning: {:?}", outcome.warnings);
    };
    let warning = warning.plain();
    assert!(
        warning.starts_with(&format!(
            "Your trust list at {trust_path} was not updated for the new user ID ("
        )),
        "{warning}"
    );
    assert!(
        warning.contains(&format!(
            "then run .mesh on, then .mesh access trust user {new};"
        )),
        "{warning}"
    );
}
