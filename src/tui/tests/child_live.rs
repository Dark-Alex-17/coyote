use super::*;
use crate::tui::cells::{FoldedCall, NodeStatus};
use crate::tui::child_live::{CHILD_ROW_LIMIT, ChildLive, ChildThread};
use crate::tui::pager::ChildEntry;
use crate::tui::selection::MULTI_CLICK;
use crate::tui::sink::ChildNodeState;

const AGENT: &str = "agent_graph_5d6e";
const GRANDCHILD: &str = "agent_coder_9c0d";
const GREAT_GRANDCHILD: &str = "agent_tester_3f4a";

fn started(harness: &mut Harness) {
    started_as(harness, AGENT, "planner", "sess_5d6e", None);
}

/// Starts `agent_id`, spawned by `parent` (its agent and session ids)
/// or by the root turn when that is None.
fn started_as(
    harness: &mut Harness,
    agent_id: &str,
    name: &str,
    session_id: &str,
    parent: Option<(&str, &str)>,
) {
    harness.app.handle_msg(UiMsg::AgentStarted {
        agent_id: agent_id.to_string(),
        name: name.to_string(),
        session_id: Some(session_id.to_string()),
        parent_agent_id: parent.map(|(agent, _)| agent.to_string()),
        parent_session_id: parent.map(|(_, session)| session.to_string()),
    });
}

/// The child, its grandchild and great-grandchild, each spawned by the
/// one before.
fn started_nested(harness: &mut Harness) {
    started(harness);
    started_as(
        harness,
        GRANDCHILD,
        "coder",
        "sess_9c0d",
        Some((AGENT, "sess_5d6e")),
    );
    started_as(
        harness,
        GREAT_GRANDCHILD,
        "tester",
        "sess_3f4a",
        Some((GRANDCHILD, "sess_9c0d")),
    );
}

fn child_tool(harness: &mut Harness, node: Option<&str>, call_id: &str, name: &str) {
    child_tool_of(harness, AGENT, node, call_id, name);
}

fn child_tool_of(
    harness: &mut Harness,
    agent_id: &str,
    node: Option<&str>,
    call_id: &str,
    name: &str,
) {
    harness.app.handle_msg(UiMsg::ChildToolStarted {
        agent_id: agent_id.to_string(),
        node: node.map(str::to_string),
        call_id: call_id.to_string(),
        name: name.to_string(),
        args: Some(serde_json::json!({"path": "src/lib.rs"})),
    });
}

fn child_tool_done(harness: &mut Harness, node: Option<&str>, call_id: &str, ok: bool) {
    child_tool_done_of(harness, AGENT, node, call_id, ok);
}

fn child_tool_done_of(
    harness: &mut Harness,
    agent_id: &str,
    node: Option<&str>,
    call_id: &str,
    ok: bool,
) {
    harness.app.handle_msg(UiMsg::ChildToolFinished {
        agent_id: agent_id.to_string(),
        node: node.map(str::to_string),
        call_id: call_id.to_string(),
        name: "fs_read".to_string(),
        args: Some(serde_json::json!({"path": "src/lib.rs"})),
        ok,
        error: (!ok).then(|| "denied".to_string()),
        duration_ms: Some(250),
    });
}

fn child_node(harness: &mut Harness, node_id: &str, state: ChildNodeState) {
    harness.app.handle_msg(UiMsg::ChildNode {
        agent_id: AGENT.to_string(),
        node_id: node_id.to_string(),
        node_type: "llm".to_string(),
        state,
    });
}

fn thread(harness: &Harness) -> &ChildThread {
    harness
        .app
        .child_live
        .by_agent(AGENT)
        .expect("the started child has a thread")
}

fn node_calls<'a>(cell: &'a Cell, id: &str) -> &'a [FoldedCall] {
    match cell {
        Cell::Node { node_id, row, .. } if node_id == id => &row.calls,
        _ => panic!("expected node row {id}"),
    }
}

/// A child's call outside any graph node is a top-level tool row, found
/// by agent id and by session id, that goes from running to ok.
#[test]
fn a_childs_top_level_call_goes_from_running_to_ok() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, None, "call-t1", "fs_read");
    let rows = thread(&harness).rows();
    assert!(matches!(
        rows,
        [Cell::Tool { call_id, name, status: ToolStatus::Running { .. }, .. }]
            if call_id == "call-t1" && name == "fs_read"
    ));

    child_tool_done(&mut harness, None, "call-t1", true);
    let by_session = harness
        .app
        .child_live
        .by_session("sess_5d6e")
        .expect("the session id names the child");
    assert!(matches!(
        by_session.rows(),
        [Cell::Tool { status: ToolStatus::Ok { elapsed }, .. }]
            if *elapsed == Duration::from_millis(250)
    ));
}

/// Two nodes of one super-step interleave their calls; each call folds
/// under the node it ran inside, in node start order.
#[test]
fn interleaved_node_calls_fold_under_their_own_node() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_node(&mut harness, "left", ChildNodeState::Started);
    child_node(&mut harness, "right", ChildNodeState::Started);
    child_tool(&mut harness, Some("left"), "call-l1", "fs_read");
    child_tool(&mut harness, Some("right"), "call-r1", "fs_grep");
    child_tool(&mut harness, Some("left"), "call-l2", "fs_write");
    child_tool_done(&mut harness, Some("right"), "call-r1", false);
    child_tool_done(&mut harness, Some("left"), "call-l1", true);
    child_node(
        &mut harness,
        "left",
        ChildNodeState::Completed {
            duration_ms: Some(2000),
            route: Some("merge".to_string()),
        },
    );

    let rows = thread(&harness).rows();
    assert_eq!(rows.len(), 2);
    let left = node_calls(&rows[0], "left");
    let ids: Vec<&str> = left.iter().map(|call| call.call_id.as_str()).collect();
    assert_eq!(ids, ["call-l1", "call-l2"]);
    assert!(matches!(left[0].status, Some(ToolStatus::Ok { .. })));
    assert!(matches!(
        &left[1].status,
        Some(ToolStatus::Failed { error, .. }) if error == "node finished"
    ));
    let right = node_calls(&rows[1], "right");
    assert_eq!(right.len(), 1);
    assert!(matches!(
        &right[0].status,
        Some(ToolStatus::Failed { error, .. }) if error == "denied"
    ));
    assert!(matches!(
        &rows[0],
        Cell::Node { row, .. } if row.status == NodeStatus::Completed {
            elapsed: Some(Duration::from_secs(2)),
            route: Some("merge".to_string()),
        }
    ));
    assert!(matches!(
        &rows[1],
        Cell::Node {
            row: TaskRow {
                status: NodeStatus::Running { .. },
                ..
            },
            ..
        }
    ));
}

#[test]
fn a_failed_node_keeps_its_error() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_node(&mut harness, "build", ChildNodeState::Started);
    child_node(
        &mut harness,
        "build",
        ChildNodeState::Failed {
            error: "exit 3".to_string(),
        },
    );
    assert!(matches!(
        thread(&harness).rows(),
        [Cell::Node { row, .. }] if row.status == NodeStatus::Failed("exit 3".to_string())
    ));
}

/// A node that ends settles the calls under it whose finish never came,
/// with its error or that it finished; a call filed under a node that
/// already ended keeps the row running until it ends.
#[test]
fn a_node_that_ends_settles_its_running_calls() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_node(&mut harness, "plan", ChildNodeState::Started);
    child_tool(&mut harness, Some("plan"), "call-p1", "fs_read");
    child_node(&mut harness, "build", ChildNodeState::Started);
    child_tool(&mut harness, Some("build"), "call-b1", "fs_read");
    child_node(
        &mut harness,
        "plan",
        ChildNodeState::Completed {
            duration_ms: Some(10),
            route: None,
        },
    );
    child_node(
        &mut harness,
        "build",
        ChildNodeState::Failed {
            error: "exit 3".to_string(),
        },
    );
    let rows = thread(&harness).rows();
    for (row, id, said) in [
        (&rows[0], "plan", "node finished"),
        (&rows[1], "build", "exit 3"),
    ] {
        assert!(
            matches!(
                &node_calls(row, id)[0].status,
                Some(ToolStatus::Failed { error, .. }) if error == said
            ),
            "{id}"
        );
        assert!(!row.running(), "{id}");
    }

    child_tool(&mut harness, Some("plan"), "call-p2", "fs_read");
    assert!(thread(&harness).rows()[0].running());
    child_tool_done(&mut harness, Some("plan"), "call-p2", true);
    assert!(!thread(&harness).rows()[0].running());
}

/// A call that joins a node after it ended with three calls folds the
/// row, as a fourth call before its end would have; a row the user
/// opened or closed by hand is left as it is.
#[test]
fn a_late_call_folds_an_ended_node_unless_toggled() {
    for toggled in [false, true] {
        let mut harness = Harness::standalone(80, 24);
        started(&mut harness);
        node_with_calls(&mut harness, 3, false, true);
        if toggled {
            let rows = harness
                .app
                .child_live
                .by_session_mut("sess_5d6e")
                .expect("the started child has a thread")
                .rows_mut();
            rows[0].toggle();
            rows[0].toggle();
        }
        let expanded = |harness: &Harness| match &thread(harness).rows()[0] {
            Cell::Node { row, .. } => row.expanded,
            _ => panic!("expected the node row"),
        };
        assert!(expanded(&harness), "toggled: {toggled}");

        child_tool(&mut harness, Some("plan"), "call-late", "fs_read");
        assert_eq!(node_calls(&thread(&harness).rows()[0], "plan").len(), 4);
        assert_eq!(expanded(&harness), toggled, "toggled: {toggled}");
    }
}

