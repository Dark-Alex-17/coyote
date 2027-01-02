use super::*;
use crate::config::{AppState, CommandPrefix, LivePrefix, WorkingMode, live_prefix_override};
use crate::mesh::doctor::{Check, LocalFacts};
use crate::mesh::vocabulary::retired_terms;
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
    Check::new(status, what, detail.to_string(), step)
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
fn a_command_prints_on_its_own_line_under_the_next_step() {
    let text = local(vec![
        Check {
            command: Some("launchctl kickstart -k gui/501/com.example.svc".to_string()),
            ..check(
                CheckStatus::Fail,
                "connection to the mesh service",
                "the mesh service isn't running on this machine",
                Some("start the mesh service"),
            )
        },
        check(
            CheckStatus::Warn,
            "sessions seen",
            "no other session seen yet; working alone is fine",
            Some("check that the other session is on the same network and has the mesh on"),
        ),
    ]);
    assert_eq!(
        text,
        "Checking this session's mesh:
  FAIL  connection to the mesh service: the mesh service isn't running on this machine
        next step: start the mesh service
        run: launchctl kickstart -k gui/501/com.example.svc
  warn  sessions seen: no other session seen yet; working alone is fine
        next step: check that the other session is on the same network and has the mesh on
Summary: 1 failed, 1 to look at, 0 passed."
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
    let silent = DoctorReport {
        checks: vec![Check {
            command: Some("launchctl kickstart -k gui/501/com.coyote.rnsd".to_string()),
            ..check(
                CheckStatus::Fail,
                "mesh service answers",
                "the mesh service is running but did not answer within 4 s",
                Some("restart the mesh service with the command below"),
            )
        }],
    };
    for text in [
        render_report(NoticeText::from(LOCAL_HEADING), &off, None).plain(),
        render_report(NoticeText::from(LOCAL_HEADING), &silent, None).plain(),
        render_report(
            person_heading("Ann / laptop"),
            &person_report(),
            Some(SESSION),
        )
        .plain(),
    ] {
        // A pasteable `run:` command must name programs exactly, so it is not held to the glossary.
        let prose = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("run: "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(retired_terms(&prose), Vec::<&str>::new(), "{text}");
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
