use super::*;
use crate::config::paths;
use crate::mesh::invites::{InviteStore, NewInvite};
use crate::testing::TestConfigDirGuard;
use serial_test::serial;

#[tokio::test]
#[serial]
async fn with_the_mesh_off_a_load_still_reads_the_open_invites() {
    let _guard = TestConfigDirGuard::new("view-invites-off");
    InviteStore::new(&paths::cache_dir())
        .create(
            [7; 16],
            NewInvite {
                scope: InviteScope::User,
                lifetime: Duration::from_secs(3_600),
                uses: 2,
                label: Some("Sam".to_string()),
            },
            SystemTime::now(),
        )
        .unwrap();

    let view = load(&AppState::test_default()).await.unwrap();

    assert!(!view.on);
    assert_eq!(view.invites.len(), 1);
    let invite = &view.invites[0];
    assert_eq!(invite.label.as_deref(), Some("Sam"));
    assert_eq!((invite.trusts, invite.uses_left), (InviteScope::User, 2));
    assert_eq!(view.invites_refusal, None);
    assert_eq!(view.network, Network::default());
}

#[tokio::test]
#[serial]
async fn an_invite_store_the_view_cannot_read_gives_no_invites_and_the_stores_refusal() {
    let _guard = TestConfigDirGuard::new("view-invites-refused");
    let store = InviteStore::new(&paths::cache_dir());
    store
        .create(
            [7; 16],
            NewInvite {
                scope: InviteScope::Session,
                lifetime: Duration::from_secs(3_600),
                uses: 1,
                label: None,
            },
            SystemTime::now(),
        )
        .unwrap();
    let mut line: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(store.path()).unwrap().trim()).unwrap();
    line["uses_left"] = serde_json::json!(0);
    std::fs::write(store.path(), format!("{line}\n")).unwrap();

    let view = load(&AppState::test_default()).await.unwrap();

    assert!(view.invites.is_empty(), "{:?}", view.invites);
    let refusal = view.invites_refusal.unwrap();
    assert!(refusal.contains("line 1 has no uses left"), "{refusal}");
    assert!(refusal.contains("invites.jsonl"), "{refusal}");
}
