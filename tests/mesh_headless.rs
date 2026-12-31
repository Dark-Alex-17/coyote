//! The mesh around a one-shot headless run with a session, as a black box:
//! `mesh.enabled: true` joins for the run and leaves at its end, firing
//! `mesh.started` and `mesh.stopped` inside the run's `agent.*` pair, while
//! stdout carries only the reply (or the one `--json` report). A run without a
//! session never joins. SIGTERM mid-turn ends the run as an aborted turn and
//! still stops the node, well inside the runs daemon's kill grace, and a runs
//! child goes through the same path.
//!
//! The model is a fake served from this process whose reply is held until the
//! node is up, so the join never races the end of the run. The node's
//! `mesh.rnsd.port` points at a loopback listener this test owns, held
//! silent, so nothing leaves the machine. Hook commands and the signal are
//! unix-only, so the file is too.
#![cfg(unix)]

mod common;

use std::fs;
use std::process::{Child, Output};

use common::fake_llm::{FakeLlm, Reply};
use common::runs::mesh::{
    AGENT_COMPLETED, AGENT_INTERRUPTED, AGENT_STARTED, MESH_STARTED, MESH_STOPPED, OpenOnDrop,
    Probe, SIGTERM_EXIT_LIMIT, SilentRelay, terminate_within,
};
use serde_json::Value;

const REPLY: &str = "hello from the fake model";
const SESSION: &str = "s";

/// Kills `child` and fails with what it printed and the hooks so far.
fn fail_with(mut child: Child, probe: &Probe, why: &str) -> ! {
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    panic!("{why}\n{}", transcript(&output, probe));
}

/// SIGTERMs `child` and collects its output, failing the test when it is
/// still running past the kill grace.
fn terminate(mut child: Child, probe: &Probe) -> Output {
    if !terminate_within(&mut child, SIGTERM_EXIT_LIMIT) {
        fail_with(
            child,
            probe,
            &format!("still running {SIGTERM_EXIT_LIMIT:?} after SIGTERM"),
        );
    }
    child.wait_with_output().unwrap()
}

fn transcript(output: &Output, probe: &Probe) -> String {
    format!(
        "status: {:?}\nstdout: {}\nstderr: {}\nhooks: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        probe.markers()
    )
}

/// A mesh run whose reply is held until the node is up: starts the fake and
/// the relay, runs `args`, waits for `mesh.started`, then releases the reply
/// and waits for the exit and the hooks the end of the run fires.
fn run_with_mesh_up(args: &[&str]) -> (Output, Probe) {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let child = probe.command(args).spawn().unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    fs::write(probe.gate(), "open").unwrap();
    let output = child.wait_with_output().unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STOPPED]) {
        panic!("{why}\n{}", transcript(&output, &probe));
    }
    (output, probe)
}