/// A call that reports its node before the node's own start opens a row
/// for it; the start then fills that row in rather than adding another.
#[test]
fn a_nodes_start_after_its_first_call_fills_in_the_row_the_call_opened() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, Some("plan"), "call-e1", "fs_read");
    child_node(&mut harness, "plan", ChildNodeState::Started);
    let rows = thread(&harness).rows();
    assert_eq!(rows.len(), 1, "the start added a second row");
    assert!(matches!(
        &rows[0],
        Cell::Node { node_type, row, .. } if node_type == "llm" && row.calls.len() == 1
    ));

    child_node(
        &mut harness,
        "plan",
        ChildNodeState::Completed {
            duration_ms: None,
            route: None,
        },
    );
    child_node(&mut harness, "plan", ChildNodeState::Started);
    assert_eq!(thread(&harness).rows().len(), 2, "a second visit has a row");
}

/// Calls with no id that run side by side are finished by their name and
/// arguments, the oldest running one first.
#[test]
fn a_call_with_no_id_finishes_the_oldest_running_call_like_it() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    let start = |harness: &mut Harness, name: &str| {
        harness.app.handle_msg(UiMsg::ChildToolStarted {
            agent_id: AGENT.to_string(),
            node: None,
            call_id: String::new(),
            name: name.to_string(),
            args: Some(serde_json::json!({"path": "src/lib.rs"})),
        });
    };
    start(&mut harness, "fs_read");
    start(&mut harness, "fs_grep");
    start(&mut harness, "fs_read");
    harness.app.handle_msg(UiMsg::ChildToolFinished {
        agent_id: AGENT.to_string(),
        node: None,
        call_id: String::new(),
        name: "fs_read".to_string(),
        args: Some(serde_json::json!({"path": "src/lib.rs"})),
        ok: true,
        error: None,
        duration_ms: Some(250),
    });
    let states: Vec<bool> = thread(&harness).rows().iter().map(Cell::running).collect();
    assert_eq!(states, [false, true, true]);
}

/// A child that ends with calls and nodes still running settles them
/// failed with why it ended, the calls with the time they ran; nothing
/// keeps the throbber turning after.
#[test]
#[serial]
fn a_child_that_ends_settles_what_it_left_running() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-child-ends-settled");
        for (outcome, said) in [
            (AgentOutcome::Interrupted, "interrupted"),
            (AgentOutcome::Failed("quota".to_string()), "quota"),
            (AgentOutcome::Failed(String::new()), "agent finished"),
            (AgentOutcome::Completed, "agent finished"),
        ] {
            // The roster lists the child, so its thread outlasts its end.
            let mut ctx = chat_ctx();
            let tasks = supervisor();
            tasks.write().register(finished_agent(AGENT)).unwrap();
            ctx.supervisor = Some(Arc::clone(&tasks));
            let mut harness = Harness::for_ctx(&ctx);
            harness.app.sync_from_ctx(&mut ctx);
            started(&mut harness);
            child_tool(&mut harness, None, "call-s1", "execute_command");
            child_node(&mut harness, "plan", ChildNodeState::Started);
            child_tool(&mut harness, Some("plan"), "call-s2", "fs_read");
            open_thread(&mut harness);
            harness.draw();
            harness.app.frame_drawn();
            assert!(harness.app.frames.due_at().is_some());

            harness.clock.advance(Duration::from_secs(3));
            harness.app.handle_msg(UiMsg::AgentFinished {
                agent_id: AGENT.to_string(),
                outcome: outcome.clone(),
            });
            let rows = thread(&harness).rows();
            assert!(
                matches!(
                    &rows[0],
                    Cell::Tool { status: ToolStatus::Failed { elapsed, error }, .. }
                        if *elapsed == Duration::from_secs(3) && error == said
                ),
                "{outcome:?}"
            );
            assert!(
                matches!(
                    &node_calls(&rows[1], "plan")[0].status,
                    Some(ToolStatus::Failed { error, .. }) if error == said
                ),
                "{outcome:?}"
            );
            assert!(
                matches!(
                    &rows[1],
                    Cell::Node { row, .. } if row.status == NodeStatus::Failed(said.to_string())
                ),
                "{outcome:?}"
            );
            let frame = harness.draw();
            assert!(frame.contains(&format!("3s  failed: {said}")), "{frame}");
            harness.app.frame_drawn();
            assert_eq!(harness.app.frames.due_at(), None, "{outcome:?}");
        }
    });
}

/// A child's output lands in the tail of the call it belongs to, folded
/// or not.
#[test]
fn a_childs_output_reaches_its_calls_tail() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_node(&mut harness, "plan", ChildNodeState::Started);
    child_tool(&mut harness, Some("plan"), "call-o1", "execute_command");
    harness.app.handle_msg(UiMsg::ChildToolOutput {
        agent_id: AGENT.to_string(),
        node: Some("plan".to_string()),
        call_id: "call-o1".to_string(),
        chunk: b"compiled\n".to_vec(),
    });
    let calls = node_calls(&thread(&harness).rows()[0], "plan");
    assert_eq!(calls[0].tail.lines, ["compiled"]);
    assert_eq!(
        harness.app.child_live.full_output_bytes(),
        "compiled\n".len()
    );
}

/// Events of an agent the UI never saw start, such as an agent node,
/// open no thread.
#[test]
fn events_of_an_unstarted_agent_open_no_thread() {
    let mut harness = Harness::standalone(80, 24);
    child_tool(&mut harness, None, "call-u1", "fs_read");
    child_node(&mut harness, "plan", ChildNodeState::Started);
    assert!(harness.app.child_live.by_agent(AGENT).is_none());
}

/// A finished child the roster no longer lists is forgotten; a running
/// one is kept although no roster lists it yet.
#[test]
fn a_finished_unlisted_child_is_forgotten() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, None, "call-f1", "fs_read");
    harness.app.handle_msg(UiMsg::AgentStarted {
        agent_id: "agent_other_7a8b".to_string(),
        name: "other".to_string(),
        session_id: None,
        parent_agent_id: None,
        parent_session_id: None,
    });
    assert!(harness.app.child_live.by_agent(AGENT).is_some());

    harness.app.handle_msg(UiMsg::AgentFinished {
        agent_id: AGENT.to_string(),
        outcome: AgentOutcome::Completed,
    });
    assert!(harness.app.child_live.by_agent(AGENT).is_none());
    assert!(harness.app.child_live.by_session("sess_5d6e").is_none());
    assert!(
        harness
            .app
            .child_live
            .by_agent("agent_other_7a8b")
            .is_some()
    );
}

#[test]
fn a_child_keeps_only_its_newest_rows() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    for n in 0..=CHILD_ROW_LIMIT {
        child_tool(&mut harness, None, &format!("call-{n}"), "fs_read");
    }
    let rows = thread(&harness).rows();
    assert_eq!(rows.len(), CHILD_ROW_LIMIT);
    assert!(matches!(&rows[0], Cell::Tool { call_id, .. } if call_id == "call-1"));
}

/// Opens the started child's thread with no read of its session yet.
fn open_thread(harness: &mut Harness) {
    open_thread_of(harness, "sess_5d6e", "planner");
}

fn open_thread_of(harness: &mut Harness, session_id: &str, agent: &str) {
    harness.app.open_pager(Pager::child(
        session_id.to_string(),
        agent.to_string(),
        PathBuf::from(format!("/nonexistent/{session_id}.yaml")),
    ));
}

/// A call the child starts while its thread is open shows in the next
/// frame, with no flush of its session, and its finish turns it ok.
/// The throbber turns while the call runs, and the frames stop after.
#[test]
fn an_open_thread_shows_a_childs_call_at_once_and_its_finish() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    open_thread(&mut harness);
    harness.render();
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);

    child_tool(&mut harness, None, "call-v1", "fs_read");
    assert!(harness.app.frames.due_at().is_some());
    let frame = harness.draw();
    assert!(
        frame.contains(&format!(
            "\u{25B8} fs_read({{\"path\":\"src/lib.rs\"}})  {} running 0s",
            SPINNER_FRAMES[0]
        )),
        "{frame}"
    );
    assert!(harness.app.take_control_requests().is_empty());
    harness.app.frame_drawn();
    assert_eq!(
        harness.app.frames.due_at(),
        Some(harness.clock.now() + THROBBER_INTERVAL)
    );
    harness.clock.advance(THROBBER_INTERVAL);
    let frame = harness.draw();
    assert!(
        frame.contains(&format!("  {} running 0s", SPINNER_FRAMES[1])),
        "{frame}"
    );

    child_tool_done(&mut harness, None, "call-v1", true);
    let frame = harness.draw();
    assert!(frame.contains("})  0s  ok"), "{frame}");
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);
}

/// A thread on show from its end keeps its newest row in sight as the
/// child's calls pile up past the screen.
#[test]
fn an_open_thread_at_its_end_follows_new_calls() {
    let mut harness = Harness::standalone(80, 12);
    started(&mut harness);
    open_thread(&mut harness);
    harness.draw();
    for n in 0..20 {
        child_tool(
            &mut harness,
            None,
            &format!("call-{n}"),
            &format!("tool_{n:02}"),
        );
        harness.draw();
    }
    let frame = harness.draw();
    assert!(frame.contains("tool_19("), "{frame}");
    assert!(!frame.contains("tool_00("), "{frame}");
}

/// While a call of the child runs, every frame drops the thread's layout
/// so the throbber is drawn anew; a click landing before the next frame
/// still finds the row it was aimed at and opens it.
#[test]
fn a_click_between_frames_of_a_running_thread_still_opens_the_row() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, None, "call-c1", "execute_command");
    harness.app.handle_msg(UiMsg::ChildToolOutput {
        agent_id: AGENT.to_string(),
        node: None,
        call_id: "call-c1".to_string(),
        chunk: b"compiled c1\n".to_vec(),
    });
    child_tool_done(&mut harness, None, "call-c1", true);
    child_tool(&mut harness, None, "call-c2", "fs_read");
    open_thread(&mut harness);
    let frame = harness.draw();
    assert!(!frame.contains("compiled c1"), "{frame}");
    let row = screen_row(&harness, "\u{25B8} execute_command(");
    harness.app.frame_drawn();
    click(&mut harness, (4, row));
    let frame = harness.draw();
    assert!(frame.contains("compiled c1"), "{frame}");
}

