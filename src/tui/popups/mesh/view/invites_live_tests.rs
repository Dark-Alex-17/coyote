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