#[test]
fn a_session_run_starts_and_stops_the_mesh_and_prints_only_the_reply() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.count(MESH_STARTED), 1, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn the_agent_and_mesh_markers_each_fire_once() {
    let (output, probe) =
        run_with_mesh_up(&["--headless", "--agent", "probe", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_STARTED, MESH_STARTED, MESH_STOPPED, AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    // Each hook runs as its own process, so the lines can land in any order; the
    // firing order is pinned by the bracket tests in src/main.rs.
    let mut markers = probe.markers();
    markers.sort();
    let mut expected = [AGENT_STARTED, MESH_STARTED, MESH_STOPPED, AGENT_COMPLETED];
    expected.sort();
    assert_eq!(markers, expected, "{text}");
}

#[test]
fn a_json_session_run_prints_exactly_one_report() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--json", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut reports = serde_json::Deserializer::from_str(&stdout).into_iter::<Value>();
    let report = reports
        .next()
        .expect("no report on stdout")
        .unwrap_or_else(|err| panic!("stdout is not a report: {err}\n{text}"));
    assert!(reports.next().is_none(), "more than one report\n{text}");
    assert_eq!(report["result"], REPLY, "{text}");
    assert_eq!(probe.count(MESH_STARTED), 1, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn a_runs_child_starts_and_stops_the_mesh_the_same_way() {
    let (output, probe) = run_with_mesh_up(&[
        "--headless",
        "--runs-child-of",
        "7",
        "--session",
        SESSION,
        "hi",
    ]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.count(MESH_STARTED), 1, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
}

#[test]
fn a_run_without_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let output = probe
        .command(&["--headless", "--agent", "probe", "hi"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_STARTED, AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(probe.count(AGENT_STARTED), 1, "{text}");
    assert_eq!(probe.count(AGENT_COMPLETED), 1, "{text}");
    assert_eq!(probe.count(MESH_STARTED), 0, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 0, "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .to_lowercase()
            .contains("mesh"),
        "{text}"
    );
}

#[test]
fn sigterm_mid_turn_exits_as_an_aborted_turn_and_stops_the_mesh() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let child = probe
        .command(&["--headless", "--agent", "probe", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let output = terminate(child, &probe);

    let text = transcript(&output, &probe);
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED, AGENT_INTERRUPTED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(AGENT_COMPLETED), 0, "{text}");
}

/// Every file under `dir`, recursively, relative to it.
fn files_under(dir: &std::path::Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    found
}

fn session_files(probe: &Probe) -> Vec<String> {
    files_under(&probe.config_dir())
        .into_iter()
        .filter(|path| path.contains("sessions") && path.ends_with(&format!("{SESSION}.yaml")))
        .collect()
}

#[test]
fn usage_probe_an_execute_run_with_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text("echo probe".to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let output = probe
        .command(&["--agent", "probe", "--session", SESSION, "-e", "say hi"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_STARTED, AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(AGENT_STARTED), 1, "{text}");
    assert_eq!(probe.count(AGENT_COMPLETED), 1, "{text}");
    assert_eq!(probe.count(MESH_STARTED), 0, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 0, "{text}");
}

#[test]
fn usage_probe_a_macro_run_with_a_session_never_joins() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);
    let macros = probe.config_dir().join("macros");
    fs::create_dir_all(&macros).unwrap();
    fs::write(macros.join("hello.yaml"), "steps:\n  - hi\n").unwrap();

    let output = probe
        .command(&["--agent", "probe", "--session", SESSION, "--macro", "hello"])
        .output()
        .unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    probe
        .wait_for_markers(&[AGENT_STARTED, AGENT_COMPLETED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(AGENT_STARTED), 1, "{text}");
    assert_eq!(probe.count(AGENT_COMPLETED), 1, "{text}");
    assert_eq!(probe.count(MESH_STARTED), 0, "{text}");
    assert_eq!(probe.count(MESH_STOPPED), 0, "{text}");
}

#[test]
fn usage_probe_sigterm_mid_turn_stops_a_runs_child_the_same_way() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let child = probe
        .command(&[
            "--headless",
            "--runs-child-of",
            "7",
            "--agent",
            "probe",
            "--session",
            SESSION,
            "hi",
        ])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let output = terminate(child, &probe);

    let text = transcript(&output, &probe);
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED, AGENT_INTERRUPTED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert_eq!(probe.count(MESH_STOPPED), 1, "{text}");
    assert_eq!(probe.count(AGENT_COMPLETED), 0, "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(REPLY),
        "{text}"
    );
}

#[test]
fn usage_probe_a_saving_mesh_run_saves_its_session_only_when_the_turn_succeeds() {
    // Ok: the session is saved after the mesh stops.
    let (output, probe) =
        run_with_mesh_up(&["--headless", "--save-session", "--session", SESSION, "hi"]);
    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    let saved = session_files(&probe);
    assert_eq!(saved.len(), 1, "{saved:?}\n{text}");

    // Signal: the aborted turn saves nothing.
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);
    let child = probe
        .command(&["--headless", "--save-session", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    let output = terminate(child, &probe);
    let text = transcript(&output, &probe);
    assert_eq!(output.status.code(), Some(1), "{text}");
    probe
        .wait_for_markers(&[MESH_STOPPED])
        .unwrap_or_else(|why| panic!("{why}\n{text}"));
    assert!(session_files(&probe).is_empty(), "{text}");
}

fn joined_lines(output: &Output) -> usize {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("Joined the mesh as"))
        .count()
}

#[test]
fn a_turn_with_a_post_join_request_still_says_it_joined_exactly_once() {
    let probe = Probe::new();
    let fake = FakeLlm::start(vec![
        Reply::After {
            gate: probe.gate(),
            reply: Box::new(Reply::ToolCall {
                name: "no_such_tool".to_string(),
                arguments: "{}".to_string(),
            }),
        },
        Reply::Text(REPLY.to_string()),
    ]);
    let _release = OpenOnDrop(probe.gate());
    let relay = SilentRelay::start();
    probe.write_config(&fake, &relay);

    let child = probe
        .command(&["--headless", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = probe.wait_for_markers(&[MESH_STARTED]) {
        fail_with(child, &probe, &why);
    }
    fs::write(probe.gate(), "open").unwrap();
    let output = child.wait_with_output().unwrap();

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    assert_eq!(joined_lines(&output), 1, "{text}");
}

#[test]
fn a_json_run_that_ends_before_a_post_join_request_says_it_joined_on_stderr_only() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--json", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Joined the mesh"), "{text}");
    let reports: Vec<Value> = serde_json::Deserializer::from_str(&stdout)
        .into_iter::<Value>()
        .collect::<Result<_, _>>()
        .unwrap_or_else(|err| panic!("{err}\n{text}"));
    assert_eq!(reports.len(), 1, "{text}");
    assert_eq!(joined_lines(&output), 1, "{text}");
}

#[test]
fn a_run_that_ends_before_a_post_join_request_still_says_it_joined_once() {
    let (output, probe) = run_with_mesh_up(&["--headless", "--session", SESSION, "hi"]);

    let text = transcript(&output, &probe);
    assert!(output.status.success(), "{text}");
    assert_eq!(joined_lines(&output), 1, "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Joined the mesh"),
        "{text}"
    );
}

fn wait_for_count(probe: &Probe, marker: &str, times: usize) -> Result<(), String> {
    let deadline = std::time::Instant::now() + common::runs::mesh::MARKER_DEADLINE;
    while probe.count(marker) < times {
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for {times} x {marker}; hooks so far: {:?}",
                probe.markers()
            ));
        }
        std::thread::sleep(common::runs::mesh::POLL);
    }
    Ok(())
}

