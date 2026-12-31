use super::*;
use crate::config::{AppState, CommandPrefix, LivePrefix, WorkingMode, live_prefix_override};
use crate::mesh::doctor::{Check, LocalFacts};
use crate::mesh::vocabulary::retired_terms;
use crate::prompt::ScriptedPrompter;
use crate::testing::TestConfigDirGuard;
use crate::utils::create_abort_signal;
use serial_test::serial;

const SESSION: &str = "abababababababababababababababab";

const MESH_OFF_REPORT: &str = "Checking this session's mesh:
  FAIL  mesh on: the mesh is off
        next step: join with `.mesh on`, or set `mesh.enabled`
Summary: 1 failed, 0 to look at, 0 passed.";

fn check(
    status: CheckStatus,
    what: &'static str,
    detail: &str,
    step: Option<&'static str>,
) -> Check {
    Check {
        status,
        what,
        detail: detail.to_string(),
        next_step: step,
    }
}

fn local(checks: Vec<Check>) -> String {
    render_report(
        NoticeText::from(LOCAL_HEADING),
        &DoctorReport { checks },
        None,
    )
    .plain()
}

fn person_heading(name: &str) -> NoticeText {
    NoticeText::from("Checking ")
        .peer(name)
        .frame(format!("{}:", hash_after(name, SESSION)))
}

fn person_report() -> DoctorReport {
    DoctorReport {
        checks: vec![
            check(
                CheckStatus::Fail,
                "trust",
                "you have not trusted them",
                Some("trust them with `.mesh access trust session <who>`"),
            ),
            check(CheckStatus::Ok, "last seen", "last seen 5m ago", None),
            check(
                CheckStatus::Warn,
                "last connection",
                "they turned down the last request, 2m ago",
                Some("ask them to trust you with `.mesh access ask <who>`"),
            ),
        ],
    }
}

#[test]
fn a_report_that_passes_marks_every_line_pass_and_counts_them() {
    let text = local(vec![
        check(
            CheckStatus::Ok,
            "mesh on",
            "the mesh is on in this session",
            None,
        ),
        check(
            CheckStatus::Ok,
            "connection to the mesh service",
            "connected to the mesh service",
            None,
        ),
    ]);
    assert_eq!(
        text,
        "Checking this session's mesh:
  pass  mesh on: the mesh is on in this session
  pass  connection to the mesh service: connected to the mesh service
Summary: 0 failed, 0 to look at, 2 passed."
    );
}

#[test]
fn a_mixed_report_puts_each_next_step_under_its_check() {
    let text = local(vec![
        check(
            CheckStatus::Ok,
            "mesh on",
            "the mesh is on in this session",
            None,
        ),
        check(
            CheckStatus::Warn,
            "sessions seen",
            "no other session seen yet; working alone is fine",
            Some("check that the other session is on the same network and has the mesh on"),
        ),
        check(
            CheckStatus::Fail,
            "mesh on",
            "the mesh is off",
            Some("join with `.mesh on`, or set `mesh.enabled`"),
        ),
    ]);
    assert_eq!(
        text,
        "Checking this session's mesh:
  pass  mesh on: the mesh is on in this session
  warn  sessions seen: no other session seen yet; working alone is fine
        next step: check that the other session is on the same network and has the mesh on
  FAIL  mesh on: the mesh is off
        next step: join with `.mesh on`, or set `mesh.enabled`
Summary: 1 failed, 1 to look at, 1 passed."
    );
}

#[test]
fn a_mesh_that_is_off_renders_its_one_check() {
    let report = diagnose(&LocalFacts {
        enabled_in_config: false,
        node: None,
    });
    assert_eq!(
        render_report(NoticeText::from(LOCAL_HEADING), &report, None).plain(),
        MESH_OFF_REPORT
    );
}

#[test]
fn a_session_report_names_it_and_spells_its_short_hash_in_each_step() {
    let text = render_report(
        person_heading("Ann / laptop"),
        &person_report(),
        Some(SESSION),
    )
    .plain();
    assert_eq!(
        text,
        "Checking Ann / laptop (abababab):
  FAIL  trust: you have not trusted them
        next step: trust them with `.mesh access trust session abababab`
  pass  last seen: last seen 5m ago
  warn  last connection: they turned down the last request, 2m ago
        next step: ask them to trust you with `.mesh access ask abababab`
Summary: 1 failed, 1 to look at, 1 passed."
    );
}