/// In a child's thread Ctrl+Up focuses the last foldable row, Enter and
/// a click open and close it; in the root thread the same keys do
/// nothing.
#[test]
fn the_fold_keys_work_in_a_child_thread_and_not_in_the_root_one() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, None, "call-k1", "execute_command");
    harness.app.handle_msg(UiMsg::ChildToolOutput {
        agent_id: AGENT.to_string(),
        node: None,
        call_id: "call-k1".to_string(),
        chunk: b"compiled k1\n".to_vec(),
    });
    child_tool_done(&mut harness, None, "call-k1", true);
    open_thread(&mut harness);
    assert!(!harness.draw().contains("compiled k1"));

    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    harness.press(KeyCode::Enter);
    assert!(harness.draw().contains("compiled k1"));
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    assert!(!frame.contains("compiled k1"), "{frame}");

    let row = screen_row(&harness, "\u{25B8} execute_command(");
    click(&mut harness, (4, row));
    assert!(harness.draw().contains("compiled k1"));

    harness.press(KeyCode::Char('q'));
    harness.app.begin_turn("work", false);
    harness.app.handle_msg(UiMsg::ToolStarted {
        call_id: "call-root".to_string(),
        name: "fs_read".to_string(),
        args: None,
    });
    press_ctrl(&mut harness, 't');
    let before = harness.draw();
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    harness.press(KeyCode::Enter);
    assert_eq!(harness.draw(), before);
    assert!(!harness.app.transcript.focused());
}

/// The whole output a child's row lays out when opened is freed once
/// the pager closes, and once another thread takes the child's place.
#[test]
fn leaving_a_child_thread_frees_what_its_rows_laid_out() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    child_tool(&mut harness, None, "call-r1", "execute_command");
    harness.app.handle_msg(UiMsg::ChildToolOutput {
        agent_id: AGENT.to_string(),
        node: None,
        call_id: "call-r1".to_string(),
        chunk: b"compiled r1\n".to_vec(),
    });
    child_tool_done(&mut harness, None, "call-r1", true);
    let laid_out = |harness: &mut Harness| {
        let thread = harness
            .app
            .child_live
            .by_session_mut("sess_5d6e")
            .expect("the started child has a thread");
        cells::any_full_output_laid_out(thread.rows_mut())
    };
    open_thread(&mut harness);
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    harness.press(KeyCode::Enter);
    assert!(harness.draw().contains("compiled r1"));
    assert!(laid_out(&mut harness));
    harness.press(KeyCode::Char('q'));
    assert!(harness.app.pager().is_none());
    assert!(!laid_out(&mut harness));

    open_thread(&mut harness);
    assert!(harness.draw().contains("compiled r1"), "the row closed");
    assert!(laid_out(&mut harness));
    harness.app.open_pager(Pager::root());
    assert!(!laid_out(&mut harness));
}

/// With no turn running and a child-session root that does not list it,
/// the thread picker still lists a finished child the roster keeps,
/// known from its start.
#[test]
#[serial]
fn the_picker_lists_a_finished_child_known_only_from_its_start() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-picker-live-child");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 16 }));
        let tasks = supervisor();
        tasks.write().register(finished_agent(AGENT)).unwrap();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        started(&mut harness);
        harness.app.handle_msg(UiMsg::AgentFinished {
            agent_id: AGENT.to_string(),
            outcome: AgentOutcome::Completed,
        });

        press_ctrl(&mut harness, 't');
        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        assert!(frame.contains("planner  completed"), "{frame}");
        assert!(frame.contains("sess_5d6e"), "{frame}");
        assert!(!frame.contains("No child sessions yet"), "{frame}");
    });
}

/// With no turn running, `t` in the tasks pop-up and `.threads` both open
/// the thread picker straight away, listing a finished child. Leaving the
/// picker opened from the pop-up goes straight back to the pop-up.
#[test]
#[serial]
fn t_in_the_tasks_popup_and_dot_threads_open_the_picker_with_a_finished_child() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-picker-direct");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 17 }));
        let tasks = supervisor();
        tasks.write().register(finished_agent(AGENT)).unwrap();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        started(&mut harness);
        harness.app.handle_msg(UiMsg::AgentFinished {
            agent_id: AGENT.to_string(),
            outcome: AgentOutcome::Completed,
        });

        harness.app.handle_key(alt(KeyCode::Char('t')));
        harness.draw();
        harness.press(KeyCode::Char('t'));
        let frame = harness.draw();
        assert!(frame.contains("Enter/o open  q/Esc back"), "{frame}");
        assert!(frame.contains("planner  completed"), "{frame}");
        harness.press(KeyCode::Esc);
        assert!(
            harness.app.roster().is_some(),
            "the pop-up did not come back"
        );
        harness.press(KeyCode::Esc);
        assert!(harness.app.overlay.is_none());

        harness.type_text(".threads");
        assert_eq!(harness.press(KeyCode::Enter), None);
        assert_eq!(harness.app.composer_text(), "");
        let frame = harness.draw();
        assert!(frame.contains("Enter/o open  q/Esc back"), "{frame}");
        assert!(frame.contains("planner  completed"), "{frame}");
    });
}

/// With no child-session root there is no file to open a child from, so
/// the picker does not offer one known only from its start.
#[test]
fn without_a_child_root_the_picker_leaves_out_a_child_known_only_from_its_start() {
    let mut harness = Harness::standalone(80, 24);
    started(&mut harness);
    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Tab);
    let frame = harness.draw();
    assert!(!frame.contains("sess_5d6e"), "{frame}");
    assert!(frame.contains("No child sessions yet"), "{frame}");
}

fn agent_rows(harness: &Harness) -> Vec<&str> {
    harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Agent { agent_id, .. } => Some(agent_id.as_str()),
            _ => None,
        })
        .collect()
}

/// A grandchild's and a great-grandchild's calls show live in their own
/// threads and turn ok when they finish; only the direct child has a row
/// in the main transcript, and a deeper agent's end leaves it alone.
#[test]
fn nested_agents_stream_their_calls_into_their_own_threads() {
    let mut harness = Harness::standalone(80, 24);
    started_nested(&mut harness);
    assert_eq!(agent_rows(&harness), [AGENT]);
    assert_eq!(
        harness.app.child_live.ancestry(GREAT_GRANDCHILD),
        [AGENT, GRANDCHILD]
    );
    assert!(harness.app.child_live.ancestry(AGENT).is_empty());

    for (agent_id, session_id, name) in [
        (GRANDCHILD, "sess_9c0d", "coder"),
        (GREAT_GRANDCHILD, "sess_3f4a", "tester"),
    ] {
        open_thread_of(&mut harness, session_id, name);
        harness.render();
        harness.app.frame_drawn();
        child_tool_of(&mut harness, agent_id, None, "call-n1", "fs_read");
        assert!(harness.app.frames.due_at().is_some(), "{agent_id}");
        let frame = harness.draw();
        assert!(
            SPINNER_FRAMES
                .iter()
                .any(|spinner| frame.contains(&format!("}})  {spinner} running 0s"))),
            "{agent_id}: {frame}"
        );
        child_tool_done_of(&mut harness, agent_id, None, "call-n1", true);
        let frame = harness.draw();
        assert!(frame.contains("})  0s  ok"), "{agent_id}: {frame}");
        harness.press(KeyCode::Char('q'));
        assert!(harness.app.pager().is_none(), "{agent_id}");
    }

    harness.app.handle_msg(UiMsg::AgentFinished {
        agent_id: GREAT_GRANDCHILD.to_string(),
        outcome: AgentOutcome::Completed,
    });
    assert_eq!(agent_rows(&harness), [AGENT]);
    assert!(matches!(
        harness
            .app
            .transcript
            .cells()
            .iter()
            .find(|cell| matches!(cell, Cell::Agent { .. })),
        Some(Cell::Agent {
            row: TaskRow {
                status: AgentStatus::Running { .. },
                ..
            },
            ..
        })
    ));
}

/// A grandchild's thread opened, closed and opened again, each time with
/// its saved session read back, draws its call once.
#[test]
#[serial]
fn a_reopened_grandchild_thread_draws_its_call_once() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-grandchild-reopened");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 19 }));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        started_nested(&mut harness);
        child_tool_of(&mut harness, GRANDCHILD, None, "call-g1", "fs_read");
        child_tool_done_of(&mut harness, GRANDCHILD, None, "call-g1", true);

        for pass in 0..2 {
            harness
                .app
                .open_child("sess_9c0d".to_string(), "coder".to_string());
            let Some(ControlRequest::LoadChild {
                session_id,
                generation,
                ..
            }) = harness.app.take_control_requests().pop()
            else {
                panic!("opening the grandchild asks for a read");
            };
            harness.app.handle_msg(UiMsg::ChildLoaded {
                session_id,
                generation,
                result: Ok(vec![ChildEntry::Tool {
                    call_id: "call-g1".to_string(),
                    name: "fs_read".to_string(),
                    args: "{\"path\":\"src/lib.rs\"}".to_string(),
                    output: "fn main() {}\n".to_string(),
                }]),
            });
            let frame = harness.draw();
            assert_eq!(frame.matches("fs_read(").count(), 1, "pass {pass}: {frame}");
            harness.press(KeyCode::Char('q'));
        }
    });
}

