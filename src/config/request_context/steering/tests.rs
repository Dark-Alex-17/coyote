use crate::config::WorkingMode;
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::default_app_state;
use crate::config::session::{Session, SteeringSource};
use crate::mesh::idle::IdleSink;
use crate::mesh::notify::Source;
use crate::mesh::steering::{SteerHandle, SteerNotice};
use crate::mesh::test_support::RecordingIdleSink;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

fn session_with_steering(steering_yaml: &str) -> Session {
    serde_yaml::from_str(&format!(
        "model: provider:test\nmessages: []\nsteering:\n{steering_yaml}"
    ))
    .unwrap()
}

#[test]
fn a_session_autonomous_setting_beats_the_config() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    ctx.session = Some(session_with_steering("  autonomous: false\n"));

    assert_eq!(ctx.autonomous_turns(), (false, SteeringSource::Session));
}

#[test]
fn autonomous_turns_follows_a_config_change_without_a_session() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    assert_eq!(ctx.autonomous_turns(), (false, SteeringSource::Config));

    ctx.update_app_config(|app| app.mesh.steering.autonomous_turns = true);

    assert_eq!(ctx.autonomous_turns(), (true, SteeringSource::Config));
}

#[test]
fn a_session_without_an_autonomous_setting_follows_a_config_change_live() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(session_with_steering("  switch: true\n"));
    assert_eq!(ctx.autonomous_turns(), (false, SteeringSource::Config));

    ctx.update_app_config(|app| app.mesh.steering.autonomous_turns = true);

    assert_eq!(ctx.autonomous_turns(), (true, SteeringSource::Config));
    ctx.session = Some(Session::default());
    assert_eq!(ctx.autonomous_turns(), (true, SteeringSource::Config));
}

#[test]
fn steering_switch_is_on_unless_the_session_turns_it_off() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    assert!(ctx.steering_switch());
    ctx.session = Some(Session::default());
    assert!(ctx.steering_switch());
    ctx.session = Some(session_with_steering("  autonomous: true\n"));
    assert!(ctx.steering_switch());
    ctx.session = Some(session_with_steering("  switch: false\n"));
    assert!(!ctx.steering_switch());
}

#[test]
fn session_exclusions_are_the_canonical_hashes_of_the_excluded_set() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    assert!(ctx.session_exclusions().is_empty());
    ctx.session = Some(Session::default());
    assert!(ctx.session_exclusions().is_empty());
    let upper = "AB".repeat(16);
    let lower = "cd".repeat(16);
    ctx.session = Some(session_with_steering(&format!(
        "  excluded:\n  - {upper}\n  - {lower}\n  - not-a-hash\n"
    )));
    assert_eq!(
        ctx.session_exclusions(),
        BTreeSet::from(["ab".repeat(16), lower])
    );
}

#[test]
fn a_non_hash_session_exclusion_is_reported_once_per_session() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let steering = "  excluded:\n  - not-a-hash\n";
    ctx.session = Some(session_with_steering(steering));
    assert!(ctx.session_exclusions().is_empty());
    assert!(ctx.session_exclusions().is_empty());
    assert!(!ctx.session.as_ref().unwrap().first_exclusion_warning());

    ctx.session = Some(session_with_steering(steering));
    assert!(ctx.session.as_ref().unwrap().first_exclusion_warning());
}

#[test]
fn session_exclusions_spend_no_warning_on_a_clean_session() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(session_with_steering(&format!(
        "  excluded:\n  - {}\n",
        "ab".repeat(16)
    )));
    ctx.session_exclusions();
    assert!(ctx.session.as_ref().unwrap().first_exclusion_warning());
}

#[test]
fn update_session_steering_without_a_session_changes_nothing() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let mut called = false;
    assert!(!ctx.update_session_steering(|_| called = true).unwrap());
    assert!(!called);
}

#[test]
fn update_session_steering_dirties_the_session_only_on_a_change() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(Session::default());

    assert!(ctx.update_session_steering(|_| {}).unwrap());
    assert!(!ctx.session.as_ref().unwrap().dirty());

    assert!(
        ctx.update_session_steering(|steering| steering.switch = Some(false))
            .unwrap()
    );
    assert!(ctx.session.as_ref().unwrap().dirty());
    assert!(!ctx.steering_switch());
}

