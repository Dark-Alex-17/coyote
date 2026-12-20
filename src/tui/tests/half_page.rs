use super::*;
use ratatui::buffer::Buffer;

/// An overlay Ctrl+D and Ctrl+U move by half a page: its name, how it is
/// opened, and the overlay that is then up.
type HalfPageOverlay = (&'static str, fn(&mut Harness), OverlayKind);

fn half_page_overlays() -> [HalfPageOverlay; 4] {
    [
        (
            "the todo pop-up",
            |harness| {
                harness.app.handle_key(alt(KeyCode::Char('x')));
            },
            OverlayKind::Todo { reason_open: false },
        ),
        (
            "the tasks pop-up",
            |harness| {
                harness.app.handle_key(alt(KeyCode::Char('t')));
            },
            OverlayKind::Tasks,
        ),
        (
            "the transcript view",
            |harness| {
                press_ctrl(harness, 't');
                harness.press(KeyCode::Char('g'));
            },
            OverlayKind::Pager(PagerMode::Browse),
        ),
        (
            "the threads pop-up",
            |harness| {
                harness.app.handle_key(alt(KeyCode::Char('s')));
            },
            OverlayKind::Threads,
        ),
    ]
}

/// Starts four child agents, each spawned by the root turn.
fn start_children(harness: &mut Harness) {
    for (agent_id, name, session_id) in [
        ("agent_planner_5d6e", "planner", "sess_5d6e"),
        ("agent_coder_9c0d", "coder", "sess_9c0d"),
        ("agent_tester_3f4a", "tester", "sess_3f4a"),
        ("agent_docs_7b8c", "docs", "sess_7b8c"),
    ] {
        harness.app.handle_msg(UiMsg::AgentStarted {
            agent_id: agent_id.to_string(),
            name: name.to_string(),
            session_id: Some(session_id.to_string()),
            parent_agent_id: None,
            parent_session_id: None,
        });
    }
}

/// The frame with its styles, so a moved highlight on unchanged text
/// counts as a change.
fn styled_frame(harness: &mut Harness) -> (String, Buffer) {
    let text = harness.draw();
    (text, harness.terminal.backend().buffer().clone())
}

/// In each overlay with more rows than half its height, Ctrl+D leaves it
/// open and moves its view or highlight, and Ctrl+U moves it back.
#[test]
#[serial]
fn ctrl_d_and_ctrl_u_move_each_overlay_by_half_a_page() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-half-page");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 41 }));
        let (mut harness, _reply) = harness_with_tasks(&mut ctx);
        counted_turn(&mut harness, 60);
        harness
            .app
            .handle_msg(UiMsg::TodoUpdated(todo_list("", numbered_todos(40))));
        start_children(&mut harness);
        for (name, open, kind) in half_page_overlays() {
            open(&mut harness);
            let (text, opened) = styled_frame(&mut harness);
            let overlay = |harness: &Harness| harness.app.overlay.as_ref().map(Overlay::kind);
            assert_eq!(overlay(&harness), Some(kind), "{name}:\n{text}");

            assert_eq!(harness.app.handle_key(ctrl(KeyCode::Char('d'))), None);
            assert_eq!(overlay(&harness), Some(kind), "Ctrl+D closed {name}");
            let (text, down) = styled_frame(&mut harness);
            assert!(down != opened, "Ctrl+D did not move {name}:\n{text}");

            assert_eq!(harness.app.handle_key(ctrl(KeyCode::Char('u'))), None);
            assert_eq!(overlay(&harness), Some(kind), "Ctrl+U closed {name}");
            let (text, up) = styled_frame(&mut harness);
            assert!(up == opened, "Ctrl+U did not move {name} back:\n{text}");

            harness.press(KeyCode::Esc);
            assert!(harness.app.overlay.is_none(), "Esc left {name} open");
        }
    });
}