/// With a child root that lists none of them, the picker nests a live
/// grandchild under its parent, ahead of the parent's later sibling.
#[test]
#[serial]
fn the_picker_nests_a_live_grandchild_under_its_parent() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-picker-grandchild");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 20 }));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        started(&mut harness);
        started_as(&mut harness, "agent_other_7a8b", "other", "sess_7a8b", None);
        started_as(
            &mut harness,
            GRANDCHILD,
            "coder",
            "sess_9c0d",
            Some((AGENT, "sess_5d6e")),
        );

        press_ctrl(&mut harness, 't');
        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        let at = |label: &str| {
            frame
                .find(label)
                .unwrap_or_else(|| panic!("no {label} row: {frame}"))
        };
        assert!(
            at("\u{25BE} planner  running") < at("      coder  running"),
            "{frame}"
        );
        assert!(
            at("      coder  running") < at("    other  running"),
            "{frame}"
        );
    });
}

fn nested_live() -> ChildLive {
    let mut live = ChildLive::default();
    for (agent_id, session_id, parent) in [
        (AGENT, "sess_5d6e", None),
        (GRANDCHILD, "sess_9c0d", Some((AGENT, "sess_5d6e"))),
        (
            GREAT_GRANDCHILD,
            "sess_3f4a",
            Some((GRANDCHILD, "sess_9c0d")),
        ),
    ] {
        live.agent_started(
            agent_id.to_string(),
            String::new(),
            Some(session_id.to_string()),
            parent.map(|(agent, _): (&str, &str)| agent.to_string()),
            parent.map(|(_, session): (&str, &str)| session.to_string()),
            chrono::Utc::now(),
        );
    }
    live
}

/// A finished deeper agent outlives the roster's list while an ancestor
/// runs or is listed, and goes once neither holds.
#[test]
fn a_finished_grandchild_lives_while_an_ancestor_is_running_or_listed() {
    let mut live = nested_live();
    let now = Instant::now();
    for agent_id in [GREAT_GRANDCHILD, GRANDCHILD] {
        live.agent_finished(agent_id, &AgentOutcome::Completed, now);
    }
    live.retain_listed(|_| false);
    assert!(live.by_agent(GREAT_GRANDCHILD).is_some());

    live.agent_finished(AGENT, &AgentOutcome::Completed, now);
    live.retain_listed(|id| id == AGENT);
    for agent_id in [AGENT, GRANDCHILD, GREAT_GRANDCHILD] {
        assert!(live.by_agent(agent_id).is_some(), "{agent_id}");
    }

    live.retain_listed(|_| false);
    for agent_id in [AGENT, GRANDCHILD, GREAT_GRANDCHILD] {
        assert!(live.by_agent(agent_id).is_none(), "{agent_id}");
    }
    assert!(live.by_session("sess_9c0d").is_none());
}

/// The parent links read back by agent and by session, and a loop in
/// them does not hang the ancestry walk.
#[test]
fn ancestry_follows_parents_and_stops_at_a_loop() {
    let mut live = nested_live();
    assert_eq!(live.parent(GREAT_GRANDCHILD), Some(GRANDCHILD));
    assert_eq!(live.parent_of_session("sess_3f4a"), Some("sess_9c0d"));
    assert_eq!(live.parent_of_session("sess_5d6e"), None);

    live.agent_started(
        AGENT.to_string(),
        String::new(),
        Some("sess_5d6e".to_string()),
        Some(GREAT_GRANDCHILD.to_string()),
        Some("sess_3f4a".to_string()),
        chrono::Utc::now(),
    );
    assert_eq!(live.ancestry(GREAT_GRANDCHILD), [AGENT, GRANDCHILD]);
}

/// A harness with a child root and the nested children started, the
/// threads pop-up open on the root thread.
fn nested_picker(start: u64) -> Harness {
    let mut harness = nested_harness(start);
    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Tab);
    harness
}

/// A harness with a child root and the nested children started, on the
/// main screen.
fn nested_harness(start: u64) -> Harness {
    let mut ctx = chat_ctx();
    ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start }));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    started_nested(&mut harness);
    harness
}

fn overlay_kind(harness: &Harness) -> Option<OverlayKind> {
    harness.app.overlay.as_ref().map(Overlay::kind)
}

/// A screen the threads pop-up opens over: its name, how it is opened
/// with the pop-up over it, and the overlay it leaves up once the pop-up
/// goes.
type ThreadsOrigin = (&'static str, fn(&mut Harness), Option<OverlayKind>);

fn threads_origins() -> [ThreadsOrigin; 3] {
    [
        (
            "the main screen",
            |harness| {
                harness.app.handle_key(alt(KeyCode::Char('s')));
            },
            None,
        ),
        (
            "the transcript view",
            |harness| {
                press_ctrl(harness, 't');
                harness.press(KeyCode::Tab);
            },
            Some(OverlayKind::Pager(PagerMode::Browse)),
        ),
        (
            "the tasks pop-up",
            |harness| {
                harness.app.handle_key(alt(KeyCode::Char('t')));
                harness.press(KeyCode::Char('t'));
            },
            Some(OverlayKind::Tasks),
        ),
    ]
}

/// Each of the threads pop-up's close keys takes it back to the screen it
/// was opened over, with nothing of the pop-up left on screen.
#[test]
#[serial]
fn every_close_key_takes_the_threads_popup_back_to_where_it_was_opened() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-origin-close");
        let close_keys = [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            alt(KeyCode::Char('q')),
            ctrl(KeyCode::Char('c')),
        ];
        for (origin, open, kind) in threads_origins() {
            for key in close_keys {
                let mut harness = nested_harness(23);
                open(&mut harness);
                let frame = harness.draw();
                assert_eq!(
                    overlay_kind(&harness),
                    Some(OverlayKind::Threads),
                    "{origin}"
                );
                assert!(
                    frame.contains("Enter/o open  q/Esc back"),
                    "{origin}: {frame}"
                );
                harness.app.handle_key(key);
                assert_eq!(overlay_kind(&harness), kind, "{origin}, {key:?}");
                let frame = harness.draw();
                assert!(
                    !frame.contains("Enter/o open  q/Esc back"),
                    "{origin}, {key:?}: {frame}"
                );
                assert_eq!(harness.app.composer_text(), "", "{origin}, {key:?}");
            }
        }
    });
}

fn threads_highlight(harness: &Harness) -> &str {
    match &harness.app.overlay {
        Some(Overlay::Threads(threads)) => threads.highlight(),
        _ => panic!("the threads pop-up is not open"),
    }
}

/// A thread opened from the threads pop-up is opened over it, and q or
/// Esc on the thread gives the pop-up back on the thread it was opened
/// on. A further q or Esc goes back to the screen the pop-up was opened
/// over.
#[test]
#[serial]
fn a_thread_opened_from_the_threads_popup_goes_back_to_where_the_popup_was_opened() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-origin-thread");
        for back in [KeyCode::Esc, KeyCode::Char('q')] {
            for (origin, open, kind) in threads_origins() {
                let mut harness = nested_harness(24);
                open(&mut harness);
                harness.press(KeyCode::Down);
                let chosen = threads_highlight(&harness).to_string();
                harness.press(KeyCode::Enter);
                assert_eq!(
                    harness.app.pager().and_then(Pager::child_session),
                    Some("sess_5d6e"),
                    "{origin}"
                );
                let top = title(&mut harness);
                assert!(top.contains("Thread: main > planner"), "{origin}: {top}");
                assert!(!top.contains("Enter/o open  q/Esc back"), "{origin}: {top}");

                harness.press(back);
                assert_eq!(
                    overlay_kind(&harness),
                    Some(OverlayKind::Threads),
                    "{origin}, {back:?}"
                );
                assert_eq!(threads_highlight(&harness), chosen, "{origin}, {back:?}");
                let frame = harness.draw();
                assert!(
                    frame.contains("Enter/o open  q/Esc back"),
                    "{origin}, {back:?}: {frame}"
                );
                assert!(
                    !frame.contains("(read-only)"),
                    "{origin}, {back:?}: {frame}"
                );

                harness.press(back);
                assert_eq!(overlay_kind(&harness), kind, "{origin}, {back:?}");
                let frame = harness.draw();
                assert!(
                    !frame.contains("Enter/o open  q/Esc back"),
                    "{origin}, {back:?}: {frame}"
                );
            }
        }
    });
}

/// The threads pop-up given back by leaving a thread chosen from it keeps
/// its folds and its highlight, even on a thread a fold hides it under.
#[test]
#[serial]
fn the_threads_popup_given_back_by_a_thread_keeps_its_folds_and_highlight() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-return-folds");
        let mut harness = nested_harness(29);
        harness.app.handle_key(alt(KeyCode::Char('s')));
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Char(' '));
        let chosen = threads_highlight(&harness).to_string();
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
        assert!(!frame.contains("tester  running"), "{frame}");
        harness.press(KeyCode::Enter);
        assert_eq!(
            harness.app.pager().and_then(Pager::child_session),
            Some("sess_9c0d")
        );

        harness.press(KeyCode::Esc);
        assert_eq!(threads_highlight(&harness), chosen);
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
        assert!(!frame.contains("tester  running"), "{frame}");
        harness.press(KeyCode::Up);
        assert_ne!(threads_highlight(&harness), chosen);
    });
}

/// A thread opened by any other way than the threads pop-up goes back to
/// what it was opened over with no pop-up given back.
#[test]
#[serial]
fn a_thread_not_opened_from_the_threads_popup_gives_no_popup_back() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-other-route");
        let mut harness = nested_harness(30);
        open_thread(&mut harness);
        harness.press(KeyCode::Esc);
        assert_eq!(overlay_kind(&harness), None);
        assert!(harness.app.overlay_stack.is_empty());

        press_ctrl(&mut harness, 't');
        harness.press(KeyCode::Char('q'));
        assert_eq!(overlay_kind(&harness), None);
        assert!(harness.app.overlay_stack.is_empty());

        harness.app.handle_key(alt(KeyCode::Char('s')));
        harness.press(KeyCode::Esc);
        open_thread(&mut harness);
        harness.press(KeyCode::Esc);
        assert_eq!(overlay_kind(&harness), None);
        let frame = harness.draw();
        assert!(!frame.contains("Enter/o open  q/Esc back"), "{frame}");
    });
}