#[test]
fn a_join_refused_because_another_run_holds_the_session_points_at_run_flags() {
    let probe = Probe::new();
    let relay = SilentRelay::start();

    // A saved session keeps its mesh address, so a second run of it claims the same one.
    let first = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    probe.write_config(&first, &relay);
    let saved = probe
        .command(&["--headless", "--save-session", "--session", SESSION, "hi"])
        .output()
        .unwrap();
    let text = transcript(&saved, &probe);
    assert!(saved.status.success(), "{text}");
    wait_for_count(&probe, MESH_STOPPED, 1).unwrap_or_else(|why| panic!("{why}\n{text}"));

    let holder_model = FakeLlm::start(vec![Reply::After {
        gate: probe.gate(),
        reply: Box::new(Reply::Text(REPLY.to_string())),
    }]);
    let _release = OpenOnDrop(probe.gate());
    probe.write_config(&holder_model, &relay);
    let holder = probe
        .command(&["--headless", "--session", SESSION, "hi"])
        .spawn()
        .unwrap();
    if let Err(why) = wait_for_count(&probe, MESH_STARTED, 2) {
        fail_with(holder, &probe, &why);
    }

    let refused_model = FakeLlm::start(vec![Reply::Text(REPLY.to_string())]);
    probe.write_config(&refused_model, &relay);
    let refused = probe
        .command(&["--headless", "--session", SESSION, "hi"])
        .output()
        .unwrap();
    fs::write(probe.gate(), "open").unwrap();
    let held = holder.wait_with_output().unwrap();

    let text = format!(
        "{}\n--- holder ---\n{}",
        transcript(&refused, &probe),
        transcript(&held, &probe)
    );
    assert!(refused.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&refused.stdout).trim_end(),
        REPLY,
        "{text}"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("another Coyote process"), "{text}");
    assert!(stderr.contains("--no-mesh"), "{text}");
    assert!(stderr.contains("--session"), "{text}");
    assert!(!stderr.contains(".mesh on"), "{text}");
    assert!(!stderr.contains("--fresh"), "{text}");
    assert!(
        !stderr.contains("turn mesh off in the other process"),
        "{text}"
    );
    assert_eq!(joined_lines(&refused), 0, "{text}");
    assert!(held.status.success(), "{text}");
}
