use super::*;
use crate::mesh::test_support::{StartedRuntime, derived_sighting, started_runtime};
use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, WorkGrant};
use crate::testing::TestConfigDirGuard;
use serial_test::serial;
use std::time::Duration;

/// A running node installed in an app state, which is all a core reads.
struct Node {
    started: StartedRuntime,
    app: Arc<AppState>,
}

impl Node {
    async fn start(tag: &str) -> Self {
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        Self { started, app }
    }

    fn store(&self) -> Arc<TrustStore> {
        self.started.runtime.trust()
    }

    /// Hears a session of a fresh user, last seen `at`, and trusts that session as of
    /// `at`; returns its (destination, identity).
    fn trusted_session(&self, aspect: &str, at: SystemTime) -> (String, String) {
        let sighting = derived_sighting(aspect, Some(aspect));
        let heard = (
            sighting.destination_hash.clone(),
            sighting.identity_hash.clone(),
        );
        self.started.runtime.peers().observe(sighting, at);
        self.store()
            .trust_destination(
                self.app.mesh.as_ref(),
                &heard.0,
                TrustOptions::default(),
                at,
            )
            .unwrap();
        heard
    }

    fn trust_file(&self) -> Vec<u8> {
        std::fs::read(self.store().path()).unwrap()
    }

    fn trusted_hashes(&self) -> Vec<String> {
        self.store()
            .records()
            .into_iter()
            .map(|record| record.hash)
            .collect()
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn typed_token(confirm: Confirm) -> String {
    match confirm {
        Confirm::Typed { token, .. } => token,
        _ => panic!("a token-consented verb confirms with a typed token"),
    }
}

/// The forget token is the consent and is checked against the store as the core reads
/// it: another user's token, a plain yes, and the right token replayed once the user is
/// already forgotten are each refused without touching the trust file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn forget_core_refuses_a_wrong_or_stale_token_and_changes_nothing() {
    let _guard = TestConfigDirGuard::new("access-core-forget");
    let node = Node::start("access-core-forget").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let now = SystemTime::now();
    let (_, ann) = node.trusted_session("access-core-ann", now);
    let (_, bo) = node.trusted_session("access-core-bo", now);
    let store = node.store();
    let ann_token = typed_token(forget_confirm(&node.app, &store, &ann, None).unwrap());
    let bo_token = typed_token(forget_confirm(&node.app, &store, &bo, None).unwrap());
    let before = node.trust_file();

    let Err(err) = forget_core(&cx, &ann, Consent::Token(bo_token)).await else {
        panic!("another user's token forgot Ann");
    };
    assert!(err.to_string().contains(&ann_token), "{err}");
    assert!(
        forget_core(&cx, &ann, Consent::Token("forget-".to_string()))
            .await
            .is_err()
    );
    assert!(forget_core(&cx, &ann, Consent::Yes).await.is_err());
    assert_eq!(node.trust_file(), before);

    forget_core(&cx, &ann, Consent::Token(ann_token.clone()))
        .await
        .unwrap();
    let after = node.trust_file();
    assert_ne!(after, before);
    assert!(
        forget_core(&cx, &ann, Consent::Token(ann_token))
            .await
            .is_err()
    );
    assert_eq!(node.trust_file(), after);

    node.stop().await;
}

/// A work grant left behind by a hand edit that took the user's records is still theirs
/// to forget: the dry run names it rather than calling them a stranger already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn forget_core_takes_a_work_grant_that_is_all_the_list_holds_of_the_user() {
    let _guard = TestConfigDirGuard::new("access-core-forget-work");
    let node = Node::start("access-core-forget-work").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let now = SystemTime::now();
    let (destination, ann) = node.trusted_session("access-core-ann", now);
    let store = node.store();
    store
        .set_work_grant(
            &ann,
            WorkGrant::new(
                ProfileScope::All,
                BudgetOverrides::default(),
                None,
                None,
                now,
            ),
        )
        .unwrap();
    let mut yaml: serde_yaml::Value = serde_yaml::from_slice(&node.trust_file()).unwrap();
    for (section, hash) in [("identities", &ann), ("destinations", &destination)] {
        yaml[section]
            .as_mapping_mut()
            .unwrap()
            .remove(hash.as_str());
    }
    std::fs::write(store.path(), serde_yaml::to_string(&yaml).unwrap()).unwrap();
    // An mtime in the past lets the store read the edit at once.
    std::fs::OpenOptions::new()
        .write(true)
        .open(store.path())
        .unwrap()
        .set_modified(now - Duration::from_secs(10))
        .unwrap();
    assert!(!node.trusted_hashes().contains(&destination));
    assert!(store.work_grant(&ann).is_some());