#[test]
#[serial]
fn commands_follow_the_live_prefix_and_a_session_name_stays_as_typed() {
    let live = LivePrefix::default();
    live.store(CommandPrefix::Slash);
    let _prefix = live_prefix_override::install(live);
    let _capture = capture::install();
    MeshOutput.say(render_report(
        person_heading("ann / .info"),
        &person_report(),
        Some(SESSION),
    ));
    let printed = capture::lines();
    let [(capture::Stream::Out, text)] = printed.as_slice() else {
        panic!("{printed:?}");
    };
    assert!(
        text.starts_with("Checking ann / .info (abababab):\n"),
        "{text}"
    );
    assert!(
        text.contains("next step: trust them with `/mesh access trust session abababab`"),
        "{text}"
    );
    assert!(!text.contains("`.mesh"), "{text}");
}

#[test]
fn rendered_reports_keep_to_the_glossary() {
    let off = diagnose(&LocalFacts {
        enabled_in_config: true,
        node: None,
    });
    for text in [
        render_report(NoticeText::from(LOCAL_HEADING), &off, None).plain(),
        render_report(
            person_heading("Ann / laptop"),
            &person_report(),
            Some(SESSION),
        )
        .plain(),
    ] {
        assert_eq!(retired_terms(&text), Vec::<&str>::new(), "{text}");
    }
}

async fn run_doctor(line: &str) -> (String, Result<()>) {
    let app = AppState::test_with(|config| config.mesh.enabled = false);
    let mut ctx = RequestContext::new(app, WorkingMode::Repl);
    let (text, result) = run_captured(&mut ctx, create_abort_signal(), Some(line)).await;
    (text, result.map(|_| ()))
}

#[tokio::test]
#[serial]
async fn doctor_with_the_mesh_off_prints_the_mesh_off_report() {
    for line in ["doctor", "doctor ann"] {
        let (text, result) = run_doctor(line).await;
        assert!(result.is_ok(), "{line}: {result:?}");
        assert_eq!(text, format!("{MESH_OFF_REPORT}\n"), "{line}");
    }
}

#[tokio::test]
#[serial]
async fn doctor_after_mesh_off_in_a_session_set_to_start_says_it_is_set_to_start() {
    let app = AppState::test_with(|config| config.mesh.enabled = false);
    let mut ctx = RequestContext::new(app, WorkingMode::Repl);
    ctx.mesh_enabled_in_config = true;
    let (text, result) = run_captured(&mut ctx, create_abort_signal(), Some("doctor")).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        text,
        "Checking this session's mesh:
  FAIL  mesh on: the mesh is set to start but is not running in this session
        next step: run `.mesh on`
Summary: 1 failed, 0 to look at, 0 passed.
"
    );
}

#[tokio::test]
#[serial]
async fn doctor_refuses_a_second_argument_and_prints_nothing() {
    let (text, result) = run_doctor("doctor a b").await;
    let err = result.unwrap_err().to_string();
    assert!(err.starts_with("Unexpected 'b'."), "{err}");
    assert_ne!(err, MESH_OFF);
    assert_eq!(text, "");
}

#[tokio::test]
#[serial]
async fn doctor_help_prints_its_usage() {
    let (text, result) = run_doctor("doctor --help").await;
    assert!(result.is_ok(), "{result:?}");
    assert!(text.starts_with("Usage: .mesh doctor [<who>]"), "{text}");
}

fn core_cx<'a>(
    app: &'a AppState,
    abort: &'a AbortSignal,
    prompter: &'a ScriptedPrompter,
) -> CoreCx<'a> {
    CoreCx {
        app,
        abort,
        prompter,
    }
}

#[tokio::test]
#[serial]
async fn doctor_local_with_the_mesh_off_returns_the_one_mesh_on_failure() {
    let app = AppState::test_with(|config| config.mesh.enabled = false);
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();
    let cx = core_cx(&app, &abort, &prompter);
    let mut steps = Vec::new();
    for enabled_in_config in [false, true] {
        let (captured, report) = capture_core(doctor_local(&cx, enabled_in_config)).await;
        assert_eq!(captured, "");
        let expected = diagnose(&LocalFacts {
            enabled_in_config,
            node: None,
        });
        let [check] = report.checks.as_slice() else {
            panic!("{:?}", report.checks);
        };
        assert_eq!(check.status, CheckStatus::Fail);
        assert_eq!(check.what, expected.checks[0].what);
        assert_eq!(check.detail, expected.checks[0].detail);
        assert_eq!(check.next_step, expected.checks[0].next_step);
        steps.push((check.detail.clone(), check.next_step));
    }
    assert_ne!(steps[0], steps[1]);
}