/// A thread opened from the threads pop-up over another child's thread
/// takes that thread's place, and the pop-up it was chosen from takes
/// the place of the one that thread was chosen from, so going thread to
/// thread keeps one pop-up and one pager over the origin. Esc gives back
/// the pop-up on the last thread chosen, and Esc again the origin.
#[test]
#[serial]
fn going_thread_to_thread_keeps_one_pager_over_the_popups_origin() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-origin-chain");
        for (origin, open, kind) in threads_origins() {
            let mut harness = nested_harness(25);
            open(&mut harness);
            let origin_depth = harness.app.overlay_stack.len();
            harness.press(KeyCode::Down);
            harness.press(KeyCode::Enter);
            let mut chosen = String::new();
            for _ in 0..3 {
                harness.press(KeyCode::Tab);
                harness.press(KeyCode::Right);
                harness.press(KeyCode::Char('l'));
                chosen = threads_highlight(&harness).to_string();
                harness.press(KeyCode::Enter);
                let on_show = harness.app.pager().and_then(Pager::child_session);
                assert!(
                    on_show.is_some_and(|session_id| session_id != "sess_5d6e"),
                    "{origin}: {on_show:?}"
                );
                assert_eq!(
                    harness.app.overlay_stack.len(),
                    origin_depth + 1,
                    "{origin}"
                );
                assert!(
                    matches!(harness.app.overlay_stack.last(), Some(Overlay::Threads(_))),
                    "{origin}"
                );
            }
            harness.press(KeyCode::Esc);
            assert_eq!(threads_highlight(&harness), chosen, "{origin}");
            harness.press(KeyCode::Esc);
            assert_eq!(overlay_kind(&harness), kind, "{origin}");
        }
    });
}

/// The root thread chosen from the threads pop-up over the transcript
/// view is that view, not a second one over it.
#[test]
#[serial]
fn the_root_thread_chosen_over_the_transcript_view_is_that_view() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-origin-root");
        let mut harness = nested_picker(26);
        harness.press(KeyCode::Enter);
        assert!(harness.app.pager().is_some_and(Pager::shows_root));
        assert!(harness.app.overlay_stack.is_empty());
        harness.press(KeyCode::Esc);
        assert_eq!(overlay_kind(&harness), None);
    });
}

/// The root thread chosen from a child's thread opened over the
/// transcript view goes back to that view, so one Esc reaches the main
/// screen.
#[test]
#[serial]
fn the_root_thread_chosen_from_a_child_over_the_transcript_view_is_that_view() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-origin-child-root");
        let mut harness = nested_picker(27);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Enter);
        assert!(harness.app.pager().is_some_and(|pager| !pager.shows_root()));
        assert!(matches!(
            harness.app.overlay_stack.as_slice(),
            [Overlay::Pager(origin), Overlay::Threads(_)] if origin.shows_root()
        ));

        harness.press(KeyCode::Tab);
        harness.press(KeyCode::Up);
        harness.press(KeyCode::Enter);
        assert!(harness.app.pager().is_some_and(Pager::shows_root));
        assert!(harness.app.overlay_stack.is_empty());
        harness.press(KeyCode::Esc);
        assert_eq!(overlay_kind(&harness), None);
        assert!(harness.app.overlay_stack.is_empty());
    });
}

/// The threads pop-up is listed again on every frame, so a running
/// thread's run time goes on counting while the pop-up stays open, with
/// the highlight left where it was.
#[test]
#[serial]
fn an_open_threads_popup_keeps_counting_a_running_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-threads-ticking");
        let mut harness = nested_harness(28);
        harness.app.handle_key(alt(KeyCode::Char('s')));
        harness.press(KeyCode::Down);
        let highlight = |harness: &Harness| match &harness.app.overlay {
            Some(Overlay::Threads(threads)) => threads.highlight().to_string(),
            _ => panic!("the threads pop-up is not open"),
        };
        let before = harness.draw();
        let chosen = highlight(&harness);
        assert!(!before.contains("2m 5s"), "{before}");

        harness.clock.advance(Duration::from_secs(125));
        let after = harness.draw();
        assert!(after.contains("2m 5s"), "{after}");
        assert_eq!(highlight(&harness), chosen);
    });
}

fn title(harness: &mut Harness) -> String {
    harness
        .draw()
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Right and l step down to a thread three levels deep, which Enter
/// opens under its path. Left and h step back up and fold, Space folds
/// and unfolds, and the folds outlast the pop-up closing and the thread
/// changing; Enter on a hidden thread opens the folded one hiding it.
/// Over a child's thread with nothing running and no turn, the open
/// threads pop-up still asks for its next tick, so its times and states
/// move.
#[test]
#[serial]
fn the_threads_popup_over_an_idle_child_thread_keeps_ticking() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-tree-tick");
        let mut harness = nested_picker(23);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Char('o'));
        assert!(harness.app.pager().and_then(Pager::child_session).is_some());
        harness.press(KeyCode::Tab);
        assert_eq!(overlay_kind(&harness), Some(OverlayKind::Threads));
        harness.draw();
        harness.app.frame_drawn();
        assert_eq!(
            harness.app.frames.due_at(),
            Some(harness.clock.now() + STATUS_TICK)
        );
    });
}

/// `o` opens the highlighted thread, as Enter does and as `o` does in
/// the tasks pop-up.
#[test]
#[serial]
fn o_in_the_thread_popup_opens_the_highlighted_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-tree-o");
        let mut harness = nested_picker(21);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Char('o'));
        assert_eq!(
            harness.app.pager().and_then(Pager::child_session),
            Some("sess_3f4a")
        );
    });
}

#[test]
#[serial]
fn the_thread_popup_keys_fold_step_and_open_a_thread_three_levels_down() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-tree-keys");
        let mut harness = nested_picker(21);
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Char('l'));
        harness.press(KeyCode::Right);
        harness.press(KeyCode::Char('l'));
        harness.press(KeyCode::Enter);
        assert_eq!(
            harness.app.pager().and_then(Pager::child_session),
            Some("sess_3f4a")
        );
        let top = title(&mut harness);
        assert!(
            top.contains("Thread: main > planner > coder > tester (read-only) sess_3f4a"),
            "{top}"
        );

        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        assert_eq!(
            frame.lines().next(),
            Some(
                "\"Thread: main > planner > coder > tester (read-only) sess_3f4a              1-2/2\""
            ),
            "{frame}"
        );
        // The children start on the real clock, so the start time and
        // the elapsed seconds are folded to fixed texts.
        let filters = vec![(r"\d\d:\d\d:\d\d", "HH:MM:SS"), (r"\b\d+s\b", "Ns")];
        insta::with_settings!({ filters => filters }, {
            insta::assert_snapshot!("threads_popup_over_nested_thread_80x24", frame);
            harness.resize(40, 20);
            insta::assert_snapshot!("threads_popup_over_nested_thread_40x20", harness.draw());
        });
        harness.resize(80, 24);
        harness.press(KeyCode::Char('h'));
        harness.press(KeyCode::Left);
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
        assert!(!frame.contains("tester  running"), "{frame}");
        harness.press(KeyCode::Char('h'));
        harness.press(KeyCode::Char(' '));
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} planner"), "{frame}");
        assert!(!frame.contains("coder  running"), "{frame}");
        harness.press(KeyCode::Char(' '));
        harness.press(KeyCode::Esc);
        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        assert!(frame.contains("\u{25BE} planner"), "{frame}");
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
        assert!(!frame.contains("tester  running"), "{frame}");

        harness.press(KeyCode::Enter);
        assert_eq!(
            harness.app.pager().and_then(Pager::child_session),
            Some("sess_9c0d")
        );
        let top = title(&mut harness);
        assert!(
            top.contains("Thread: main > planner > coder (read-only)"),
            "{top}"
        );
        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
    });
}

/// Where `needle` starts on screen.
fn screen_at(harness: &Harness, needle: &str) -> (u16, u16) {
    let buffer = harness.terminal.backend().buffer();
    for y in 0..buffer.area.height {
        let symbols: Vec<&str> = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        let text: String = symbols.concat();
        if let Some(at) = text.find(needle) {
            let x = symbols
                .iter()
                .scan(0, |end, symbol| {
                    *end += symbol.len();
                    Some(*end)
                })
                .position(|end| end > at)
                .unwrap();
            return (u16::try_from(x).unwrap(), y);
        }
    }
    panic!("{needle:?} is not on screen:\n{buffer:?}");
}