    let Confirm::Typed { token, text } = forget_confirm(&node.app, &store, &ann, None).unwrap()
    else {
        panic!("a token-consented verb confirms with a typed token");
    };
    assert!(text.plain().contains("their work grant"), "{text}");
    let outcome = forget_core(&cx, &ann, Consent::Token(token)).await.unwrap();

    assert!(
        outcome.text.plain().contains("their work grant"),
        "{}",
        outcome.text
    );
    assert_eq!(store.work_grant(&ann), None);

    node.stop().await;
}

/// The revoke token is checked the same way: another user's token and a plain yes are
/// refused, and the right token replayed after the revocation finds nothing to revoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn untrust_user_core_refuses_a_wrong_or_stale_token_and_changes_nothing() {
    let _guard = TestConfigDirGuard::new("access-core-revoke");
    let node = Node::start("access-core-revoke").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let now = SystemTime::now();
    let (ann_session, ann) = node.trusted_session("access-core-ann", now);
    let (_, bo) = node.trusted_session("access-core-bo", now);
    let store = node.store();
    let ann_token = typed_token(untrust_user_confirm(&node.app, &store, &ann, None).unwrap());
    let bo_token = typed_token(untrust_user_confirm(&node.app, &store, &bo, None).unwrap());
    let before = node.trust_file();

    let Err(err) = untrust_user_core(&cx, &ann, Consent::Token(bo_token)).await else {
        panic!("another user's token revoked Ann");
    };
    assert!(err.to_string().contains(&ann_token), "{err}");
    assert!(untrust_user_core(&cx, &ann, Consent::Yes).await.is_err());
    assert_eq!(node.trust_file(), before);

    untrust_user_core(&cx, &ann, Consent::Token(ann_token.clone()))
        .await
        .unwrap();
    assert!(!node.trusted_hashes().contains(&ann_session));
    let after = node.trust_file();
    assert!(
        untrust_user_core(&cx, &ann, Consent::Token(ann_token))
            .await
            .is_err()
    );
    assert_eq!(node.trust_file(), after);

    node.stop().await;
}

/// The prune token names a count, and the core counts the stale list again: a token from
/// a dry run the list has since outgrown, a token of another verb and a plain yes are
/// refused with the trust file untouched, while a fresh dry run's token prunes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn prune_core_refuses_a_stale_or_wrong_token_and_changes_nothing() {
    let _guard = TestConfigDirGuard::new("access-core-prune");
    let node = Node::start("access-core-prune").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let long_ago = SystemTime::now() - Duration::from_secs(40 * 86_400);
    let (old, _) = node.trusted_session("access-core-old", long_ago);
    let store = node.store();
    let Confirmation::Needed(dry_run) = prune_confirm(&node.app, &store, None).unwrap() else {
        panic!("one trusted session is stale");
    };
    let stale_token = typed_token(dry_run);
    let (older, _) = node.trusted_session("access-core-older", long_ago);
    let before = node.trust_file();

    assert!(
        prune_core(&cx, None, Consent::Token(stale_token))
            .await
            .is_err()
    );
    assert!(
        prune_core(&cx, None, Consent::Token("forget-0".to_string()))
            .await
            .is_err()
    );
    assert!(prune_core(&cx, None, Consent::Yes).await.is_err());
    assert_eq!(node.trust_file(), before);
    assert!(node.trusted_hashes().contains(&old));
    assert!(node.trusted_hashes().contains(&older));

    let Confirmation::Needed(dry_run) = prune_confirm(&node.app, &store, None).unwrap() else {
        panic!("two trusted sessions are stale");
    };
    prune_core(&cx, None, Consent::Token(typed_token(dry_run)))
        .await
        .unwrap();
    let hashes = node.trusted_hashes();
    assert!(!hashes.contains(&old), "{hashes:?}");
    assert!(!hashes.contains(&older), "{hashes:?}");

    node.stop().await;
}

/// A request to a heard session the user declines at the confirmation ends with no
/// outcome: the knock is never sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn ask_core_sends_nothing_when_the_user_declines() {
    let _guard = TestConfigDirGuard::new("access-core-ask");
    let node = Node::start("access-core-ask").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let sighting = derived_sighting("access-core-ask-ann", Some("access-core-ask-ann"));
    let destination = sighting.destination_hash.clone();
    node.started
        .runtime
        .peers()
        .observe(sighting, SystemTime::now());
    let mut asked = Vec::new();

    let outcome = ask_core(&cx, destination, "hello from the tests", |ask| {
        asked.push(ask.question);
        Ok(None)
    })
    .await
    .unwrap();

    assert!(outcome.is_none());
    assert_eq!(asked.len(), 1, "{asked:?}");

    node.stop().await;
}
