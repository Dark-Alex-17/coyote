use super::*;
use crate::config::AppState;
use crate::testing::TestConfigDirGuard;
use serial_test::serial;

fn current_token(path: &Path) -> String {
    format!(
        "rotate-{}",
        short(&fingerprint(&identity::current_identity(path).unwrap()))
    )
}

#[tokio::test]
#[serial]
async fn the_rotate_core_refuses_a_wrong_or_stale_token_and_a_plain_yes_and_keeps_the_key() {
    let guard = TestConfigDirGuard::new("rotate-core-tokens");
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let path = identity::identity_path();
    assert!(path.starts_with(&guard.path));
    identity::load_or_mint_identity(&path).unwrap();
    let first = fs::read(&path).unwrap();
    let first_token = current_token(&path);

    for consent in [Consent::Token("rotate-nope".to_string()), Consent::Yes] {
        assert!(rotate_identity_core(&cx, consent).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), first);
    }

    rotate_identity_core(&cx, Consent::Token(first_token.clone()))
        .await
        .unwrap();
    let second = fs::read(&path).unwrap();
    assert_ne!(second, first);
    let second_token = current_token(&path);
    assert_ne!(second_token, first_token);

    let Err(err) = rotate_identity_core(&cx, Consent::Token(first_token.clone())).await else {
        panic!("the token of the key rotated away was accepted");
    };
    let err = err.to_string();
    assert!(err.contains(&first_token), "{err}");
    assert!(err.contains(&second_token), "{err}");
    assert_eq!(fs::read(&path).unwrap(), second);
}