fn click(harness: &mut Harness, (column, row): (u16, u16)) {
    for button in [MouseEventKind::Down, MouseEventKind::Up] {
        harness.app.handle_input(TermInput::Mouse(MouseEvent {
            kind: button(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }
}

/// A click on a thread's fold arrow folds it; a click on a row's name
/// highlights the row, which Enter then opens.
#[test]
#[serial]
fn a_click_folds_at_the_arrow_and_highlights_elsewhere_on_the_row() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-tree-clicks");
        let mut harness = nested_picker(22);
        harness.draw();
        let arrow = screen_at(&harness, "\u{25BE} coder");
        click(&mut harness, arrow);
        let frame = harness.draw();
        assert!(frame.contains("\u{25B8} coder"), "{frame}");
        assert!(!frame.contains("tester  running"), "{frame}");
        let (column, row) = screen_at(&harness, "coder  running");
        click(&mut harness, (column + 2, row));
        let frame = harness.draw();
        assert!(
            frame.contains("\u{25B8} coder"),
            "a click on the name folded: {frame}"
        );
        harness.press(KeyCode::Enter);
        assert_eq!(
            harness.app.pager().and_then(Pager::child_session),
            Some("sess_9c0d")
        );
    });
}

/// Thirty lines, more than a folded row's tail shows.
fn long_output() -> String {
    (0..30).map(|n| format!("out-line-{n:02}\n")).collect()
}

/// Calls `call-x1` of `agent_id` and ends it ok, under graph node `node`
/// when that is given. A call that `prints` streams `long_output` as it
/// runs; one that does not, like a built-in tool, leaves its output to
/// the saved session.
fn long_call(harness: &mut Harness, agent_id: &str, node: Option<&str>, prints: bool) {
    child_tool_of(harness, agent_id, node, "call-x1", "execute_command");
    if prints {
        harness.app.handle_msg(UiMsg::ChildToolOutput {
            agent_id: agent_id.to_string(),
            node: node.map(str::to_string),
            call_id: "call-x1".to_string(),
            chunk: long_output().into_bytes(),
        });
    }
    child_tool_done_of(harness, agent_id, node, "call-x1", true);
}

/// Opens a child's thread as the thread pop-up does and gives it a read
/// of its saved session holding `call-x1` with `long_output`.
fn open_saved(harness: &mut Harness, session_id: &str, agent: &str) {
    open_with_entries(
        harness,
        session_id,
        agent,
        vec![
            ChildEntry::User("build it".to_string()),
            ChildEntry::Tool {
                call_id: "call-x1".to_string(),
                name: "execute_command".to_string(),
                args: "{\"path\":\"src/lib.rs\"}".to_string(),
                output: long_output(),
            },
        ],
    );
}

/// Opens a child's thread as the thread pop-up does and gives it a read
/// of its saved session holding `entries`.
fn open_with_entries(
    harness: &mut Harness,
    session_id: &str,
    agent: &str,
    entries: Vec<ChildEntry>,
) {
    harness
        .app
        .open_child(session_id.to_string(), agent.to_string());
    let Some(ControlRequest::LoadChild {
        session_id,
        generation,
        ..
    }) = harness.app.take_control_requests().pop()
    else {
        panic!("opening the child asks for a read");
    };
    harness.app.handle_msg(UiMsg::ChildLoaded {
        session_id,
        generation,
        result: Ok(entries),
    });
}

/// Every page of the thread on show, from its top.
fn whole_thread(harness: &mut Harness) -> String {
    harness.press(KeyCode::Home);
    let mut seen = String::new();
    for _ in 0..6 {
        seen.push_str(&harness.draw());
        harness.press(KeyCode::PageDown);
    }
    harness.press(KeyCode::Home);
    seen
}

fn shows_every_line(text: &str) -> bool {
    (0..30).all(|n| text.contains(&format!("out-line-{n:02}")))
}

/// The only foldable row of the thread on show, whose header follows its
/// arrow with `header`: Ctrl+Down and Ctrl+Up focus it, Enter opens it
/// on its whole output and closes it, and a click opens it.
fn assert_the_row_folds(harness: &mut Harness, header: &str) {
    let folded = format!("{}{header}", cells::COLLAPSED_ARROW);
    let open = format!("{}{header}", cells::EXPANDED_ARROW);
    let thread = whole_thread(harness);
    assert!(!thread.contains("out-line-00"), "{thread}");

    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
    harness.draw();
    assert!(row_modifier(harness, &folded).contains(Modifier::REVERSED));
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    harness.draw();
    assert!(row_modifier(harness, &folded).contains(Modifier::REVERSED));

    harness.press(KeyCode::Enter);
    let thread = whole_thread(harness);
    assert!(shows_every_line(&thread), "{thread}");
    harness.draw();
    assert!(row_modifier(harness, &open).contains(Modifier::REVERSED));
    harness.press(KeyCode::Enter);
    let thread = whole_thread(harness);
    assert!(!thread.contains("out-line-00"), "{thread}");

    harness.draw();
    let row = screen_row(harness, &folded);
    click(harness, (4, row));
    let thread = whole_thread(harness);
    assert!(shows_every_line(&thread), "{thread}");
}

fn thread_harness(start: u64) -> Harness {
    let mut ctx = chat_ctx();
    ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start }));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    started_nested(&mut harness);
    harness
}

/// A live row of a child's and of a grandchild's thread folds and opens
/// on its whole output, its call also in the saved session: the output
/// it printed as it ran, or the one saved when it printed nothing live.
#[test]
#[serial]
fn a_live_row_folds_in_a_child_and_a_grandchild_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-live-row-folds");
        for prints in [true, false] {
            for (agent_id, session_id, name) in [
                (AGENT, "sess_5d6e", "planner"),
                (GRANDCHILD, "sess_9c0d", "coder"),
            ] {
                let mut harness = thread_harness(31);
                long_call(&mut harness, agent_id, None, prints);
                open_saved(&mut harness, session_id, name);
                assert_the_row_folds(&mut harness, "execute_command(");
            }
        }
    });
}

/// A row read back from the saved session alone folds and opens the
/// same, in a child's and in a grandchild's thread.
#[test]
#[serial]
fn a_recorded_row_folds_in_a_child_and_a_grandchild_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-recorded-row-folds");
        for (session_id, name) in [("sess_5d6e", "planner"), ("sess_9c0d", "coder")] {
            let mut harness = thread_harness(32);
            open_saved(&mut harness, session_id, name);
            assert_the_row_folds(&mut harness, "execute_command(");
        }
    });
}

/// A finished child the roster does not list loses its live thread; its
/// saved rows still fold and open.
#[test]
#[serial]
fn a_finished_childs_saved_row_folds_once_its_live_thread_is_gone() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-pruned-row-folds");
        let mut harness = thread_harness(33);
        long_call(&mut harness, AGENT, None, false);
        for agent_id in [GREAT_GRANDCHILD, GRANDCHILD, AGENT] {
            harness.app.handle_msg(UiMsg::AgentFinished {
                agent_id: agent_id.to_string(),
                outcome: AgentOutcome::Completed,
            });
        }
        assert!(harness.app.child_live.by_agent(AGENT).is_none());
        open_saved(&mut harness, "sess_5d6e", "planner");
        assert_the_row_folds(&mut harness, "execute_command(");
    });
}

/// Starts graph node `plan` of the child and makes `calls` calls in it
/// that end ok, call `n` printing `node-out-<n>` as it runs when it
/// `prints`; the node then ends when it `ends`.
fn node_with_calls(harness: &mut Harness, calls: usize, prints: bool, ends: bool) {
    child_node(harness, "plan", ChildNodeState::Started);
    for n in 0..calls {
        let call_id = format!("call-n{n}");
        child_tool_of(harness, AGENT, Some("plan"), &call_id, "execute_command");
        if prints {
            harness.app.handle_msg(UiMsg::ChildToolOutput {
                agent_id: AGENT.to_string(),
                node: Some("plan".to_string()),
                call_id: call_id.clone(),
                chunk: format!("node-out-{n}\n").into_bytes(),
            });
        }
        child_tool_done_of(harness, AGENT, Some("plan"), &call_id, true);
    }
    if ends {
        child_node(
            harness,
            "plan",
            ChildNodeState::Completed {
                duration_ms: Some(10),
                route: None,
            },
        );
    }
}

/// Opens the child's thread and gives it a read of its saved session,
/// which holds the `calls` calls of `node_with_calls` with their output.
fn open_saved_node(harness: &mut Harness, calls: usize) {
    let mut entries = vec![ChildEntry::User("build it".to_string())];
    entries.extend((0..calls).map(|n| ChildEntry::Tool {
        call_id: format!("call-n{n}"),
        name: "execute_command".to_string(),
        args: "{\"path\":\"src/lib.rs\"}".to_string(),
        output: format!("node-out-{n}\n"),
    }));
    open_with_entries(harness, "sess_5d6e", "planner", entries);
}

/// Whether the thread on show draws the folded line of each of `calls`
/// calls under the node, or none of them; either way no call's output
/// shows anywhere in it. The lines are counted on the top frame alone,
/// where the node row is drawn whole, as pages may overlap.
fn node_shows(harness: &mut Harness, calls: usize) -> Option<bool> {
    let thread = whole_thread(harness);
    let output = (0..calls).any(|n| thread.contains(&format!("node-out-{n}")));
    let call_lines = harness
        .draw()
        .matches(&format!("{}execute_command(", cells::COLLAPSED_ARROW))
        .count();
    match (output, call_lines) {
        (false, 0) => Some(false),
        (false, lines) if lines == calls => Some(true),
        _ => None,
    }
}

/// The node row the thread on show starts with: open or folded, as its
/// arrow and its calls agree, with its count of calls in its header.
fn node_state(harness: &mut Harness, calls: usize) -> bool {
    let thread = whole_thread(harness);
    let count = if calls == 1 {
        "1 tool call".to_string()
    } else {
        format!("{calls} tool calls")
    };
    let header = thread
        .lines()
        .find(|line| line.contains("node plan"))
        .unwrap_or_else(|| panic!("no node row: {thread}"));
    assert!(header.contains(&count), "{thread}");
    let open = header.contains(cells::EXPANDED_ARROW.trim_end());
    assert_eq!(node_shows(harness, calls), Some(open), "{thread}");
    open
}

