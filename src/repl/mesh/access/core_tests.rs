use super::*;
use crate::mesh::message::unanswered_path_request;
use crate::mesh::test_support::{PeerSighting, StartedRuntime, derived_sighting, started_runtime};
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

const CONNECT_TOKEN: [u8; 10] = [0x5a; 10];

fn invite_for(destination: &str) -> String {
    let address = decode_hex(destination).unwrap().try_into().unwrap();
    InviteCode::new(address, CONNECT_TOKEN).to_string()
}

fn own_session(node: &Node) -> [u8; 16] {
    decode_hex(&node.started.runtime.current_destination_hash())
        .unwrap()
        .try_into()
        .unwrap()
}

/// A connect to a heard session returns the trust line and the reply code apart, and
/// the text `.mesh connect` prints joins them with the lines on waiting for the inviter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn connect_core_returns_the_trust_line_and_the_reply_code_typed() {
    let _guard = TestConfigDirGuard::new("access-core-connect");
    let node = Node::start("access-core-connect").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    for (aspect, scope) in [
        ("access-core-connect-ann", InviteScope::Session),
        ("access-core-connect-bo", InviteScope::User),
    ] {
        let sighting = derived_sighting(aspect, Some(aspect));
        let destination = sighting.destination_hash.clone();
        node.started
            .runtime
            .peers()
            .observe(sighting, SystemTime::now());
        let pending = connect_confirm(&node.app, &invite_for(&destination)).unwrap();

        let connected = connect_core(&cx, pending, scope, Consent::Yes)
            .await
            .unwrap()
            .expect("a heard session needs no wait");

        assert_eq!(
            connected.reply,
            ReplyCode::new(own_session(&node), CONNECT_TOKEN)
        );
        let [trust_line] = connected.trust_lines.as_slice() else {
            panic!("one trust line: {:?}", connected.trust_lines);
        };
        assert!(trust_line.starts_with("Trusted "), "{trust_line}");
        assert_eq!(
            trust_line.contains("every session of"),
            scope == InviteScope::User,
            "{trust_line}"
        );
        assert_eq!(
            connected.text(),
            format!(
                "{trust_line}\nYour reply code: {}\nSend this reply code back to whoever invited you, for them to enter with `.mesh invite accept <reply-code>`. You are waiting for them to accept: until they enter it, their session does not answer yours.\nLost the reply code? Run `.mesh connect` with the same invite code again to see it.",
                connected.reply
            )
        );
        assert_eq!(connected.recorded_error, None);
        assert_eq!(connected.warning(), None);
    }

    node.stop().await;
}

#[test]
fn a_connect_whose_reply_code_was_not_noted_warns_on_its_own() {
    let connected = Connected {
        trust_lines: Vec::new(),
        reply: ReplyCode::new([7; 16], CONNECT_TOKEN),
        recorded_error: Some("disk full".to_string()),
    };
    assert_eq!(
        connected.warning().as_deref(),
        Some(
            "Your reply code could not be noted as waiting for them to accept, so `.mesh people list` will not show it: disk full."
        )
    );
}

/// Your own invite code, a session you blocked and, at user scope, a session seen without
/// what proves its user ID are each refused with the text `.mesh connect` prints, and
/// nothing is trusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn connect_refusals_come_back_as_their_text_and_trust_nothing() {
    let _guard = TestConfigDirGuard::new("access-core-connect-refused");
    let node = Node::start("access-core-connect-refused").await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let own = node.started.runtime.current_destination_hash();
    let Err(err) = connect_confirm(&node.app, &invite_for(&own)) else {
        panic!("your own invite code connected");
    };
    assert_eq!(err.to_string(), OWN_INVITE_CODE);

    let blocked = derived_sighting("access-core-connect-blocked", None);
    let destination = blocked.destination_hash.clone();
    node.started
        .runtime
        .peers()
        .observe(blocked, SystemTime::now());
    let store = node.store();
    store
        .deny_destination(
            node.app.mesh.as_ref(),
            &destination,
            None,
            SystemTime::now(),
            false,
        )
        .unwrap();
    let who = session_who(&node.app, &store, &destination);
    let before = node.trust_file();
    let Err(err) = connect_confirm(&node.app, &invite_for(&destination)) else {
        panic!("a blocked session connected");
    };
    assert_eq!(
        err.to_string(),
        format!(
            "You blocked this session ({who}). Unblock it with `.mesh access unblock session {}` first if you want to connect.",
            short(&destination)
        )
    );

    let session = derived_sighting("access-core-connect-claimed", None);
    let claimed = derived_sighting("access-core-connect-claimer", None);
    let destination = session.destination_hash.clone();
    node.started.runtime.peers().observe(
        PeerSighting {
            identity_hash: claimed.identity_hash,
            ..session
        },
        SystemTime::now(),
    );
    let pending = connect_confirm(&node.app, &invite_for(&destination)).unwrap();
    let Err(err) = connect_core(&cx, pending, InviteScope::User, Consent::Yes).await else {
        panic!("a claimed user ID was trusted");
    };
    assert_eq!(
        err.to_string(),
        format!(
            "Session {destination} has not been seen online with what proves its user ID, so its user cannot be trusted yet. Run `.mesh people list` to see the sessions you have seen, and try again once it is there."
        )
    );
    assert_eq!(node.trust_file(), before);

    node.stop().await;
}

/// A connect to a session not yet heard looks for it first: Ctrl-C during the look ends
/// with no outcome, and a session that never answers is refused, each trusting nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn connect_core_looks_for_an_unseen_session_before_trusting_it() {
    let _guard = TestConfigDirGuard::new("access-core-connect-unseen");
    let node = Node::start("access-core-connect-unseen").await;
    let silent = hex_lower(&[0x6e; 16]);
    let before = node.trusted_hashes();
    let refusing = crate::prompt::ScriptedPrompter::refusing();

    let interrupted = create_abort_signal();
    interrupted.set_ctrlc();
    let cx = CoreCx {
        app: &node.app,
        abort: &interrupted,
        prompter: &refusing,
    };
    let pending = connect_confirm(&node.app, &invite_for(&silent)).unwrap();
    let outcome = connect_core(&cx, pending, InviteScope::Session, Consent::Yes)
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(node.trusted_hashes(), before);

    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &refusing,
    };
    let pending = connect_confirm(&node.app, &invite_for(&silent)).unwrap();
    let Err(err) = connect_core(&cx, pending, InviteScope::Session, Consent::Yes).await else {
        panic!("a session that never answered was trusted");
    };
    assert_eq!(err.to_string(), unanswered_path_request(&silent));
    assert_eq!(node.trusted_hashes(), before);

    node.stop().await;
}

#[test]
fn each_connect_scope_option_picks_its_scope() {
    assert_eq!(
        CONNECT_SCOPES.map(|(text, _)| text),
        [CONNECT_ONLY_SESSION, CONNECT_EVERY_SESSION]
    );
    for (text, scope) in CONNECT_SCOPES {
        assert_eq!(connect_scope_of(text), Some(scope), "{text}");
    }
    assert_eq!(connect_scope_of("Skip"), None);
    assert_eq!(connect_scope_of(CONNECT_SCOPE_QUESTION), None);
}