#[test]
fn update_session_steering_to_the_loaded_value_leaves_the_session_clean() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(session_with_steering("  switch: false\n"));
    assert!(!ctx.session.as_ref().unwrap().dirty());

    assert!(
        ctx.update_session_steering(|steering| steering.switch = Some(false))
            .unwrap()
    );

    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
fn update_session_steering_stores_canonical_hashes() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(Session::default());

    assert!(
        ctx.update_session_steering(|steering| {
            steering.excluded.insert("AB".repeat(16));
            steering.excluded.insert("cd".repeat(16));
        })
        .unwrap()
    );

    let stored = ctx.session.as_ref().unwrap().steering().unwrap();
    assert_eq!(
        stored.excluded,
        BTreeSet::from(["ab".repeat(16), "cd".repeat(16)])
    );
}

#[test]
fn update_session_steering_refuses_a_non_hash_exclusion_and_changes_nothing() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(session_with_steering(&format!(
        "  autonomous: true\n  excluded:\n  - {}\n",
        "ab".repeat(16)
    )));
    let before = ctx.session.as_ref().unwrap().steering().cloned();
    let yaml_before = serde_yaml::to_string(ctx.session.as_ref().unwrap()).unwrap();

    let err = ctx
        .update_session_steering(|steering| {
            steering.autonomous = Some(false);
            steering.excluded.insert("CD".repeat(16));
            steering.excluded.insert("not\na-hash".into());
        })
        .unwrap_err();

    assert!(err.to_string().contains(r#""not\na-hash""#), "{err}");
    assert!(err.to_string().contains("destination hash"), "{err}");
    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.steering().cloned(), before);
    assert_eq!(serde_yaml::to_string(session).unwrap(), yaml_before);
    assert!(!session.dirty());
}

#[test]
fn update_session_steering_back_to_all_unset_removes_the_steering_key() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.session = Some(session_with_steering("  autonomous: true\n"));

    assert!(
        ctx.update_session_steering(|steering| steering.autonomous = None)
            .unwrap()
    );

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.steering(), None);
    assert!(session.dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(!yaml.contains("steering"), "{yaml}");
}

#[test]
fn mark_steer_handed_twice_records_the_handle_and_tells_the_owner_once() {
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::{InboundRecord, InboundStore};
    use crate::mesh::test_support::TempDir;

    let ctx = RequestContext::new(default_app_state(), WorkingMode::Repl);
    let idle = RecordingIdleSink::new(true);
    ctx.app
        .mesh
        .set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
    let tmp = TempDir::new("rc-mark-steer-handed");
    let store = Arc::new(InboundStore::new(&tmp.path, "inst"));
    ctx.app.mesh.set_inbound_store_for_tests(Arc::clone(&store));
    let identity = "ab".repeat(16);
    let destination = "cd".repeat(16);
    let now = SystemTime::now();
    store
        .upsert(
            InboundRecord {
                received_at: Rfc3339::at(now),
                ..InboundRecord::steer_fixture(&identity, &destination, "m-1")
            },
            now,
        )
        .unwrap();
    let handle = SteerHandle::mint(&identity, &destination, "m-1").unwrap();
    let notice = || SteerNotice::fixture("Alex", "Review the parser");

    assert!(ctx.mark_steer_handed(&handle, notice()));
    assert!(!ctx.mark_steer_handed(&handle, notice()));

    assert_eq!(*ctx.steers_handed.lock(), HashSet::from([handle]));
    let notes = idle.notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].source, Source::Message);
    assert_eq!(
        notes[0].origin,
        crate::mesh::idle::NoticeOrigin::Peer(identity[..8].to_string())
    );
    let text = notes[0].text.plain();
    assert!(text.contains("Alex"), "{text}");
    assert!(text.contains("Review the parser"), "{text}");
    assert!(!text.contains("m-1"), "{text}");
}