/// Each fold gesture on node `plan`, the only foldable row of the thread
/// on show, turns it over and then back, its calls hidden and shown with
/// it: Ctrl+Down and Enter, Ctrl+Up and Enter, a click on its arrow and
/// a click on its header.
fn assert_every_gesture_folds_the_node(harness: &mut Harness, calls: usize) {
    let start = node_state(harness, calls);
    let assert_open = |harness: &mut Harness, open: bool, after: &str| {
        let shows = node_shows(harness, calls);
        let thread = whole_thread(harness);
        assert_eq!(shows, Some(open), "after {after}: {thread}");
    };
    for key in [KeyCode::Down, KeyCode::Up] {
        harness
            .app
            .handle_key(KeyEvent::new(key, KeyModifiers::CONTROL));
        harness.press(KeyCode::Enter);
        assert_open(harness, !start, &format!("Ctrl+{key:?} and Enter"));
        harness.press(KeyCode::Enter);
        assert_open(harness, start, &format!("Ctrl+{key:?} and a second Enter"));
    }
    harness.draw();
    let (column, row) = screen_at(harness, "node plan");
    for (at, what) in [(column - 2, "its arrow"), (column + 2, "its header")] {
        for (open, which) in [(!start, "a click"), (start, "a second click")] {
            // Apart enough not to make a double click, which selects a word.
            harness.clock.advance(MULTI_CLICK * 2);
            harness.draw();
            click(harness, (at, row));
            assert_open(harness, open, &format!("{which} on {what}"));
        }
    }
}

/// A graph child's finished node row starts open with up to three calls
/// and folded with more, its header counting them, and every gesture
/// folds and opens it on a folded line per call, whether the calls
/// printed live or only saved their output.
#[test]
#[serial]
fn a_graph_childs_node_row_folds() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-node-row-folds");
        for prints in [true, false] {
            for (calls, open) in [(1, true), (3, true), (4, false)] {
                let mut harness = thread_harness(34);
                node_with_calls(&mut harness, calls, prints, true);
                open_saved_node(&mut harness, calls);
                assert_eq!(node_state(&mut harness, calls), open, "{calls} calls");
                assert_every_gesture_folds_the_node(&mut harness, calls);
            }
        }
    });
}

/// A running node row stays open whatever it has called, and folds once
/// it ends with more than three calls; a row the user folded or opened
/// while it ran is left as it was when it ends.
#[test]
#[serial]
fn a_running_node_row_stays_open_until_it_ends_unless_toggled() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-running-node-folds");
        let mut harness = thread_harness(38);
        node_with_calls(&mut harness, 4, true, false);
        open_saved_node(&mut harness, 4);
        assert!(node_state(&mut harness, 4));
        assert_every_gesture_folds_the_node(&mut harness, 4);
        child_node(
            &mut harness,
            "plan",
            ChildNodeState::Completed {
                duration_ms: Some(10),
                route: None,
            },
        );
        assert!(
            node_state(&mut harness, 4),
            "a toggled row folded on its end"
        );

        let mut harness = thread_harness(39);
        node_with_calls(&mut harness, 4, true, false);
        open_saved_node(&mut harness, 4);
        assert!(node_state(&mut harness, 4));
        child_node(
            &mut harness,
            "plan",
            ChildNodeState::Completed {
                duration_ms: Some(10),
                route: None,
            },
        );
        assert!(
            !node_state(&mut harness, 4),
            "an ended node with four calls did not fold"
        );
    });
}

/// Once a graph child the roster lists has finished, its thread is read
/// back from the saved session with its node rows kept: a node it left
/// running ends failed and folds past three calls as a completed one
/// does, and every gesture folds and opens it on its calls.
#[test]
#[serial]
fn a_finished_childs_node_row_folds_in_its_read_back_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-finished-node-folds");
        for (calls, ends, open) in [(4, true, false), (4, false, false), (2, false, true)] {
            let mut ctx = chat_ctx();
            ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 40 }));
            let tasks = supervisor();
            tasks.write().register(finished_agent(AGENT)).unwrap();
            ctx.supervisor = Some(Arc::clone(&tasks));
            let mut harness = Harness::for_ctx(&ctx);
            harness.app.sync_from_ctx(&mut ctx);
            started(&mut harness);
            node_with_calls(&mut harness, calls, false, ends);
            harness.app.handle_msg(UiMsg::AgentFinished {
                agent_id: AGENT.to_string(),
                outcome: AgentOutcome::Completed,
            });
            assert!(harness.app.child_live.by_agent(AGENT).is_some());
            open_saved_node(&mut harness, calls);
            assert_eq!(node_state(&mut harness, calls), open, "{calls} {ends}");
            assert_every_gesture_folds_the_node(&mut harness, calls);
        }
    });
}

/// A node row lives only in the live thread: a saved session has no node
/// in it, so once an unlisted finished child's live thread is dropped its
/// read-back thread has no node row, and any of the node's calls the
/// session holds show as tool rows of their own.
#[test]
#[serial]
fn a_dropped_childs_read_back_thread_has_no_node_rows() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-dropped-node");
        let mut harness = thread_harness(41);
        node_with_calls(&mut harness, 4, false, true);
        for agent_id in [GREAT_GRANDCHILD, GRANDCHILD, AGENT] {
            harness.app.handle_msg(UiMsg::AgentFinished {
                agent_id: agent_id.to_string(),
                outcome: AgentOutcome::Completed,
            });
        }
        assert!(harness.app.child_live.by_agent(AGENT).is_none());
        open_saved_node(&mut harness, 4);
        let thread = harness.draw();
        assert!(!thread.contains("node plan"), "{thread}");
        assert_eq!(
            thread
                .matches(&format!("{}execute_command(", cells::COLLAPSED_ARROW))
                .count(),
            4,
            "{thread}"
        );
    });
}

/// A finished node row with four calls, folded on its count of calls,
/// then open on a line per call with the first call open on its output.
#[test]
#[serial]
fn a_folded_node_row_draws_its_count_and_opens_on_its_calls() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-node-snapshot");
        let mut harness = thread_harness(42);
        node_with_calls(&mut harness, 4, true, true);
        open_saved_node(&mut harness, 4);
        insta::assert_snapshot!("child_thread_node_folded_80x24", harness.draw());
        harness.resize(40, 20);
        insta::assert_snapshot!("child_thread_node_folded_40x20", harness.draw());
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        harness.press(KeyCode::Enter);
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        harness.press(KeyCode::Enter);
        insta::assert_snapshot!("child_thread_node_expanded_40x20", harness.draw());
        harness.resize(80, 24);
        insta::assert_snapshot!("child_thread_node_expanded_80x24", harness.draw());
    });
}

/// A provider may repeat a call id; a node row holding two such calls
/// gives each its own saved output, which each shows once opened.
#[test]
#[serial]
fn a_node_row_whose_calls_share_an_id_gets_each_saved_output() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-node-repeated-ids");
        let mut harness = thread_harness(37);
        child_node(&mut harness, "plan", ChildNodeState::Started);
        for _ in 0..2 {
            child_tool_of(&mut harness, AGENT, Some("plan"), "call-x1", "read_file");
            child_tool_done_of(&mut harness, AGENT, Some("plan"), "call-x1", true);
        }
        harness
            .app
            .open_child("sess_5d6e".to_string(), "planner".to_string());
        let Some(ControlRequest::LoadChild {
            session_id,
            generation,
            ..
        }) = harness.app.take_control_requests().pop()
        else {
            panic!("opening the child asks for a read");
        };
        let saved = |output: &str| ChildEntry::Tool {
            call_id: "call-x1".to_string(),
            name: "read_file".to_string(),
            args: "{}".to_string(),
            output: output.to_string(),
        };
        harness.app.handle_msg(UiMsg::ChildLoaded {
            session_id,
            generation,
            result: Ok(vec![saved("first-saved-out"), saved("second-saved-out")]),
        });
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);
        // The first step focuses the node row, each next one a call to open.
        harness.app.handle_key(down);
        for _ in 0..2 {
            harness.app.handle_key(down);
            harness.press(KeyCode::Enter);
        }
        let thread = whole_thread(&mut harness);
        assert!(thread.contains("first-saved-out"), "{thread}");
        assert!(thread.contains("second-saved-out"), "{thread}");
    });
}

/// Alt+C over a child's thread hands the loop its focused row's whole
/// output to copy; with no row focused there is nothing to copy.
#[test]
#[serial]
fn alt_c_in_a_child_thread_copies_its_focused_rows_whole_output() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-alt-c");
        let mut harness = thread_harness(35);
        long_call(&mut harness, GRANDCHILD, None, false);
        open_saved(&mut harness, "sess_9c0d", "coder");
        harness.draw();
        assert_eq!(harness.app.handle_key(alt(KeyCode::Char('c'))), None);

        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        harness.draw();
        assert_eq!(
            harness.app.handle_key(alt(KeyCode::Char('c'))),
            Some(Command::Copy {
                text: long_output(),
                from: "execute_command".to_string(),
                dropped: 0,
            })
        );
    });
}

/// A find over a child's thread whose match is in a folded row opens
/// that row and lands on the match.
#[test]
#[serial]
fn a_find_in_a_child_thread_opens_the_folded_row_holding_the_match() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-find-folded");
        let mut harness = thread_harness(36);
        long_call(&mut harness, AGENT, None, true);
        open_saved(&mut harness, "sess_5d6e", "planner");
        assert!(!harness.draw().contains("out-line-03"));

        harness.press(KeyCode::Char('/'));
        harness.type_text("OUT-line-03");
        harness.press(KeyCode::Enter);
        let frame = harness.draw();
        let top = frame.lines().nth(1).unwrap_or_default();
        assert!(top.contains("out-line-03"), "{frame}");
        assert!(shows_every_line(&whole_thread(&mut harness)));
    });
}