#[tokio::test]
#[serial]
async fn doctor_local_with_the_mesh_off_renders_the_repl_report() {
    let app = AppState::test_with(|config| config.mesh.enabled = false);
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();
    let report = doctor_local(&core_cx(&app, &abort, &prompter), false).await;
    assert_eq!(
        render_report(NoticeText::from(LOCAL_HEADING), &report, None).plain(),
        MESH_OFF_REPORT
    );
}

#[tokio::test]
#[serial]
async fn doctor_person_with_the_mesh_off_fails_and_prints_nothing() {
    let app = AppState::test_with(|config| config.mesh.enabled = false);
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();
    let cx = core_cx(&app, &abort, &prompter);
    let (captured, result) = capture_core(doctor_person(&cx, SESSION)).await;
    assert_eq!(result.unwrap_err().to_string(), MESH_OFF);
    assert_eq!(captured, "");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn doctor_person_refuses_this_sessions_own_destination() {
    let _guard = TestConfigDirGuard::new("core-doctor-own-session");
    let started = crate::mesh::test_support::started_runtime("core-doctor-own-session").await;
    let app = AppState::test_default();
    app.mesh.install(started.runtime.clone()).unwrap();
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();
    let own = started.runtime.current_destination_hash();

    let (captured, result) =
        capture_core(doctor_person(&core_cx(&app, &abort, &prompter), &own)).await;

    assert_eq!(captured, "");
    assert_eq!(result.unwrap_err().to_string(), own_session_refusal(&own));
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn doctor_local_with_a_running_mesh_reads_past_the_mesh_on_check() {
    let _guard = TestConfigDirGuard::new("core-doctor-local-running");
    let started = crate::mesh::test_support::started_runtime("core-doctor-local-running").await;
    let app = AppState::test_default();
    app.mesh.install(started.runtime.clone()).unwrap();
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();

    let (captured, report) =
        capture_core(doctor_local(&core_cx(&app, &abort, &prompter), true)).await;

    assert_eq!(captured, "");
    assert!(report.checks.len() > 1, "{:?}", report.checks);
    let off = diagnose(&LocalFacts {
        enabled_in_config: true,
        node: None,
    });
    assert_eq!(report.checks[0].what, off.checks[0].what);
    assert_ne!(report.checks[0].status, CheckStatus::Fail);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn doctor_person_for_another_session_is_its_diagnosis() {
    let _guard = TestConfigDirGuard::new("core-doctor-other-session");
    let started = crate::mesh::test_support::started_runtime("core-doctor-other-session").await;
    let app = AppState::test_default();
    app.mesh.install(started.runtime.clone()).unwrap();
    let abort = create_abort_signal();
    let prompter = ScriptedPrompter::refusing();
    assert_ne!(started.runtime.current_destination_hash(), SESSION);

    let (captured, result) =
        capture_core(doctor_person(&core_cx(&app, &abort, &prompter), SESSION)).await;

    assert_eq!(captured, "");
    let report = result.unwrap();
    let expected = diagnose_person(&person_facts(&started.runtime, SESSION).await.unwrap());
    assert_eq!(report.checks, expected.checks);
    assert!(app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn doctor_with_this_sessions_own_hash_is_refused_and_prints_nothing() {
    let _guard = TestConfigDirGuard::new("repl-doctor-own-session");
    let started = crate::mesh::test_support::started_runtime("repl-doctor-own-session").await;
    let app = AppState::test_default();
    app.mesh.install(started.runtime.clone()).unwrap();
    let mut ctx = RequestContext::new(app.into(), WorkingMode::Repl);
    let own = started.runtime.current_destination_hash();

    let (text, result) = run_captured(
        &mut ctx,
        create_abort_signal(),
        Some(&format!("doctor {own}")),
    )
    .await;

    assert_eq!(text, "");
    assert_eq!(result.unwrap_err().to_string(), own_session_refusal(&own));
    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}
