use super::{AppState, Input, RequestContext, Session, WorkingMode};
use crate::mesh::InstanceLockHeld;
use crate::repl::mesh::{JoinedNode, capture};
use anyhow::{Context, anyhow};
use serial_test::serial;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

const MINTED_ID: &str = "0123456789abcdef0123456789abcdef";

fn ctx_with_session() -> RequestContext {
    let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
    let mut session = Session::default();
    session.set_name("join-settle".to_string());
    ctx.session = Some(session);
    ctx
}

fn joined_node() -> JoinedNode {
    JoinedNode {
        instance_id: Some(MINTED_ID.to_string()),
        lines: vec!["joined-line".to_string(), "self-trust-notice".to_string()],
        warnings: vec!["interface-warning".to_string()],
    }
}

fn session_id(ctx: &RequestContext) -> Option<String> {
    ctx.session
        .as_ref()
        .and_then(|session| session.mesh_instance_id().map(str::to_string))
}

#[test]
#[serial]
fn settling_with_nothing_parked_changes_nothing() {
    let _capture = capture::install();
    let mut ctx = ctx_with_session();
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    let declared = input.declared_function_names();

    ctx.settle_mesh_join(&mut input);

    assert_eq!(input.declared_function_names(), declared);
    assert_eq!(session_id(&ctx), None);
    assert!(!ctx.app.config.mesh.enabled);
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());
}

#[tokio::test]
#[serial]
async fn a_finished_join_puts_its_id_in_the_session_and_prints_nothing() {
    let _capture = capture::install();
    let mut ctx = ctx_with_session();
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    ctx.app
        .mesh
        .begin_join(tokio::spawn(async { Ok(joined_node()) }));
    ctx.app.mesh.await_join(Duration::from_secs(5)).await;

    ctx.settle_mesh_join(&mut input);

    assert_eq!(session_id(&ctx).as_deref(), Some(MINTED_ID));
    assert!(ctx.app.config.mesh.enabled);
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    assert!(ctx.app.mesh.take_joined().is_none());
}

#[tokio::test]
#[serial]
async fn a_join_still_running_is_left_parked_for_a_later_request() {
    let _capture = capture::install();
    let mut ctx = ctx_with_session();
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    let (open, gate) = oneshot::channel::<()>();
    ctx.app.mesh.begin_join(tokio::spawn(async move {
        gate.await?;
        Ok(joined_node())
    }));

    ctx.settle_mesh_join(&mut input);
    assert_eq!(session_id(&ctx), None);
    assert!(!ctx.app.config.mesh.enabled);
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());

    open.send(()).unwrap();
    ctx.app.mesh.await_join(Duration::from_secs(5)).await;
    ctx.settle_mesh_join(&mut input);
    assert_eq!(session_id(&ctx).as_deref(), Some(MINTED_ID));
    assert!(capture::lines().is_empty(), "{:?}", capture::lines());
}

#[tokio::test]
#[serial]
async fn a_refused_join_is_one_stderr_line_and_leaves_the_mesh_off() {
    let _capture = capture::install();
    let mut ctx = ctx_with_session();
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    let declared = input.declared_function_names();
    ctx.app.mesh.begin_join(tokio::spawn(async {
        Err(anyhow!("refused-join-probe (pid 4242)"))
    }));
    ctx.app.mesh.await_join(Duration::from_secs(5)).await;

    ctx.settle_mesh_join(&mut input);

    assert_eq!(capture::stderr_lines(), ["refused-join-probe (pid 4242)"]);
    assert!(capture::stdout_lines().is_empty());
    assert_eq!(session_id(&ctx), None);
    assert!(!ctx.app.config.mesh.enabled);
    assert_eq!(input.declared_function_names(), declared);
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn a_refused_join_stops_the_published_snapshot_saying_capable() {
    use super::mesh_snapshot::refresh_mesh_snapshot;

    let _capture = capture::install();
    let mut ctx = ctx_with_session();
    ctx.role_like_mut()
        .unwrap()
        .set_model(crate::mesh::test_support::envoy_model::function_calling_model());
    let mut input = Input::from_str(&ctx, "hi", None).unwrap();
    let (open, gate) = oneshot::channel::<()>();
    ctx.app.mesh.begin_join(tokio::spawn(async move {
        gate.await?;
        Err(anyhow!("refused-join-probe"))
    }));
    refresh_mesh_snapshot(&ctx);
    let published_capable = |ctx: &RequestContext| {
        ctx.app
            .mesh
            .snapshot()
            .expect("a snapshot is published")
            .steering
            .capable
    };
    assert!(published_capable(&ctx));

    open.send(()).unwrap();
    ctx.app.mesh.await_join(Duration::from_secs(5)).await;
    ctx.settle_mesh_join(&mut input);

    assert!(!published_capable(&ctx));
}

#[tokio::test]
#[serial]
async fn a_session_held_by_another_process_is_pointed_at_the_run_s_flags() {
    let refusals: [fn() -> anyhow::Result<JoinedNode>; 2] = [
        || Err(InstanceLockHeld::held_by_another(Some(4242)).into()),
        || Err(InstanceLockHeld::held_by_another(Some(4242))).context("Failed to start the node"),
    ];
    for refusal in refusals {
        let _capture = capture::install();
        let mut ctx = ctx_with_session();
        let mut input = Input::from_str(&ctx, "hi", None).unwrap();
        ctx.app
            .mesh
            .begin_join(tokio::spawn(async move { refusal() }));
        ctx.app.mesh.await_join(Duration::from_secs(5)).await;

        ctx.settle_mesh_join(&mut input);

        let stderr = capture::stderr_lines();
        assert_eq!(stderr.len(), 1, "{stderr:?}");
        assert!(stderr[0].contains("(pid 4242)"), "{stderr:?}");
        assert!(stderr[0].contains("--no-mesh"), "{stderr:?}");
        assert!(stderr[0].contains("--session"), "{stderr:?}");
        assert!(!stderr[0].contains(".mesh on"), "{stderr:?}");
        assert!(!ctx.app.config.mesh.enabled);
    }
}