/// A find whose match is in a call of a folded node row opens the row
/// and that call alone. The row was opened for the view, not by hand,
/// so it still folds by the rule when a late call joins it.
#[test]
#[serial]
fn a_node_row_a_find_opened_still_folds_by_the_rule() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-find-opened-node");
        let mut harness = thread_harness(43);
        node_with_calls(&mut harness, 4, true, true);
        open_saved_node(&mut harness, 4);
        assert!(!node_state(&mut harness, 4));

        harness.press(KeyCode::Char('/'));
        harness.type_text("node-out-2");
        harness.press(KeyCode::Enter);
        harness.draw();
        let thread = whole_thread(&mut harness);
        assert!(thread.contains("node-out-2"), "{thread}");
        assert!(!thread.contains("node-out-1"), "{thread}");
        let header = thread
            .lines()
            .find(|line| line.contains("node plan"))
            .unwrap_or_else(|| panic!("no node row: {thread}"));
        assert!(
            header.contains(cells::EXPANDED_ARROW.trim_end()),
            "the find did not open the node: {thread}"
        );

        child_tool_of(&mut harness, AGENT, Some("plan"), "call-late", "fs_read");
        let thread = whole_thread(&mut harness);
        let header = thread
            .lines()
            .find(|line| line.contains("node plan"))
            .unwrap_or_else(|| panic!("no node row: {thread}"));
        assert!(
            header.contains(cells::COLLAPSED_ARROW.trim_end()),
            "{thread}"
        );
    });
}

/// The prompt a child was sent is drawn in its thread as the user's own
/// lines are in the main view.
#[test]
#[serial]
fn the_prompt_sent_to_a_child_takes_the_user_line_look_in_its_thread() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-user-prompt");
        let mut harness = thread_harness(44);
        harness.app.set_no_color(false);
        long_call(&mut harness, AGENT, None, false);
        open_saved(&mut harness, "sess_5d6e", "planner");
        let frame = harness.draw();
        let prompt = assert_user_prompt_rows(&harness, "build it", &frame);
        assert_eq!(prompt.len(), 1, "{frame}");
    });
}

/// A grandchild's thread, titled with its path, with its call open.
#[test]
#[serial]
fn a_grandchild_thread_with_an_open_call_draws_its_output_under_its_path() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-open-call-snapshot");
        let mut harness = thread_harness(37);
        child_tool_of(&mut harness, GRANDCHILD, None, "call-x1", "execute_command");
        harness.app.handle_msg(UiMsg::ChildToolOutput {
            agent_id: GRANDCHILD.to_string(),
            node: None,
            call_id: "call-x1".to_string(),
            chunk: b"Compiling coyote v0.10.3\nFinished dev profile in 2.1s\n".to_vec(),
        });
        child_tool_done_of(&mut harness, GRANDCHILD, None, "call-x1", true);
        open_saved(&mut harness, "sess_9c0d", "coder");
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        harness.press(KeyCode::Enter);
        insta::assert_snapshot!("child_thread_expanded_tool_80x24", harness.draw());
        harness.resize(40, 20);
        insta::assert_snapshot!("child_thread_expanded_tool_40x20", harness.draw());
    });
}

/// A command whose arguments run past a header's cut, and a patch whose
/// header names its path before the diff, which prints `PATCH-DIFF`.
fn summary_calls() -> [(&'static str, Value); 2] {
    [
        (
            "execute_command",
            serde_json::json!({
                "command": "cargo test --workspace --all-features -- --nocapture --test-threads=1"
            }),
        ),
        (
            "fs_patch",
            serde_json::json!({
                "path": "src/tui/cells.rs",
                "content": "@@ -1 +1 @@\n-old\n+new\n"
            }),
        ),
    ]
}

/// The `name(args)` the main view's tool row of each of `calls` shows,
/// the calls run in a turn of the root thread.
fn main_view_headers(harness: &mut Harness, calls: &[(&str, Value)]) -> Vec<String> {
    harness.app.begin_turn("work", false);
    for (n, (name, args)) in calls.iter().enumerate() {
        let call_id = format!("call-root-{n}");
        narrate(harness, &call_id, &format!("Call {name} {args}"));
        start_tool(harness, &call_id, name, Some(args.clone()));
        finish_tool(harness, &call_id, true, None);
    }
    let frame = harness.draw();
    calls
        .iter()
        .map(|(name, _)| {
            let start = format!("{}{name}(", cells::COLLAPSED_ARROW);
            let line = frame
                .lines()
                .find(|line| line.contains(&start))
                .unwrap_or_else(|| panic!("no {name} row in the main view: {frame}"));
            let header = &line[line.find(&start).unwrap() + cells::COLLAPSED_ARROW.len()..];
            header[..=header.find(")  ").unwrap()].to_string()
        })
        .collect()
}

/// Runs `calls` in the child, under graph node `node` when that is
/// given, each ending ok after printing `PATCH-DIFF`.
fn child_calls(harness: &mut Harness, node: Option<&str>, calls: &[(&str, Value)]) {
    for (n, (name, args)) in calls.iter().enumerate() {
        let call_id = format!("call-{}-{n}", node.unwrap_or("top"));
        harness.app.handle_msg(UiMsg::ChildToolStarted {
            agent_id: AGENT.to_string(),
            node: node.map(str::to_string),
            call_id: call_id.clone(),
            name: name.to_string(),
            args: Some(args.clone()),
        });
        harness.app.handle_msg(UiMsg::ChildToolOutput {
            agent_id: AGENT.to_string(),
            node: node.map(str::to_string),
            call_id: call_id.clone(),
            chunk: b"PATCH-DIFF\n".to_vec(),
        });
        harness.app.handle_msg(UiMsg::ChildToolFinished {
            agent_id: AGENT.to_string(),
            node: node.map(str::to_string),
            call_id,
            name: name.to_string(),
            args: Some(args.clone()),
            ok: true,
            error: None,
            duration_ms: Some(250),
        });
    }
}

/// A child's tool rows, top-level or under a graph node, live or read
/// back from its saved session, fold behind exactly the header text the
/// main view gives the same call, and show none of their output until
/// opened. Neither view redacts tool arguments.
#[test]
#[serial]
fn thread_rows_fold_behind_the_main_views_header_for_the_same_call() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-row-headers");
        let calls = summary_calls();
        let mut harness = thread_harness(45);
        let headers = main_view_headers(&mut harness, &calls);
        assert!(headers[0].ends_with("...)"), "{headers:?}");
        assert!(
            headers[1].starts_with("fs_patch({\"path\":\"src/tui/cells.rs\""),
            "{headers:?}"
        );

        child_calls(&mut harness, None, &calls);
        child_node(&mut harness, "plan", ChildNodeState::Started);
        child_calls(&mut harness, Some("plan"), &calls);
        let saved = |n: usize, (name, args): &(&str, Value)| ChildEntry::Tool {
            call_id: format!("call-top-{n}"),
            name: name.to_string(),
            args: args.to_string(),
            output: "PATCH-DIFF\n".to_string(),
        };
        let entries: Vec<ChildEntry> = calls
            .iter()
            .enumerate()
            .map(|(n, call)| saved(n, call))
            .collect();
        open_with_entries(&mut harness, "sess_5d6e", "planner", entries.clone());
        let live = harness.draw();
        assert!(live.contains("node plan"), "{live}");
        for header in &headers {
            let folded = format!("{}{header}", cells::COLLAPSED_ARROW);
            assert_eq!(live.matches(&folded).count(), 2, "{header}: {live}");
        }
        assert!(!live.contains("PATCH-DIFF"), "{live}");

        harness.press(KeyCode::Char('q'));
        open_with_entries(&mut harness, "sess_9c0d", "coder", entries);
        let recorded = harness.draw();
        for header in &headers {
            let folded = format!("{}{header}", cells::COLLAPSED_ARROW);
            assert_eq!(recorded.matches(&folded).count(), 1, "{header}: {recorded}");
        }
        assert!(!recorded.contains("PATCH-DIFF"), "{recorded}");
    });
}

/// A finished graph child's thread, read back from its saved session,
/// draws each call under its node row behind the main view's header for
/// the same call, with no output until the fold gestures open one.
#[test]
#[serial]
fn a_finished_graph_childs_read_back_node_calls_take_the_main_views_headers() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-thread-finished-node-headers");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 46 }));
        let tasks = supervisor();
        tasks.write().register(finished_agent(AGENT)).unwrap();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        started(&mut harness);
        let calls = summary_calls();
        let headers = main_view_headers(&mut harness, &calls);

        child_node(&mut harness, "plan", ChildNodeState::Started);
        child_calls(&mut harness, Some("plan"), &calls);
        child_node(
            &mut harness,
            "plan",
            ChildNodeState::Completed {
                duration_ms: Some(10),
                route: None,
            },
        );
        harness.app.handle_msg(UiMsg::AgentFinished {
            agent_id: AGENT.to_string(),
            outcome: AgentOutcome::Completed,
        });
        let entries = calls
            .iter()
            .enumerate()
            .map(|(n, (name, args))| ChildEntry::Tool {
                call_id: format!("call-plan-{n}"),
                name: name.to_string(),
                args: args.to_string(),
                output: "PATCH-DIFF\n".to_string(),
            })
            .collect();
        open_with_entries(&mut harness, "sess_5d6e", "planner", entries);
        let thread = harness.draw();
        assert!(thread.contains("node plan"), "{thread}");
        for header in &headers {
            let folded = format!("{}{header}", cells::COLLAPSED_ARROW);
            assert_eq!(thread.matches(&folded).count(), 1, "{header}: {thread}");
        }
        assert!(!thread.contains("PATCH-DIFF"), "{thread}");

        // The first step focuses the node row, the second its first call.
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);
        harness.app.handle_key(down);
        harness.app.handle_key(down);
        harness.press(KeyCode::Enter);
        let thread = harness.draw();
        let open = format!("{}{}", cells::EXPANDED_ARROW, headers[0]);
        assert!(thread.contains(&open), "{thread}");
        assert_eq!(thread.matches("PATCH-DIFF").count(), 1, "{thread}");
    });
}
