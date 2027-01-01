use super::*;
use crate::config::{AppState, WorkingMode};
use crate::mesh::test_support::{TempDir, loopback_relay, mesh_paths, rnsd_config};
use serial_test::serial;

fn session_ctx(port: u16) -> RequestContext {
    let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.mesh = rnsd_config(port));
    let mut session = Session::default();
    session.set_name("join-start".to_string());
    ctx.session = Some(session);
    ctx
}

/// The node starts on an identity key minted before it, so this is the start that
/// seeds the self-trust grant and the notice is one of the lines.
#[tokio::test]
#[serial]
async fn start_prints_nothing_and_returns_the_joined_line_and_the_self_trust_notice() {
    let _capture = capture::install();
    let (addr, relay, _) = loopback_relay().await;
    let tmp = TempDir::new("join-start-silent");
    let paths = mesh_paths(&tmp);
    identity::load_or_mint_identity(&paths.identity_path).unwrap();
    let ctx = session_ctx(addr.port());
    let plan = JoinPlan::prepare(&ctx, false).unwrap().with_paths(paths);
    let slot = Arc::clone(&ctx.app.mesh);

    let (printed, joined) = capture_core(plan.start(Arc::clone(&slot))).await;

    let joined = joined.unwrap();
    assert_eq!(printed, "");
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    let runtime = slot.get().expect("start installs the node in the slot");
    assert_eq!(
        joined.lines,
        [
            joined_line("join-start", &runtime.current_destination_hash(), false),
            self_trust_notice(runtime.fingerprint()),
        ]
    );
    assert_eq!(joined.instance_id, Some(runtime.current_instance_id()));
    assert!(slot.stop().await.unwrap());
    relay.abort();
}
