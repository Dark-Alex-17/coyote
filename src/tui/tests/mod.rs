mod child_live;
mod command_timing;
mod control;
pub(crate) mod grid;
mod half_page;
mod image_paste;
mod key_help;
mod lend;
mod mesh_host;
mod modal;
mod mouse_and_copy;
mod notices;
mod rewind;
mod rich_blocks;
mod run_loop;
mod runs;
// The mesh test node it runs on is built for unix only.
#[cfg(unix)]
mod steer;
mod todo_tree;
mod todo_tree_usage;

use super::*;
use crate::client::{ClientConfig, Model};
use crate::config::{AppState, Input, RoleLike, Session, SessionScope, WorkingMode};
use crate::events::{Event, EventSink, Origin};
use crate::prompt::{PromptRequest, Prompter};
use crate::repl::EXIT_CANCEL_WAIT;
use crate::supervisor::notification::NotificationQueue;
use crate::testing::TestConfigDirGuard;
use crate::tui::cells::ToolStatus;
use crate::tui::control::{
    TurnOutcome, late_output, spawn_control_request, spawn_turn, spawn_work,
};
use crate::tui::events::SystemClock;
use crate::tui::notices::{TOAST_FADE, TOAST_SHOW};
use crate::tui::queued::{carry_over, reconcile_queue, take_user_messages};
use crate::tui::run_now::{CommandOutput, run_now};
use crate::tui::sink::{TuiPrompter, TuiSink};
use crate::utils::SPINNER_FRAMES;
use crate::utils::create_abort_signal;
use bottom_pane::RewindState;
use crossterm::event::{KeyCode, KeyModifiers, MouseEvent};
use events::ManualClock;
use keys::ModalKind;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use serde_json::Value;
use serial_test::serial;
use std::future::Future;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

fn plain_config() -> Arc<AppConfig> {
    Arc::new(AppConfig {
        highlight: false,
        save_shell_history: false,
        ..Default::default()
    })
}

fn chat_ctx() -> RequestContext {
    let mut app = AppState::test_default();
    app.config = Arc::new(AppConfig {
        dry_run: true,
        highlight: false,
        save_shell_history: false,
        clients: vec![ClientConfig::default()],
        memory: Some(false),
        workspace_instructions: Some(false),
        stream: true,
        ..Default::default()
    });
    let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
    ctx.model = Model::new("openai", "test-model");
    ctx
}

fn vision_model() -> Model {
    let mut data = crate::client::ModelData::new("eyes");
    data.supports_vision = true;
    Model::from_config("openai", &[data]).remove(0)
}

/// A vision session holding one answered prompt sent as `look at` and an
/// image, the way the image route stores it, and a harness whose
/// transcript shows that exchange. Returns the image's path too, and the
/// guard that deletes the image when dropped.
fn answered_image_prompt() -> (
    RequestContext,
    Harness,
    String,
    crate::utils::fs::TempFileGuard,
) {
    let shot = crate::utils::temp_file("-undo-image-", ".png");
    let shot_guard = crate::utils::fs::TempFileGuard::new(vec![shot.clone()]);
    image::RgbaImage::new(2, 2)
        .save_with_format(&shot, image::ImageFormat::Png)
        .unwrap();
    let path = shot.to_str().unwrap().to_string();
    let mut ctx = chat_ctx();
    ctx.model = vision_model();
    let input = run_async(Input::from_files_with_image_slots(
        &ctx,
        &format!("look at {}", crate::utils::IMAGE_SLOT),
        vec![path.clone()],
        None,
    ))
    .unwrap();
    let mut session = Session::default();
    session.set_name("temp".to_string());
    session.add_message(&input, "a reply").unwrap();
    ctx.session = Some(session);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness
        .app
        .begin_turn_with_images("look at [Image #1]", false, 1);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("a reply".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    (ctx, harness, path, shot_guard)
}

pub(crate) struct Harness {
    clock: Arc<ManualClock>,
    pub(crate) app: App,
    terminal: Terminal<TestBackend>,
}

impl Harness {
    pub(crate) fn new(width: u16, height: u16, config: Arc<AppConfig>, footer: FooterInfo) -> Self {
        let clock = Arc::new(ManualClock::new());
        let mut app = App::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            config,
            Arc::new(PromptMemory::default()),
            footer,
        )
        .unwrap();
        // The default reads whether stdout is a terminal; the snapshots
        // were recorded colourless, and a test that wants colour asks.
        app.set_no_color(true);
        let terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        Self {
            clock,
            app,
            terminal,
        }
    }

    fn standalone(width: u16, height: u16) -> Self {
        let footer = FooterInfo {
            model: "openai:test-model".to_string(),
            ..FooterInfo::default()
        };
        Self::new(width, height, plain_config(), footer)
    }

    /// A standalone harness with the control context a pop-up loads from.
    pub(crate) fn with_control(width: u16, height: u16) -> Self {
        let mut harness = Self::standalone(width, height);
        harness.app.control = Some(Arc::new(chat_ctx()));
        harness
    }

    fn for_ctx(ctx: &RequestContext) -> Self {
        Self::new(
            80,
            24,
            Arc::clone(&ctx.app.config),
            FooterInfo::from_ctx(ctx),
        )
    }

    fn render(&mut self) {
        self.terminal.draw(|frame| self.app.render(frame)).unwrap();
    }

    /// `TestBackend` cannot print a zero-width buffer, so the tiny
    /// screens go through `render` instead.
    pub(crate) fn draw(&mut self) -> String {
        self.render();
        self.terminal.backend().to_string()
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.terminal.backend_mut().resize(width, height);
        self.app.handle_input(TermInput::Resize);
    }

    fn press(&mut self, code: KeyCode) -> Option<Command> {
        self.press_with_ctx(code, None)
    }

    /// A key followed by the palette refresh the loop runs after
    /// every input, with the context in hand when `ctx` is given.
    fn press_with_ctx(&mut self, code: KeyCode, ctx: Option<&RequestContext>) -> Option<Command> {
        let command = self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        self.app.refresh_palette(ctx);
        command
    }

    /// A key with its modifiers, followed by the palette refresh.
    fn press_event(&mut self, key: KeyEvent) -> Option<Command> {
        let command = self.app.handle_key(key);
        self.app.refresh_palette(None);
        command
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(KeyCode::Char(c));
        }
    }
}

/// Seats the UI's sink and prompter on `ctx` the way `run` does and
/// hands back the loop's inbox.
fn seat_tui(ctx: &mut RequestContext) -> (UnboundedSender<UiMsg>, UnboundedReceiver<UiMsg>) {
    let (tx, rx) = unbounded_channel();
    ctx.ui = Arc::new(TuiSink::new(tx.clone()));
    ctx.prompter = Arc::new(TuiPrompter::new(
        tx.clone(),
        Arc::new(AtomicBool::new(false)),
    ));
    (tx, rx)
}

fn confirm_request(tool: Option<&str>) -> PromptRequest {
    PromptRequest {
        tool: tool.map(str::to_string),
        ..PromptRequest::new(
            PromptAction::Confirm,
            "Proceed? tui-x7x",
            Origin::detached(),
        )
    }
}

/// How long a test waits for an asker's answer before it is declared
/// stuck; the alternative is a test that never ends.
const ASKER_WAIT: Duration = Duration::from_secs(5);

/// A prompt asked on its own thread; `join` is bounded by
/// `ASKER_WAIT`.
struct Asker {
    answer: mpsc::Receiver<Result<PromptAnswer>>,
    thread: std::thread::JoinHandle<()>,
}

impl Asker {
    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    fn join(self) -> std::thread::Result<Result<PromptAnswer>> {
        match self.answer.recv_timeout(ASKER_WAIT) {
            Ok(answer) => self.thread.join().map(|()| answer),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("the asker got no answer within {ASKER_WAIT:?}")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self
                .thread
                .join()
                .expect_err("a thread that sent no answer panicked")),
        }
    }
}

/// Asks through the prompter on its own thread, the way a tool would,
/// and delivers the request to the app.
fn ask_on_a_thread(harness: &mut Harness, req: PromptRequest) -> Asker {
    let (tx, mut rx) = unbounded_channel();
    let prompter = TuiPrompter::new(tx, Arc::new(AtomicBool::new(false)));
    let (answer_tx, answer) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _ = answer_tx.send(prompter.prompt(req));
    });
    let msg = rx.blocking_recv().expect("the prompter sends the request");
    harness.app.handle_msg(msg);
    Asker { answer, thread }
}

fn duplicated_adjacent_rows(rendered: &str) -> usize {
    let rows: Vec<&str> = rendered
        .lines()
        .map(str::trim_end)
        .filter(|row| !row.trim_matches(['"', ' ']).is_empty())
        .collect();
    rows.windows(2).filter(|pair| pair[0] == pair[1]).count()
}

/// The buffer dump with its row quotes and all whitespace removed, so
/// text wrapped over several rows can be matched as one run.
fn squeezed(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '"')
        .collect()
}

/// Snapshots a frame that shows the welcome. The version under the
/// wordmark changes with every release, so its row is folded to a fixed
/// text, the centring padding with it, which would otherwise shift with
/// the version's length.
fn assert_welcome_snapshot(name: &str, frame: &str) {
    insta::with_settings!(
        { filters => vec![(r#"" *v\d+\.\d+\.\d+[^\s"]* *""#, r#""vX.Y.Z""#)] },
        { insta::assert_snapshot!(name, frame) }
    );
}

/// How long a `run_async` body may take before the test is declared
/// stuck; a turn that waits on a reply that never comes would
/// otherwise hang the whole binary.
const RUN_ASYNC_WAIT: Duration = Duration::from_secs(60);

/// Drives a turn on a runtime whose workers have the stack headroom
/// `run_repl_command` needs in debug builds; a default 2 MiB worker
/// overflows and aborts the whole test binary. The body is bounded
/// by `RUN_ASYNC_WAIT`.
fn run_async<F>(f: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    const STACK: usize = 8 * 1024 * 1024;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_stack_size(STACK)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        tokio::time::timeout(RUN_ASYNC_WAIT, f)
                            .await
                            .unwrap_or_else(|_| {
                                panic!(
                                    "the async test body did not finish within {RUN_ASYNC_WAIT:?}"
                                )
                            })
                    })
            })
            .unwrap()
            .join()
            .unwrap()
    })
}

/// Tool output that never breaks its line keeps only its newest
/// text, the same bound the late-output cell has.
#[test]
fn a_newline_free_tool_stream_keeps_a_bounded_tail() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.app.transcript.append_tool_output(
        harness.app.turn_first_cell(),
        harness.app.turn.is_some(),
        Some("c1".to_string()),
        b"head-m3z-",
    );
    harness.app.transcript.append_tool_output(
        harness.app.turn_first_cell(),
        harness.app.turn.is_some(),
        Some("c1".to_string()),
        "y".repeat(LATE_OUTPUT_LIMIT).as_bytes(),
    );
    harness.app.transcript.append_tool_output(
        harness.app.turn_first_cell(),
        harness.app.turn.is_some(),
        Some("c1".to_string()),
        "tail-m3z".as_bytes(),
    );
    let Some(Cell::Text { tail, .. }) = harness.app.transcript.cells().last() else {
        panic!("the tool output did not land in a text cell");
    };
    assert_eq!(tail.lines.len(), 1);
    assert_eq!(tail.lines[0].len(), LATE_OUTPUT_LIMIT);
    assert!(
        tail.lines[0].ends_with("tail-m3z"),
        "the newest text was dropped"
    );
    assert!(
        !tail.lines[0].contains("head-m3z"),
        "the oldest text was kept"
    );
}

fn footer_row(harness: &Harness) -> String {
    let height = harness.terminal.backend().buffer().area().height;
    row_text(harness, height - 1)
}

/// A published right prompt, colours and the cache glyph included, stays
/// at the footer's right end beside a long left half through a turn, the
/// todo panel, the key help and a resize.
#[test]
fn the_footer_keeps_the_published_usage_on_every_redraw() {
    // The cache glyph is two columns wide, so `row_text` reads its
    // second column as a space after it.
    let rendered_right_prompt = "\x1b[36m\x1b[35m⚡512 $0.0123 2048(12%)\x1b[0m";
    let usage = "512 $0.0123 2048(12%)";
    let footer = FooterInfo {
        who: Some("a-rather-long-agent-name".to_string()),
        model: "openai:test-model".to_string(),
        session: Some("a-long-session-name".to_string()),
    };
    let mut harness = Harness::new(80, 24, plain_config(), footer);
    harness
        .app
        .handle_msg(UiMsg::UsageUpdated(rendered_right_prompt.to_string()));
    let shows_usage = |harness: &Harness, when: &str| {
        let row = footer_row(harness);
        assert!(row.trim_end().ends_with(usage), "{when}: {row:?}");
    };
    harness.draw();
    shows_usage(&harness, "first frame");
    harness.app.begin_turn("work", false);
    harness.draw();
    shows_usage(&harness, "during a turn");
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
    shows_usage(&harness, "after the turn");
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", todo_items())));
    harness.draw();
    shows_usage(&harness, "with the todo panel");
    harness.press(KeyCode::Char('?'));
    harness.draw();
    shows_usage(&harness, "with the key help open");
    harness.resize(100, 30);
    harness.draw();
    shows_usage(&harness, "after a resize");
}

/// The footer reads the usage from the context handed back after a
/// reply, so the reply's own messages count: the session's tokens, its
/// spend and the context percentage show, where the right prompt the
/// reply published was rendered before its messages joined the session.
#[test]
fn the_footer_shows_the_session_usage_once_the_context_is_back() {
    let mut ctx = chat_ctx();
    let mut session = Session::default();
    session.set_name("usage-x7x".to_string());
    session.set_model(ctx.model.clone());
    session.accumulate_cost(0.0123);
    ctx.session = Some(session);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.handle_msg(UiMsg::UsageUpdated(
        ctx.render_prompt_right(&ctx.app.config),
    ));
    let input = Input::from_str(&ctx, "a question about the footer", None).unwrap();
    let session = ctx.session.as_mut().unwrap();
    session
        .add_message(&input, "an answer long enough to count")
        .unwrap();
    let (tokens, percent) = session.tokens_usage();
    assert!(tokens > 0);
    harness.app.sync_from_ctx(&mut ctx);
    harness.draw();
    let row = footer_row(&harness);
    assert!(
        row.trim_end()
            .ends_with(&format!("$0.0123 {tokens}({percent}%)")),
        "{row:?}"
    );
    // The token count varies with what else the test binary has run, and
    // the padding before the segment with its width.
    insta::with_settings!(
        { filters => vec![(r" +(\$\S+) \d+\(", " .. $1 N(")] },
        { insta::assert_snapshot!("footer_usage_80x24", row) }
    );

    ctx.session = None;
    harness.app.sync_from_ctx(&mut ctx);
    harness.draw();
    let row = footer_row(&harness);
    assert!(!row.contains('%') && !row.contains('$'), "{row:?}");
}

#[test]
fn text_deltas_grow_the_live_reply_in_place() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_msg(UiMsg::UsageUpdated("\x1b[36m[low] \x1b[0m".to_string()));
    harness.app.begin_turn("tell me a story", false);
    for (i, delta) in [
        "Once upon a **time**",
        " there was a paragraph.\n\nThen a second one,",
        " still arriving.",
    ]
    .into_iter()
    .enumerate()
    {
        harness.app.handle_msg(UiMsg::TextDelta(delta.to_string()));
        let rendered = harness.draw();
        insta::assert_snapshot!(format!("text_delta_{}", i + 1), rendered);
    }
    assert_eq!(harness.app.transcript.len(), 2);
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Assistant { source, done: false, .. }
            if source.ends_with("second one, still arriving.")
    ));
    harness.app.handle_msg(UiMsg::StreamDone);
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Assistant { done: true, .. }
    ));
}

/// The harness reports from other test threads land in the fd capture
/// too, so the captured text is dropped before the final frame.
#[test]
#[serial]
fn a_dry_run_turn_streams_into_the_transcript() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-stream");
        let mut ctx = chat_ctx();
        let (tx, mut rx) = seat_tui(&mut ctx);
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.begin_turn("hello", false);
        let mut handle = spawn_turn(ctx, create_abort_signal(), "hello".to_string(), None, tx);

        let mut first_delta = None;
        let (mut returned, outcome) = loop {
            tokio::select! {
                biased;
                Some(msg) = rx.recv() => {
                    let delta = matches!(msg, UiMsg::TextDelta(_));
                    harness.app.handle_msg(msg);
                    if delta {
                        let rendered = harness.draw();
                        if first_delta.is_none() {
                            first_delta = Some(rendered);
                        }
                    }
                }
                joined = &mut handle => break joined.unwrap(),
            }
        };
        while let Ok(msg) = rx.try_recv() {
            harness.app.handle_msg(msg);
        }
        let first_delta = first_delta.expect("the dry run streamed at least one delta");
        insta::assert_snapshot!("stream_first_delta", first_delta);

        assert!(!outcome.exit);
        assert_eq!(outcome.error, None);
        harness.app.end_turn(
            false,
            &TurnOutcome {
                captured: String::new(),
                ..outcome
            },
        );
        harness.app.sync_from_ctx(&mut returned);
        let final_frame = harness.draw();
        insta::assert_snapshot!("stream_final", &final_frame);
        // What tells the two frames apart: the status row shows the
        // running turn under the first delta and is empty once the
        // turn has ended.
        assert!(first_delta.contains("Working"), "{first_delta}");
        assert!(first_delta.contains("Esc to interrupt"), "{first_delta}");
        assert!(!final_frame.contains("Working"), "{final_frame}");
        assert!(!final_frame.contains("Esc to interrupt"), "{final_frame}");
        assert!(matches!(
            harness.app.transcript.cells().last(),
            Some(Cell::Assistant { source, done: true, .. }) if source.contains("hello")
        ));
    });
}

/// Under libtest's capture `print!` is diverted into its own buffer
/// before it reaches fd 1, so the command's text may not be seen here
/// (with `--nocapture`, as nextest runs, it is); the pty test on the
/// binary pins the text. This pins the turn's shape: it runs the REPL
/// command, ends clean and leaves one cell.
#[test]
#[serial]
fn a_command_turn_becomes_one_preformatted_cell() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-info");
        let mut ctx = chat_ctx();
        let (tx, mut rx) = seat_tui(&mut ctx);
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.begin_turn(".info", true);
        let (mut returned, outcome) =
            spawn_turn(ctx, create_abort_signal(), ".info".to_string(), None, tx)
                .await
                .unwrap();
        while let Ok(msg) = rx.try_recv() {
            harness.app.handle_msg(msg);
        }
        assert_eq!(outcome.error, None);
        harness.app.end_turn(true, &outcome);
        harness.app.sync_from_ctx(&mut returned);

        let commands: Vec<&Cell> = harness
            .app
            .transcript
            .cells()
            .iter()
            .filter(|cell| matches!(cell, Cell::Command { .. }))
            .collect();
        assert_eq!(commands.len(), 1);
        let Cell::Command { name, .. } = commands[0] else {
            unreachable!()
        };
        assert_eq!(name, ".info");
        assert!(harness.app.turn.is_none());
        // Tall enough for the whole listing when the capture lets it in.
        harness.resize(80, 200);
        let rendered = harness.draw();
        assert!(rendered.contains("> .info"), "{rendered}");
    });
}

/// A `!` line's output lands in its cell, open under the echo row. The
/// owner seated here has no loop to lend the terminal from, so a line
/// that asked for the terminal would fail the turn instead. The check
/// runs in a process of its own: in a shared libtest process the result
/// lines of tests finishing beside it reach fd 1 while the turn captures
/// it, and can push the line's output out of the cell's painted tail.
#[cfg(unix)]
#[test]
fn a_bang_line_shows_its_output_under_its_echo_row_without_a_lend() {
    if !crate::testing::posix_shell() {
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "tui::tests::a_bang_line_shows_its_output_under_its_echo_row_without_a_lend_child",
            "--test-threads=1",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn the test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The child half of `a_bang_line_shows_its_output_under_its_echo_row_without_a_lend`.
#[cfg(unix)]
#[test]
#[serial]
#[ignore] // child half of a_bang_line_shows_its_output_under_its_echo_row_without_a_lend, run by it via --ignored --exact; not a skipped test
fn a_bang_line_shows_its_output_under_its_echo_row_without_a_lend_child() {
    if !crate::testing::posix_shell() {
        return;
    }
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-bang");
        let _tui_on = OwnerGuard::tui_for_test();
        let mut ctx = chat_ctx();
        let (tx, mut rx) = seat_tui(&mut ctx);
        let mut harness = Harness::for_ctx(&ctx);
        let line = "!printf 'bang-first\\nbang-second\\n'";
        harness.app.begin_turn(line, true);
        let (_, outcome) = spawn_turn(ctx, create_abort_signal(), line.to_string(), None, tx)
            .await
            .unwrap();
        while let Ok(msg) = rx.try_recv() {
            harness.app.handle_msg(msg);
        }
        assert_eq!(outcome.error, None);
        harness.app.end_turn(true, &outcome);

        let Some(Cell::Command { output, fold, .. }) = harness.app.transcript.cells().last() else {
            panic!("the `!` turn left no Command cell");
        };
        assert!(output.contains("bang-first\nbang-second\n"), "{output:?}");
        assert_eq!(*fold, Some(true));
        let cell_rows = printed_lines(output);
        harness.resize(200, 60);
        let rendered = harness.draw();
        let rows: Vec<&str> = rendered
            .lines()
            .map(|row| row.trim_matches('"').trim_end())
            .collect();
        let echo = rows
            .iter()
            .position(|row| row.ends_with(&format!("> {line}")))
            .unwrap_or_else(|| panic!("no echo row:\n{rendered}"));
        let cell = rows
            .get(echo + 1..echo + 1 + cell_rows)
            .unwrap_or_else(|| panic!("the cell runs off the frame:\n{rendered}"));
        assert!(
            cell.windows(2)
                .any(|pair| pair == ["bang-first", "bang-second"]),
            "{rendered}"
        );
    });
}

/// A `!` line that prints nothing leaves no fold arrow on its row. The
/// check runs in a process of its own: in a shared libtest process the
/// result lines of tests finishing beside it reach fd 1 while the turn
/// captures it, so the capture would not be empty.
#[cfg(unix)]
#[test]
fn a_silent_bang_line_is_not_foldable() {
    if !crate::testing::posix_shell() {
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "tui::tests::a_silent_bang_line_is_not_foldable_child",
            "--test-threads=1",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn the test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The child half of `a_silent_bang_line_is_not_foldable`.
#[cfg(unix)]
#[test]
#[serial]
#[ignore] // child half of a_silent_bang_line_is_not_foldable, run by it via --ignored --exact; not a skipped test
fn a_silent_bang_line_is_not_foldable_child() {
    if !crate::testing::posix_shell() {
        return;
    }
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-bang-silent");
        let _tui_on = OwnerGuard::tui_for_test();
        let mut ctx = chat_ctx();
        let (tx, mut rx) = seat_tui(&mut ctx);
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.begin_turn("!true", true);
        let (_, outcome) = spawn_turn(ctx, create_abort_signal(), "!true".to_string(), None, tx)
            .await
            .unwrap();
        while let Ok(msg) = rx.try_recv() {
            harness.app.handle_msg(msg);
        }
        assert_eq!(outcome.error, None);
        harness.app.end_turn(true, &outcome);

        let Some(Cell::Command { output, fold, .. }) = harness.app.transcript.cells().last() else {
            panic!("the `!` turn left no Command cell");
        };
        // The capture may still hold the newline the dispatch ends on.
        assert!(output.trim().is_empty(), "{output:?}");
        assert_eq!(*fold, None);
    });
}

/// An abort ends a `!` line's turn at once instead of waiting on the
/// command, and keeps what the command printed before it.
#[cfg(unix)]
#[test]
#[serial]
fn an_aborted_bang_line_ends_its_turn_promptly() {
    if !crate::testing::posix_shell() {
        return;
    }
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-bang-abort");
        let _tui_on = OwnerGuard::tui_for_test();
        let mut ctx = chat_ctx();
        let (tx, _rx) = seat_tui(&mut ctx);
        let abort = create_abort_signal();
        let started = std::env::temp_dir().join(format!(
            "coyote-tui-bang-abort-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // The marker is computed so the echoed line cannot match it.
        let line = format!(
            "!printf 'bang-abort-%s\\n' $((6*7)); touch '{}'; sleep 30",
            started.display()
        );
        let turn = spawn_turn(ctx, abort.clone(), line, None, tx);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the command never started");
        let _ = std::fs::remove_file(&started);
        let aborted_at = std::time::Instant::now();
        abort.set_ctrlc();
        let (_, outcome) = tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .expect("the turn waited on the command after the abort")
            .unwrap();
        assert!(
            aborted_at.elapsed() < Duration::from_secs(2),
            "the abort took {:?}",
            aborted_at.elapsed()
        );
        let error = outcome.error.expect("an aborted turn reports it");
        assert!(error.contains("Aborted"), "{error}");
        assert!(
            outcome.captured.contains("bang-abort-42\n"),
            "{:?}",
            outcome.captured
        );
    });
}

/// The `.info` listing reaches its cell as printed: label column,
/// value column, model row first. (Under libtest the turn's `print!`
/// never reaches the fd capture, so the listing is taken from the
/// context directly; the pty case pins the capture on the binary.)
#[test]
#[serial]
fn the_info_listing_keeps_its_rows_in_the_command_cell() {
    let _guard = TestConfigDirGuard::new("tui-info-rows");
    let ctx = chat_ctx();
    let info = ctx.info(&ctx.app.config).unwrap();
    let model_row = info
        .lines()
        .find(|row| row.starts_with("model "))
        .expect("the listing has a model row");
    assert!(model_row.contains("openai:test-model"), "{model_row:?}");

    // Tall enough to hold the whole listing, so no row scrolls off.
    let mut harness = Harness::new(
        100,
        140,
        Arc::clone(&ctx.app.config),
        FooterInfo::from_ctx(&ctx),
    );
    harness.app.begin_turn(".info", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: info.clone(),
            ..TurnOutcome::default()
        },
    );
    let Some(Cell::Command { output, .. }) = harness.app.transcript.cells().last() else {
        panic!("the command turn left no Command cell");
    };
    assert_eq!(output, &info);
    let rendered = harness.draw();
    assert!(rendered.contains(model_row), "{rendered}");
}

/// A command's output is painted as it came: an aligned column stays
/// aligned and a row wider than the screen is clipped, not wrapped.
#[test]
fn command_output_keeps_its_columns_and_clips() {
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn(".info", true);
    let wide = "x".repeat(120);
    let output = format!(
        "model                         openai:test-model\n\
         temperature                   -\n\
         \x1b[1mbold_key\x1b[0m                      value\n\
         {wide}\n"
    );
    harness.app.end_turn(
        true,
        &TurnOutcome {
            exit: false,
            error: None,
            captured: output,
            ..TurnOutcome::default()
        },
    );
    let rendered = harness.draw();
    insta::assert_snapshot!("info_command_cell_100x30", &rendered);
    assert!(rendered.contains("\"model                         openai:test-model"));
    assert_eq!(duplicated_adjacent_rows(&rendered), 0);
}

const TODO_TIP: &str = "Tip: Alt+X opens the todo pop-up.";

fn todo_ctx(auto_continue: bool) -> RequestContext {
    let mut ctx = chat_ctx();
    ctx.update_app_config(|app| app.auto_continue = auto_continue);
    ctx
}

fn last_command_hint(harness: &Harness) -> Option<String> {
    match harness
        .app
        .transcript
        .cells()
        .iter()
        .rev()
        .find_map(|cell| match cell {
            Cell::Command { hint, .. } => Some(hint),
            _ => None,
        }) {
        Some(hint) => hint.clone(),
        None => panic!("no Command cell"),
    }
}

fn assert_nothing_opened(harness: &Harness) {
    assert!(harness.app.overlay.is_none(), "the tip opened a layer");
    assert!(
        harness.app.overlay_stack.is_empty(),
        "the tip stacked a layer"
    );
    assert!(!harness.app.todo.visible(), "the tip showed the todo panel");
}

/// A `.info todo` that succeeds, the empty list included, ends its cell
/// with a dim tip naming the key for the todo pop-up; the output itself
/// is the listing as printed.
#[test]
#[serial]
fn a_successful_info_todo_ends_with_a_tip_naming_the_pop_up_key() {
    let _guard = TestConfigDirGuard::new("tui-info-todo-hint");
    let listing = todo_ctx(true).todo_info().unwrap();
    assert_eq!(listing, "No todos in the running list.\n");
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn(".info todo", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: listing.clone(),
            ..TurnOutcome::default()
        },
    );
    let Some(Cell::Command { output, hint, .. }) = harness.app.transcript.cells().last() else {
        panic!("the command turn left no Command cell");
    };
    assert_eq!(output, &listing);
    assert_eq!(hint.as_deref(), Some(TODO_TIP));
    assert_nothing_opened(&harness);
    let rendered = harness.draw();
    insta::assert_snapshot!("info_todo_hint_shown_100x30", &rendered);
    assert!(rendered.contains(TODO_TIP), "{rendered}");
}

/// A `.info todo` turn whose request reached the model, as a macro of
/// that name sending a prompt would, gets no tip.
#[test]
fn a_command_turn_whose_request_reached_the_model_gets_no_tip() {
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn(".info todo", true);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("a reply".to_string()));
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: "No todos in the running list.\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    assert_eq!(last_command_hint(&harness), None);
    let rendered = harness.draw();
    assert!(rendered.contains("a reply"), "{rendered}");
    assert!(!rendered.contains("Tip:"), "{rendered}");
}

/// A `.info todo` that fails, as it does while auto-continuation is off,
/// shows its error and no tip.
#[test]
#[serial]
fn a_failed_info_todo_shows_no_tip() {
    let _guard = TestConfigDirGuard::new("tui-info-todo-hint-error");
    let error = todo_ctx(false).todo_info().unwrap_err();
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn(".info todo", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            error: Some(crate::utils::pretty_error(&error)),
            ..TurnOutcome::default()
        },
    );
    assert_eq!(last_command_hint(&harness), None);
    let rendered = harness.draw();
    insta::assert_snapshot!("info_todo_hint_absent_after_error_100x30", &rendered);
    assert!(
        rendered.contains("Auto-continuation is disabled"),
        "{rendered}"
    );
    assert!(!rendered.contains("Tip:"), "{rendered}");
}

/// With `tui_command_hints: false` a successful `.info todo` shows its
/// listing alone.
#[test]
#[serial]
fn no_tip_follows_info_todo_while_command_hints_are_off() {
    let _guard = TestConfigDirGuard::new("tui-info-todo-hint-off");
    let listing = todo_ctx(true).todo_info().unwrap();
    let config = Arc::new(AppConfig {
        tui_command_hints: false,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(100, 30, config, footer);
    harness.app.begin_turn(".info todo", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: listing,
            ..TurnOutcome::default()
        },
    );
    assert_eq!(last_command_hint(&harness), None);
    let rendered = harness.draw();
    insta::assert_snapshot!("info_todo_hint_absent_when_setting_off_100x30", &rendered);
    assert!(
        rendered.contains("No todos in the running list."),
        "{rendered}"
    );
    assert!(!rendered.contains("Tip:"), "{rendered}");
}

/// `.info todo` run beside a turn gets the tip when the real command
/// succeeds, and none when it fails, prints and fails, or is a deferred
/// setting.
#[test]
#[serial]
fn info_todo_run_beside_a_turn_gets_the_tip_only_when_it_succeeds() {
    let _guard = TestConfigDirGuard::new("tui-info-todo-hint-beside");
    let (ok, failed) = run_async(async {
        let mut on = todo_ctx(true);
        let ok = run_now(&mut on, ".info todo", create_abort_signal()).await;
        let mut off = todo_ctx(false);
        let failed = run_now(&mut off, ".info todo", create_abort_signal()).await;
        (ok.unwrap(), failed.unwrap_err().to_string())
    });
    assert_eq!(
        ok,
        CommandOutput::Text("No todos in the running list.\n".to_string())
    );
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn("explain", false);
    let mut ran = |result: Result<CommandOutput, String>| {
        harness.app.handle_msg(UiMsg::CommandRan {
            line: ".info todo".to_string(),
            result,
        });
        assert_nothing_opened(&harness);
        last_command_hint(&harness)
    };
    assert_eq!(ran(Ok(ok)).as_deref(), Some(TODO_TIP));
    assert_eq!(ran(Err(failed)), None);
    assert_eq!(
        ran(Ok(CommandOutput::Failed {
            text: "partial\n".to_string(),
            error: "boom".to_string(),
        })),
        None
    );
    assert_eq!(ran(Ok(CommandOutput::Deferred)), None);
}

/// The tip goes by the active prefix: `/info todo` under the slash
/// prefix gets it, and `.info todo` with a word after it does not.
#[test]
fn the_tip_needs_exactly_info_todo_under_the_active_prefix() {
    let slash = Arc::new(AppConfig {
        command_prefix: crate::config::CommandPrefix::Slash,
        ..(*plain_config()).clone()
    });
    for (config, line, tip) in [
        (slash, "/info todo", Some(TODO_TIP)),
        (plain_config(), ".info todo extra", None),
    ] {
        let mut harness = Harness::new(100, 30, config, FooterInfo::default());
        harness.app.begin_turn(line, true);
        harness.app.end_turn(
            true,
            &TurnOutcome {
                captured: "No todos in the running list.\n".to_string(),
                ..TurnOutcome::default()
            },
        );
        assert_eq!(last_command_hint(&harness).as_deref(), tip, "{line}");
    }
}

/// The REPL prints `.info todo` as the listing alone.
#[test]
#[serial]
fn the_repl_prints_info_todo_without_a_tip() {
    let _guard = TestConfigDirGuard::new("repl-info-todo-no-hint");
    let printed = run_async(async {
        let ctx = todo_ctx(true);
        crate::repl::info_output(&ctx, Some("todo")).await.unwrap()
    });
    assert_eq!(printed, "No todos in the running list.\n");
    assert!(!printed.contains("Tip:"));
}

/// The tip lives on the cell only: neither the command's output nor the
/// messages the next prompt sends the model, the session's included,
/// carry it.
#[test]
#[serial]
fn the_tip_never_reaches_the_model() {
    let _guard = TestConfigDirGuard::new("tui-info-todo-hint-model");
    let mut ctx = todo_ctx(true);
    let mut session = Session::default();
    session.set_model(ctx.model.clone());
    ctx.session = Some(session);
    let output = run_async(async {
        run_now(&mut ctx, ".info todo", create_abort_signal())
            .await
            .unwrap()
    });
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn("explain", false);
    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".info todo".to_string(),
        result: Ok(output),
    });
    assert!(harness.draw().contains(TODO_TIP));
    let Some(Cell::Command { output, .. }) = harness.app.transcript.cells().last() else {
        panic!("no Command cell");
    };
    assert!(!output.contains("Tip:"), "{output}");

    let input = Input::from_str(&ctx, "what is left to do?", None).unwrap();
    let messages = serde_json::to_string(&input.build_messages().unwrap()).unwrap();
    assert!(!messages.contains("Tip:"), "{messages}");
    assert!(!messages.contains("Alt+X"), "{messages}");
}

/// The fold a `!` line's cell starts in once its turn ends: open while
/// its output fits in the tail, closed past it, the closed row drawing
/// the tail under its note.
#[test]
fn a_bang_line_starts_closed_only_past_the_tail() {
    fn ended(lines: usize) -> Harness {
        let mut harness = Harness::standalone(80, 40);
        harness.app.begin_turn("!seq", true);
        harness.app.end_turn(
            true,
            &TurnOutcome {
                captured: (1..=lines).map(|n| format!("row {n:02}\n")).collect(),
                ..TurnOutcome::default()
            },
        );
        harness
    }
    fn fold(harness: &Harness) -> Option<bool> {
        let Some(Cell::Command { fold, .. }) = harness.app.transcript.cells().last() else {
            panic!("the `!` turn left no Command cell");
        };
        *fold
    }

    let mut boundary = ended(TOOL_OUTPUT_TAIL);
    assert_eq!(fold(&boundary), Some(true));
    let rendered = boundary.draw();
    assert!(!rendered.contains("earlier line"), "{rendered}");
    for n in 1..=TOOL_OUTPUT_TAIL {
        assert!(rendered.contains(&format!("row {n:02}")), "{rendered}");
    }

    let mut long = ended(TOOL_OUTPUT_TAIL + 3);
    assert_eq!(fold(&long), Some(false));
    let rendered = long.draw();
    let rows: Vec<&str> = rendered
        .lines()
        .map(|row| row.trim_matches('"').trim_end())
        .collect();
    let note = rows
        .iter()
        .position(|row| *row == "[... 3 earlier lines, click to expand]")
        .unwrap_or_else(|| panic!("no note row:\n{rendered}"));
    assert!(rows[note - 1].ends_with("> !seq"), "{rendered}");
    assert_eq!(rows[note + 1], "row 04", "{rendered}");
    assert_eq!(
        rows[note + TOOL_OUTPUT_TAIL],
        format!("row {:02}", TOOL_OUTPUT_TAIL + 3),
        "{rendered}"
    );

    assert_eq!(fold(&ended(TOOL_OUTPUT_TAIL + 1)), Some(false));
}

/// A final line break does not start another line, a CRLF counts as one
/// break, and a blank line is still a line.
#[test]
fn printed_lines_counts_the_lines_output_prints() {
    for (output, lines) in [
        ("", 0),
        ("\n", 0),
        ("a", 1),
        ("a\n", 1),
        ("a\r\nb\r\n", 2),
        ("a\n  \n", 2),
    ] {
        assert_eq!(printed_lines(output), lines, "{output:?}");
    }
}

#[test]
#[serial]
fn exit_session_asks_to_save_through_the_modal() {
    run_async(async {
        let guard = TestConfigDirGuard::new("tui-exit");
        let mut ctx = chat_ctx();
        let (tx, mut rx) = seat_tui(&mut ctx);
        let mut session = Session::default();
        session.set_name("tui-exit-x7x".to_string());
        session.set_model(ctx.model.clone());
        session.set_save_session(None);
        session.mark_dirty();
        ctx.session = Some(session);
        let sessions_dir = ctx.sessions_dir_for(SessionScope::Global);
        assert!(sessions_dir.starts_with(&guard.path));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.begin_turn(".exit session", true);
        let mut handle = spawn_turn(
            ctx,
            create_abort_signal(),
            ".exit session".to_string(),
            None,
            tx,
        );

        loop {
            tokio::select! {
                biased;
                Some(msg) = rx.recv() => {
                    let prompt = matches!(msg, UiMsg::Prompt { .. });
                    harness.app.handle_msg(msg);
                    if prompt {
                        break;
                    }
                }
                joined = &mut handle => panic!("the turn ended without asking: {:?}", joined.unwrap().1),
            }
        }
        let prompt = harness.app.prompts.front().unwrap();
        assert_eq!(prompt.req.question, "Save session?");
        assert_eq!(
            prompt.kind(),
            ModalKind::Confirm {
                default: false,
                tool: false
            }
        );
        insta::assert_snapshot!("exit_session_save_modal", harness.draw());

        harness.clock.advance(debug_timing::hotkey_idle());
        assert_eq!(harness.press(KeyCode::Char('y')), None);
        assert!(harness.app.prompts.is_empty());
        let (_returned, outcome) = handle.await.unwrap();
        assert!(!outcome.exit);
        assert_eq!(outcome.error, None);
        assert!(
            sessions_dir.join("tui-exit-x7x.yaml").is_file(),
            "{outcome:?}"
        );
    });
}

/// A tool sleeping on the work task never stalls the composer, even on
/// a runtime with a single worker: the frame timer fires, and the keys
/// and a resize handled meanwhile are drawn, while the tool is still
/// running. The tool goes through `spawn_work` like a real turn; had
/// it sat on the lone worker, the time driver would wait out the whole
/// sleep and the frame with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn the_composer_stays_responsive_while_a_tool_sleeps() {
    use crate::function::{ToolIo, run_llm_function};
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const SLEEP: Duration = Duration::from_secs(2);
    let _guard = TestConfigDirGuard::new("tui-sleep");
    let bin = crate::config::paths::functions_bin_dir();
    fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("sleep_x7x");
    fs::write(
        &tool,
        format!("#!/usr/bin/env bash\nsleep {}\n", SLEEP.as_secs()),
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    // The frame timer is what is under test, so the app runs on the
    // real clock rather than the harness's manual one.
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut app = App::new(
        Arc::new(SystemClock),
        plain_config(),
        Arc::new(PromptMemory::default()),
        footer,
    )
    .unwrap();
    // Pinned as in `Harness::new`.
    app.set_no_color(true);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let (tx, _rx) = unbounded_channel();
    app.begin_turn("run the tool", false);
    let started = Instant::now();
    let handle = spawn_work(async move {
        run_llm_function(
            "sleep_x7x".to_string(),
            vec![],
            HashMap::from([("TERM".to_string(), "dumb".to_string())]),
            None,
            None,
            ToolIo::new(Arc::new(TuiSink::new(tx)), None, 0),
            None,
        )
    });

    for c in "hello".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    terminal.backend_mut().resize(60, 20);
    app.handle_input(TermInput::Resize);
    app.schedule_frame();
    app.frames.next_frame().await;
    let frame_at = started.elapsed();
    assert!(
        frame_at < SLEEP / 4,
        "the frame waited {frame_at:?} on the sleeping tool"
    );
    assert!(!handle.is_finished(), "the tool finished in {frame_at:?}");
    terminal.draw(|frame| app.render(frame)).unwrap();
    app.frames.frame_drawn();
    let rendered = terminal.backend().to_string();
    assert_eq!(app.composer_text(), "hello");
    // The app runs on the real clock here, so the elapsed seconds in
    // the status row and the throbber's frame depend on the host's speed.
    // Width-preserving: the clock's digit becomes `N` and the frame the
    // first one, so the row keeps its length and the snapshot its columns.
    let any_frame = format!("[{}] Working", SPINNER_FRAMES.concat());
    let first_frame = format!("{} Working", SPINNER_FRAMES[0]);
    let filters = vec![
        (r"Working \. \d+s", "Working . Ns"),
        (any_frame.as_str(), first_frame.as_str()),
    ];
    insta::with_settings!({ filters => filters }, {
        insta::assert_snapshot!("sleeping_tool_composer_responsive_60x20", rendered);
    });

    handle.await.unwrap().unwrap();
    assert!(started.elapsed() >= SLEEP);
}

/// A paste keeps its line breaks whichever line end the terminal
/// used: CR, CRLF and LF all split the composer the same way.
#[test]
fn a_paste_with_carriage_returns_lands_line_by_line() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_input(TermInput::Paste("a\rb\r\nc\nd".to_string()));
    assert_eq!(harness.app.composer.lines(), ["a", "b", "c", "d"]);
    assert!(
        !harness.app.composer_text().contains('\r'),
        "{:?}",
        harness.app.composer_text()
    );
}

/// A prompt entered during a turn is held and handed to the loop,
/// whose step puts it on the turn's queue and announces it; a command
/// that has to wait for the turn is only held. Alt+Up takes the newest
/// back, newest first.
#[test]
#[serial]
fn lines_entered_during_a_turn_are_queued_and_prompts_reach_the_model() {
    let sink = crate::events::RecordingSink::install();
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("hello q9d-q");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("hello q9d-q".to_string(), Vec::new()))
    );
    assert_eq!(harness.app.composer_text(), "");
    let frame = harness.draw();
    assert!(frame.contains("pending: 1"), "{frame}");
    assert!(frame.contains("hello q9d-q"), "{frame}");

    let queue = NotificationQueue::new();
    queued::queue_user_message(&queue, "hello q9d-q", Vec::new());
    assert_eq!(
        sink.drain(),
        vec![Event::QueuedInput {
            text: "hello q9d-q".to_string()
        }]
    );
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    assert!(matches!(
        &drained[0],
        crate::supervisor::notification::SystemNotification::UserMessage { text, .. }
            if text == "hello q9d-q"
    ));

    harness.type_text(".agent coder");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(
        harness.app.queued,
        vec![
            QueuedLine {
                text: "hello q9d-q".to_string(),
                images: Vec::new(),
                command: false
            },
            QueuedLine {
                text: ".agent coder".to_string(),
                images: Vec::new(),
                command: true
            },
        ]
    );
    assert!(sink.drain().is_empty());
    let frame = harness.draw();
    assert!(frame.contains("pending: 2"), "{frame}");

    let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    assert_eq!(harness.app.handle_key(alt_up), None);
    assert_eq!(harness.app.composer_text(), ".agent coder");
    // The second Alt+Up finds `.agent coder` as the draft and holds it
    // again.
    assert_eq!(
        harness.app.handle_key(alt_up),
        Some(Command::Unqueue {
            held: Some(QueuedLine::prompt("hello q9d-q", Vec::new())),
            draft: None,
        })
    );
    assert_eq!(harness.app.composer_text(), "hello q9d-q");
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: ".agent coder".to_string(),
            images: Vec::new(),
            command: true
        }]
    );
    assert!(harness.draw().contains("pending: 1"));
}

/// A command that only reads does not wait for the turn: it goes to
/// the loop to run at once, leaves nothing pending, and lands in the
/// history like a sent line.
#[test]
fn reading_commands_entered_during_a_turn_run_now() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    for line in [".info", ".help"] {
        harness.type_text(line);
        assert_eq!(
            harness.press(KeyCode::Enter),
            Some(Command::RunNow(line.to_string()))
        );
        assert_eq!(harness.app.composer_text(), "");
        assert_eq!(harness.app.history.prev(""), Some(line));
        harness.app.history.reset();
    }
    assert!(harness.app.queued.is_empty());
    assert!(!harness.draw().contains("pending:"));
}

#[test]
fn an_agent_switch_entered_during_a_turn_still_waits() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text(".agent x");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: ".agent x".to_string(),
            images: Vec::new(),
            command: true
        }]
    );
    assert!(harness.draw().contains("pending: 1"));
}

/// A session switch and a cleared conversation change what the turn
/// runs on, so each waits behind it in the order typed.
#[test]
fn session_and_conversation_changes_entered_during_a_turn_wait() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    for (pending, line) in [".session foo", ".clear messages"].iter().enumerate() {
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert_eq!(harness.app.queued.len(), pending + 1);
        assert_eq!(harness.app.queued[pending].text, *line);
        let frame = harness.draw();
        assert!(
            frame.contains(&format!("pending: {}", pending + 1)),
            "{frame}"
        );
    }
}

/// A `.set` whose key starts servers or saves the RAG waits for the turn
/// instead of being checked beside it; a plain setting does not.
#[test]
fn settings_with_side_effects_entered_during_a_turn_wait() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    let lines = [
        ".set enabled_mcp_servers x",
        ".set rag_top_k 3",
        ".set skills_enabled false",
    ];
    for line in lines {
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
    }
    let queued: Vec<&str> = harness
        .app
        .queued
        .iter()
        .map(|queued| queued.text.as_str())
        .collect();
    assert_eq!(queued, lines);
    harness.type_text(".set temperature 0.5");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::RunNow(".set temperature 0.5".to_string()))
    );
    assert_eq!(harness.app.queued.len(), lines.len());
}

/// What a command run beside the turn printed comes back as the same
/// command cell an idle run leaves; a failure adds the error cell after
/// it, as an idle run does.
#[test]
fn a_command_run_beside_the_turn_adds_its_command_cell() {
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn("explain", false);
    let output = "model                         openai:test-model\n".to_string();
    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".info".to_string(),
        result: Ok(CommandOutput::Text(output.clone())),
    });
    let Some(Cell::Command {
        name,
        output: shown,
        opened,
        rewind_barrier,
        ..
    }) = harness.app.transcript.cells().last()
    else {
        panic!("no Command cell for the command");
    };
    assert_eq!(name, ".info");
    assert_eq!(shown, &output);
    assert!(!opened);
    assert_eq!(*rewind_barrier, None);
    assert!(harness.draw().contains("openai:test-model"));

    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".info bogus".to_string(),
        result: Err("Unknown command".to_string()),
    });
    let cells = harness.app.transcript.cells();
    assert!(matches!(
        &cells[cells.len() - 2],
        Cell::Command { name, output, .. } if name == ".info bogus" && output.is_empty()
    ));
    assert!(matches!(
        cells.last(),
        Some(Cell::Error { text, .. }) if text == "Unknown command"
    ));
}

/// A command's cell arriving mid-stream cuts the reply around it: the
/// text so far stays above, and the deltas after it grow below, in view.
#[test]
fn a_command_cell_mid_stream_keeps_the_live_reply_below_it() {
    let mut harness = Harness::standalone(80, 30);
    harness.app.begin_turn("explain", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("first part c4k\n\n".to_string()));
    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".info".to_string(),
        result: Ok(CommandOutput::Text("model openai:info-c4k\n".to_string())),
    });
    harness
        .app
        .handle_msg(UiMsg::TextDelta("second part c4k".to_string()));
    harness
        .app
        .handle_msg(UiMsg::TextDelta(" newest c4k".to_string()));
    let frame = harness.draw();
    let row = |needle: &str| {
        frame
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle} is not in view:\n{frame}"))
    };
    assert!(row("info-c4k") < row("newest c4k"), "{frame}");
    assert!(row("first part c4k") < row("info-c4k"), "{frame}");

    harness.app.end_turn(false, &TurnOutcome::default());
    let replies: Vec<(&str, bool)> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Assistant { source, done, .. } => Some((source.as_str(), *done)),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies,
        [
            ("first part c4k\n\n", true),
            ("second part c4k newest c4k", true)
        ]
    );
}

/// A reply cut inside a code fence or its reasoning reads on the same
/// way in its next cell, and a round's final text replaces every cell
/// the round streamed into.
#[test]
fn a_cut_reply_carries_its_open_fence_and_takes_its_final_text_whole() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("```rust\nlet a = 1;\n".to_string()));
    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".help".to_string(),
        result: Ok(CommandOutput::Text("help\n".to_string())),
    });
    harness
        .app
        .handle_msg(UiMsg::TextDelta("let b = 2;\n```\n".to_string()));
    let Some(Cell::Assistant { source, .. }) = harness.app.transcript.cells().last() else {
        panic!("the reply did not go on below the command cell");
    };
    assert_eq!(source, "```rust\nlet b = 2;\n```\n");

    harness
        .app
        .handle_msg(UiMsg::AssistantText("the whole reply".to_string()));
    let cells = harness.app.transcript.cells();
    let replies = cells
        .iter()
        .filter(|cell| matches!(cell, Cell::Assistant { .. }))
        .count();
    assert_eq!(replies, 1);
    assert!(matches!(
        cells.last(),
        Some(Cell::Assistant { source, done: true, .. }) if source == "the whole reply"
    ));
    assert!(matches!(
        &cells[cells.len() - 2],
        Cell::Command { name, .. } if name == ".help"
    ));

    harness.app.begin_turn("think", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("<think>weighing".to_string()));
    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".help".to_string(),
        result: Ok(CommandOutput::Text("help\n".to_string())),
    });
    harness
        .app
        .handle_msg(UiMsg::TextDelta(" more</think>answer t2r".to_string()));
    let frame = harness.draw();
    assert!(frame.contains("answer t2r"), "{frame}");
    assert!(
        !frame.contains("weighing") && !frame.contains("more"),
        "{frame}"
    );
}

/// Reasoning a reply opens with shows as a folded `Thinking` row, mid
/// turn and once the reply is done, with the answer always on screen;
/// with `auto_expand_thinking` on the row starts open on the reasoning.
#[test]
fn reasoning_starts_folded_unless_auto_expand_thinking_is_on() {
    for open in [false, true] {
        let config = Arc::new(AppConfig {
            auto_expand_thinking: open,
            ..(*plain_config()).clone()
        });
        let footer = FooterInfo {
            model: "openai:test-model".to_string(),
            ..FooterInfo::default()
        };
        let mut harness = Harness::new(80, 24, config, footer);
        let header = if open {
            format!("{}Thinking", cells::EXPANDED_ARROW)
        } else {
            format!("{}Thinking", cells::COLLAPSED_ARROW)
        };
        harness.app.begin_turn("think", false);
        harness
            .app
            .handle_msg(UiMsg::TextDelta("<think>weighing w3k".to_string()));
        let frame = harness.draw();
        assert!(frame.contains(&header), "{frame}");
        assert_eq!(frame.contains("weighing w3k"), open, "{frame}");

        harness
            .app
            .handle_msg(UiMsg::TextDelta("</think>answer t2r".to_string()));
        harness.app.handle_msg(UiMsg::StreamDone);
        harness.app.end_turn(false, &TurnOutcome::default());
        let frame = harness.draw();
        assert!(frame.contains(&header), "{frame}");
        assert!(frame.contains("answer t2r"), "{frame}");
        assert_eq!(frame.contains("weighing w3k"), open, "{frame}");
    }
}

/// Thinking a provider reports apart from the reply (Claude's thinking
/// blocks) folds above the reply the same way, streamed or whole, and a
/// round that only thinks before calling a tool keeps its fold above the
/// tool row.
#[test]
fn thinking_reported_apart_from_the_reply_folds_above_it() {
    for (open, streamed) in [(false, true), (true, true), (false, false), (true, false)] {
        let config = Arc::new(AppConfig {
            auto_expand_thinking: open,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        let header = if open {
            format!("{}Thinking", cells::EXPANDED_ARROW)
        } else {
            format!("{}Thinking", cells::COLLAPSED_ARROW)
        };
        harness.app.begin_turn("think", false);
        harness
            .app
            .handle_msg(UiMsg::ThinkingText("planning p7q".to_string()));
        narrate(&mut harness, "call-1", "Call fs_read {\"path\":\"a\"}");
        harness
            .app
            .handle_msg(UiMsg::ThinkingText("weighing w3k".to_string()));
        if streamed {
            harness
                .app
                .handle_msg(UiMsg::TextDelta("answer t2r".to_string()));
            harness.app.handle_msg(UiMsg::StreamDone);
        } else {
            harness
                .app
                .handle_msg(UiMsg::AssistantText("answer t2r".to_string()));
        }
        harness.app.end_turn(false, &TurnOutcome::default());

        let cells: Vec<String> = harness
            .app
            .transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Assistant { source, .. } => Some(source.clone()),
                Cell::Tool { name, .. } => Some(format!("tool {name}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            cells,
            [
                "<think>planning p7q</think>\n\n",
                "tool fs_read",
                "<think>weighing w3k</think>\n\nanswer t2r"
            ],
            "streamed: {streamed}"
        );
        let frame = harness.draw();
        assert_eq!(frame.matches(&header).count(), 2, "{frame}");
        assert!(frame.contains("answer t2r"), "{frame}");
        assert_eq!(frame.contains("planning p7q"), open, "{frame}");
        assert_eq!(frame.contains("weighing w3k"), open, "{frame}");
        assert!(!frame.contains("<think>"), "{frame}");
    }
}

/// A streamed reply whose whole text arrives afterwards without the
/// reasoning keeps the one fold the stream opened above it.
#[test]
fn thinking_streamed_ahead_of_a_whole_reply_keeps_its_fold() {
    let mut harness = Harness::new(80, 24, plain_config(), FooterInfo::default());
    let header = format!("{}Thinking", cells::COLLAPSED_ARROW);
    harness.app.begin_turn("think", false);
    harness
        .app
        .handle_msg(UiMsg::ThinkingText("weighing w3k".to_string()));
    harness
        .app
        .handle_msg(UiMsg::TextDelta("answer t2r".to_string()));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("answer t2r".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());

    let cells: Vec<String> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Assistant { source, .. } => Some(source.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(cells, ["<think>weighing w3k</think>\n\nanswer t2r"]);
    let frame = harness.draw();
    assert_eq!(frame.matches(&header).count(), 1, "{frame}");
    assert!(frame.contains("answer t2r"), "{frame}");
}

/// Thinking reported apart from a whole reply that opens with its own
/// think span merges with it into one fold, the reported part first.
#[test]
fn thinking_reported_apart_merges_with_the_replys_own_think_span() {
    let mut harness = Harness::new(80, 24, plain_config(), FooterInfo::default());
    let header = format!("{}Thinking", cells::COLLAPSED_ARROW);
    harness.app.begin_turn("think", false);
    harness
        .app
        .handle_msg(UiMsg::ThinkingText("weighing w3k".to_string()));
    harness.app.handle_msg(UiMsg::AssistantText(
        "<think>checking c5m</think>answer t2r".to_string(),
    ));
    harness.app.end_turn(false, &TurnOutcome::default());

    let cells: Vec<String> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Assistant { source, .. } => Some(source.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        cells,
        ["<think>weighing w3k\n\nchecking c5m</think>\n\nanswer t2r"]
    );
    let frame = harness.draw();
    assert_eq!(frame.matches(&header).count(), 1, "{frame}");
    assert!(frame.contains("answer t2r"), "{frame}");
    assert!(!frame.contains("<think>"), "{frame}");
}

/// A reply that carries its reasoning as a `<think>` span (OpenAI chat and
/// compatible providers) gets one fold: the thinking phase around it adds
/// no second one.
#[test]
fn a_think_span_reply_folds_once() {
    let mut harness = Harness::new(80, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("think", false);
    harness.app.handle_msg(UiMsg::ThinkingStarted);
    harness.app.handle_msg(UiMsg::TextDelta(
        "<think>\nweighing w3k\n</think>\n\n".to_string(),
    ));
    harness.app.handle_msg(UiMsg::ThinkingStopped);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("answer t2r".to_string()));
    harness.app.handle_msg(UiMsg::StreamDone);
    harness.app.end_turn(false, &TurnOutcome::default());

    let replies = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter(|cell| matches!(cell, Cell::Assistant { .. }))
        .count();
    assert_eq!(replies, 1);
    let frame = harness.draw();
    let header = format!("{}Thinking", cells::COLLAPSED_ARROW);
    assert_eq!(frame.matches(&header).count(), 1, "{frame}");
    assert!(frame.contains("answer t2r"), "{frame}");
}

/// An open `Thinking` fold draws the reasoning in the faded style, the
/// theme's faded colour or, under `NO_COLOR`, dimmed; the answer is not.
#[test]
fn open_reasoning_is_faded_and_the_answer_is_not() {
    for no_color in [false, true] {
        let config = Arc::new(AppConfig {
            auto_expand_thinking: true,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        harness.app.set_no_color(no_color);
        harness.app.begin_turn("think", false);
        harness.app.handle_msg(UiMsg::TextDelta(
            "<think>weighing w3k</think>answer t2r".to_string(),
        ));
        harness.app.handle_msg(UiMsg::StreamDone);
        harness.app.end_turn(false, &TurnOutcome::default());
        let frame = harness.draw();
        let faded = harness.app.theme.faded;
        let cell_at = |needle: &str| {
            let (y, x) = (0..24)
                .find_map(|y| {
                    let text = row_text(&harness, y);
                    let x = text.find(needle)?;
                    Some((y, text[..x].chars().count() as u16))
                })
                .unwrap_or_else(|| panic!("no {needle:?} in {frame}"));
            harness.terminal.backend().buffer()[(x, y)].clone()
        };
        let reasoning = cell_at("weighing w3k");
        let answer = cell_at("answer t2r");
        if no_color {
            assert!(reasoning.modifier.contains(Modifier::DIM), "{frame}");
        } else {
            assert_eq!(Some(reasoning.fg), faded.fg, "{frame}");
            assert_ne!(Some(answer.fg), faded.fg, "{frame}");
        }
        assert!(!answer.modifier.contains(Modifier::DIM), "{frame}");
    }
}

/// A setting typed during a turn goes to the loop like a reading
/// command, leaving nothing pending; once checked it says when it takes
/// effect, and a bad one gets the error an idle `.set` would.
#[test]
fn a_setting_entered_during_a_turn_applies_from_the_next_turn() {
    let mut harness = Harness::standalone(100, 30);
    harness.app.begin_turn("explain", false);
    for line in [".set temperature 0.5", ".reasoning high"] {
        harness.type_text(line);
        assert_eq!(
            harness.press(KeyCode::Enter),
            Some(Command::RunNow(line.to_string()))
        );
    }
    assert!(harness.app.queued.is_empty());
    assert!(!harness.draw().contains("pending:"));

    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".set temperature 0.5".to_string(),
        result: Ok(CommandOutput::Deferred),
    });
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Command { name, output, .. })
            if name == ".set temperature 0.5"
                && output == ".set temperature 0.5 applies from the next turn\n"
    ));
    assert!(harness.draw().contains("applies from the next turn"));

    harness.app.handle_msg(UiMsg::CommandRan {
        line: ".set bogus 1".to_string(),
        result: Err("Unknown key 'bogus'".to_string()),
    });
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Error { text, .. }) if text == "Unknown key 'bogus'"
    ));
    assert!(harness.app.queued.is_empty());
}

/// Alt+Up over a draft trades places with it: the held line comes
/// out, the draft goes to the end of the queue, and the loop is told
/// to withdraw the one and offer the other.
#[test]
fn editing_a_queued_line_keeps_the_draft_on_the_queue() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("a");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("a".to_string(), Vec::new()))
    );
    harness.type_text("d");
    let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    assert_eq!(
        harness.app.handle_key(alt_up),
        Some(Command::Unqueue {
            held: Some(QueuedLine::prompt("a", Vec::new())),
            draft: Some(QueuedLine::prompt("d", Vec::new())),
        })
    );
    assert_eq!(harness.app.composer_text(), "a");
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: "d".to_string(),
            images: Vec::new(),
            command: false
        }]
    );
}

/// The strip follows the model: a line it was handed leaves the queue
/// the moment the cell is committed, so the count is right and Alt+Up
/// cannot pull a sent line back into the composer.
#[test]
fn a_line_sent_mid_turn_leaves_the_queue_at_once() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    for text in ["a", "b"] {
        harness.type_text(text);
        assert_eq!(
            harness.press(KeyCode::Enter),
            Some(Command::Queue(text.to_string(), Vec::new()))
        );
    }
    assert!(harness.draw().contains("pending: 2"));
    harness
        .app
        .handle_msg(UiMsg::QueuedInputSent("a".to_string(), Vec::new()));
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: "b".to_string(),
            images: Vec::new(),
            command: false
        }]
    );
    let frame = harness.draw();
    assert!(frame.contains("pending: 1"), "{frame}");
    assert!(frame.contains("> a (sent mid-turn)"), "{frame}");
    let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    assert_eq!(
        harness.app.handle_key(alt_up),
        Some(Command::Unqueue {
            held: Some(QueuedLine::prompt("b", Vec::new())),
            draft: None,
        })
    );
    assert_eq!(harness.app.composer_text(), "b");
    assert!(harness.app.queued.is_empty());
}

/// The moment the model is handed a queued line, the transcript gets
/// a cell for it where it was read, scrubbed like a typed line.
#[test]
fn a_line_sent_mid_turn_is_committed_as_a_scrubbed_cell() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.app.handle_msg(UiMsg::QueuedInputSent(
        "\x1b[31mred\x1b[0m".to_string(),
        Vec::new(),
    ));
    assert!(matches!(
        harness.app.transcript.cells(),
        [
            Cell::User {
                mid_turn: false,
                ..
            },
            Cell::User {
                text,
                mid_turn: true,
                opened: false,
                ..
            }
        ] if text == "red"
    ));
}

/// A user line, a reply, the line sent mid-turn, the next reply. The
/// mid-turn cell takes the prompt look with its marker after the text,
/// so it reads as sent-by-the-queue with or without colour.
fn mid_turn_transcript(harness: &mut Harness) -> String {
    harness.app.begin_turn("explain", false);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("first reply".to_string()));
    harness.app.handle_msg(UiMsg::QueuedInputSent(
        "follow-up k4e-m".to_string(),
        Vec::new(),
    ));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("second reply".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw()
}

#[test]
fn the_mid_turn_cell_takes_the_prompt_look_with_a_faded_marker() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    let frame = mid_turn_transcript(&mut harness);
    insta::assert_snapshot!("mid_turn_cell_80x24", &frame);
    let row = screen_row(&harness, "\u{258E} follow-up k4e-m (sent mid-turn)");
    let faded = harness.app.theme.faded.fg.unwrap();
    let tint = harness.app.theme.user_prompt_tint.bg.unwrap();
    let bar = harness.app.theme.user_prompt_bar.fg.unwrap();
    let buffer = harness.terminal.backend().buffer();
    assert_eq!(
        (buffer[(0, row)].fg, buffer[(0, row)].bg),
        (bar, tint),
        "{frame}"
    );
    let text = &buffer[(2, row)];
    assert_eq!((text.fg, text.bg), (Color::Reset, tint), "{frame}");
    assert!(text.modifier.contains(Modifier::BOLD), "{frame}");
    assert!(!text.modifier.contains(Modifier::DIM), "{frame}");
    let marker = &buffer[(18, row)];
    assert_eq!(marker.symbol(), "(", "{frame}");
    assert_eq!((marker.fg, marker.bg), (faded, tint), "{frame}");
    assert!(!marker.modifier.contains(Modifier::BOLD), "{frame}");
    let typed = screen_row(&harness, "\u{258E} explain");
    let text = &buffer[(2, typed)];
    assert!(text.modifier.contains(Modifier::BOLD), "{frame}");
    assert!(!text.modifier.contains(Modifier::DIM), "{frame}");
    let placeholder = &buffer[(1, COMPOSER_TEXT_ROW)];
    assert_eq!(placeholder.symbol(), "T", "{frame}");
    assert_eq!(placeholder.fg, faded, "{frame}");
    assert_eq!(
        Some(placeholder.bg),
        harness.app.theme.surface_raised.bg,
        "{frame}"
    );
}

#[test]
fn the_mid_turn_marker_survives_no_color() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(true);
    let frame = mid_turn_transcript(&mut harness);
    insta::assert_snapshot!("mid_turn_cell_nocolor_80x24", &frame);
    assert!(frame.contains("(sent mid-turn)"), "{frame}");
    let row = screen_row(&harness, "> follow-up k4e-m (sent mid-turn)");
    let buffer = harness.terminal.backend().buffer();
    let text = &buffer[(2, row)];
    assert!(text.modifier.contains(Modifier::BOLD), "{frame}");
    assert!(!text.modifier.contains(Modifier::DIM), "{frame}");
    assert!(
        buffer[(18, row)].modifier.contains(Modifier::DIM),
        "{frame}"
    );
    let placeholder = &buffer[(1, COMPOSER_TEXT_ROW)];
    assert_eq!(placeholder.symbol(), "T", "{frame}");
    assert!(placeholder.modifier.contains(Modifier::DIM), "{frame}");
    assert_eq!(placeholder.bg, Color::Reset, "{frame}");
}

/// Esc during a turn interrupts it and keeps what was lined up behind
/// it, which runs next rather than being thrown away. The second held
/// line went in through the palette, which the queue closes: the Esc
/// that follows reaches the turn, not a band.
#[test]
fn esc_during_a_turn_keeps_the_queued_lines_to_send_next() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("later");
    harness.press(KeyCode::Enter);
    harness.type_text(".macro");
    assert!(palette(&harness).is_some());
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.queued.len(), 2);
    assert!(harness.app.composer.is_empty());
    assert!(palette(&harness).is_none());
    assert_eq!(harness.app.vi_mode, None);
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    assert_eq!(harness.app.queued.len(), 2);
    let frame = harness.draw();
    assert!(!frame.contains("Dropped"), "{frame}");
    assert!(frame.contains("pending: 2"), "{frame}");
}

/// Ctrl+C during a turn is the hard stop: it drops what was lined up
/// behind the turn and says so.
#[test]
fn ctrl_c_during_a_turn_drops_the_queued_lines_with_a_notice() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("later");
    harness.press(KeyCode::Enter);
    harness.type_text(".macro");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.queued.len(), 2);
    assert_eq!(
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(Command::InterruptDroppingHeld)
    );
    assert!(harness.app.queued.is_empty());
    let frame = harness.draw();
    assert!(frame.contains("Dropped 2 queued line(s)"), "{frame}");
    assert!(!frame.contains("pending:"), "{frame}");
}

/// Ctrl+D during a turn quits, and what was lined up behind the turn
/// goes the same way as on an interrupt, with the same notice.
#[test]
fn a_quit_drops_the_queued_lines_with_a_notice() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("later");
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.queued.len(), 1);
    let quit = harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(quit, Some(Command::Quit));
    assert!(harness.app.queued.is_empty());
    let frame = harness.draw();
    assert!(frame.contains("Dropped 1 queued line(s)"), "{frame}");
}

/// A line queued after a Ctrl+C, before the turn actually ends, survives
/// the reconcile even when the dropped one is still on the queue the
/// turn hands back.
#[test]
#[serial]
fn a_line_queued_after_an_interrupt_survives_the_reconcile() {
    let mut harness = Harness::standalone(80, 24);
    let queue = NotificationQueue::new();
    harness.app.begin_turn("explain", false);
    harness.type_text("a");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("a".to_string(), Vec::new()))
    );
    queued::queue_user_message(&queue, "a", Vec::new());
    assert_eq!(
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(Command::InterruptDroppingHeld)
    );
    assert!(harness.app.queued.is_empty());
    harness.type_text("b");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("b".to_string(), Vec::new()))
    );
    queued::queue_user_message(&queue, "b", Vec::new());

    reconcile_queue(&mut harness.app.queued, &take_user_messages(&queue));
    let texts: Vec<&str> = harness.app.queued.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, ["b"]);
}

/// The lines left over at the end of a turn go on the queue of the
/// context that came back, the one the next turn clones. A `.agent`
/// turn hands back a context with a fresh queue, and what the end of
/// the turn put on the old one would never be taken again.
#[test]
fn leftover_lines_are_carried_on_the_returned_contexts_queue() {
    let mut harness = Harness::standalone(80, 24);
    let mut ctx = chat_ctx();
    let finished = Arc::clone(&ctx.notification_queue);
    harness.app.begin_turn(".agent helper", true);
    harness.type_text("first q9d-a");
    harness.press(KeyCode::Enter);
    harness.type_text("second q9d-b");
    harness.press(KeyCode::Enter);
    carry_over(&finished, &harness.app.queued);
    ctx.notification_queue = Arc::new(NotificationQueue::new());
    harness.app.end_turn(true, &TurnOutcome::default());

    reconcile_queue(&mut harness.app.queued, &take_user_messages(&finished));
    assert_eq!(harness.app.queued.len(), 2);
    let next = harness.app.queued.remove(0);
    assert_eq!(next.text, "first q9d-a");
    carry_over(&ctx.notification_queue, &harness.app.queued);
    assert_eq!(
        take_user_messages(&ctx.notification_queue),
        [QueuedLine::prompt("second q9d-b", Vec::new())]
    );
    assert!(take_user_messages(&finished).is_empty());
}

/// The readline chords a user reaches for first, sent through the
/// app's key handling, edit the composer and an input question's
/// field alike. Each starts from a line with a cut to paste back and
/// an edit to undo, the cursor inside a word; a marker typed after
/// the chord shows where the cursor went.
#[test]
fn readline_chords_edit_the_composer_and_an_input_field() {
    use ratatui_textarea::CursorMove;
    let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
    let ctrl = |c: char| key(KeyCode::Char(c), KeyModifiers::CONTROL);
    let alt = |c: char| key(KeyCode::Char(c), KeyModifiers::ALT);
    let marker = key(KeyCode::Char('|'), KeyModifiers::NONE);
    let chords = [
        alt('f'),
        alt('b'),
        ctrl('w'),
        ctrl('u'),
        ctrl('k'),
        ctrl('y'),
        ctrl('e'),
    ];

    let composer_after = |chord: Option<KeyEvent>| {
        let mut harness = Harness::standalone(80, 24);
        harness.app.composer.set_text("alpha beta gamma delta");
        harness.app.composer.input(ctrl('w'));
        harness.app.composer.move_cursor(keys::ViMotion::Head);
        harness
            .app
            .composer
            .move_cursor(keys::ViMotion::WordForward);
        harness.app.composer.move_cursor(keys::ViMotion::Forward);
        for key in chord.into_iter().chain([marker]) {
            assert_eq!(harness.app.handle_key(key), None, "{key:?}");
        }
        harness.app.composer_text()
    };
    let unmoved = composer_after(None);
    assert_eq!(unmoved, "alpha b|eta gamma ");
    for chord in chords {
        assert_ne!(
            composer_after(Some(chord)),
            unmoved,
            "{chord:?} in the composer"
        );
    }

    let mut harness = Harness::standalone(80, 24);
    let req = PromptRequest::new(PromptAction::Input, "Session name:", Origin::detached());
    let asker = ask_on_a_thread(&mut harness, req);
    let mut field_after = |chord: Option<KeyEvent>| {
        let field = harness
            .app
            .prompts
            .front_mut()
            .unwrap()
            .field
            .as_mut()
            .unwrap();
        *field = new_field(false);
        field.insert_str("alpha beta gamma delta");
        field.delete_word();
        field.move_cursor(CursorMove::Head);
        field.move_cursor(CursorMove::WordForward);
        field.move_cursor(CursorMove::Forward);
        for key in chord.into_iter().chain([marker]) {
            assert_eq!(harness.app.key_context().modal, Some(ModalKind::Input));
            assert_eq!(harness.app.handle_key(key), None, "{key:?}");
        }
        let field = harness.app.prompts.front().unwrap().field.as_ref().unwrap();
        field.lines().join("\n")
    };
    let unmoved = field_after(None);
    assert_eq!(unmoved, "alpha b|eta gamma ");
    for chord in chords {
        assert_ne!(field_after(Some(chord)), unmoved, "{chord:?} in the field");
    }
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
}

/// Ctrl+U cuts from the cursor back to the start of its own line of a
/// multi-line draft, leaving the other lines alone, and at the start
/// of a line joins it to the one above; Ctrl+Y pastes the cut back.
#[test]
fn ctrl_u_cuts_back_to_the_start_of_the_cursor_line() {
    let ctrl = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .composer
        .set_text("first line\nsecond line\nthird");
    harness.app.composer.move_cursor(keys::ViMotion::Up);
    harness.app.composer.move_cursor(keys::ViMotion::Head);
    harness
        .app
        .composer
        .move_cursor(keys::ViMotion::WordForward);
    assert_eq!(harness.app.handle_key(ctrl('u')), None);
    assert_eq!(harness.app.composer_text(), "first line\nline\nthird");
    assert_eq!(harness.app.handle_key(ctrl('u')), None);
    assert_eq!(harness.app.composer_text(), "first lineline\nthird");
    harness.type_text("|");
    assert_eq!(harness.app.composer_text(), "first line|line\nthird");
}

/// Ctrl+U in a question's text field cuts back to the start of the
/// field and leaves the composer alone.
#[test]
fn ctrl_u_cuts_back_to_the_start_of_an_input_field() {
    let ctrl = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    let req = PromptRequest::new(PromptAction::Input, "Name:", Origin::detached());
    let asker = ask_on_a_thread(&mut harness, req);
    harness.type_text("alpha beta");
    harness
        .app
        .prompts
        .front_mut()
        .unwrap()
        .field
        .as_mut()
        .unwrap()
        .move_cursor(ratatui_textarea::CursorMove::WordBack);
    assert_eq!(harness.app.handle_key(ctrl('u')), None);
    let field = harness.app.prompts.front().unwrap().field.as_ref().unwrap();
    assert_eq!(field.lines(), ["beta"]);
    assert_eq!(harness.app.composer_text(), "draft");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
}

/// Ctrl+_, as a legacy terminal sends it (one byte that also stands
/// for Ctrl+/ and Ctrl+7) or a kitty-protocol one does (Ctrl+Shift+-),
/// undoes the last edit in the composer and in a question's text field.
#[test]
fn ctrl_underscore_undoes_in_the_composer_and_the_text_field() {
    let ctrl = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let kitty = KeyEvent::new(
        KeyCode::Char('-'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    for undo in [ctrl('_'), ctrl('/'), ctrl('7'), kitty] {
        let mut harness = Harness::standalone(80, 24);
        harness.type_text("alpha beta");
        assert_eq!(harness.app.handle_key(ctrl('w')), None);
        assert_eq!(harness.app.composer_text(), "alpha ");
        assert_eq!(harness.app.handle_key(undo), None, "{undo:?}");
        assert_eq!(harness.app.composer_text(), "alpha beta", "{undo:?}");

        let req = PromptRequest::new(PromptAction::Input, "Name:", Origin::detached());
        let asker = ask_on_a_thread(&mut harness, req);
        harness.type_text("gamma delta");
        assert_eq!(harness.app.handle_key(ctrl('w')), None);
        assert_eq!(harness.app.handle_key(undo), None, "{undo:?}");
        let field = harness.app.prompts.front().unwrap().field.as_ref().unwrap();
        assert_eq!(field.lines(), ["gamma delta"], "{undo:?}");
        assert_eq!(harness.app.composer_text(), "alpha beta", "{undo:?}");
        assert_eq!(harness.press(KeyCode::Esc), None);
        assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
    }
}

/// Alt+D cuts the word after the cursor in the composer, in Vim insert
/// mode, and in a question's text field.
#[test]
fn alt_d_cuts_the_next_word_in_the_composer_vim_insert_and_the_text_field() {
    let alt_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);
    for (mut harness, mode) in [
        (Harness::standalone(80, 24), None),
        (vi_harness(), Some(ViMode::Insert)),
    ] {
        harness.type_text("alpha beta gamma");
        harness.app.composer.move_cursor(keys::ViMotion::Head);
        assert_eq!(harness.app.handle_key(alt_d), None);
        assert_eq!(harness.app.composer_text(), " beta gamma");
        assert_eq!(harness.app.vi_mode, mode);
    }

    let mut harness = Harness::standalone(80, 24);
    let req = PromptRequest::new(PromptAction::Input, "Name:", Origin::detached());
    let asker = ask_on_a_thread(&mut harness, req);
    harness.type_text("alpha beta");
    let field = harness
        .app
        .prompts
        .front_mut()
        .unwrap()
        .field
        .as_mut()
        .unwrap();
    field.move_cursor(ratatui_textarea::CursorMove::Head);
    assert_eq!(harness.app.handle_key(alt_d), None);
    let field = harness.app.prompts.front().unwrap().field.as_ref().unwrap();
    assert_eq!(field.lines(), [" beta"]);
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
}

fn list_request(action: PromptAction, tool: Option<&str>) -> PromptRequest {
    PromptRequest {
        options: ["alpha", "beta", "gamma"].map(str::to_string).to_vec(),
        tool: tool.map(str::to_string),
        ..PromptRequest::new(action, "Pick one q9d-s", Origin::detached())
    }
}

/// A background job still writing after its turn ended shares one
/// trailing cell per call, bounded in bytes, instead of a cell per
/// pipe read.
#[test]
fn out_of_turn_tool_output_shares_one_bounded_cell() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    let cells_before = harness.app.transcript.len();
    harness.app.transcript.append_tool_output(
        harness.app.turn_first_cell(),
        harness.app.turn.is_some(),
        Some("bg".to_string()),
        b"first-q7k\n",
    );
    harness.app.transcript.append_tool_output(
        harness.app.turn_first_cell(),
        harness.app.turn.is_some(),
        Some("bg".to_string()),
        b"second-q7k\n",
    );
    assert_eq!(harness.app.transcript.len(), cells_before + 1);
    let Some(Cell::Text { tail, .. }) = harness.app.transcript.cells().last() else {
        panic!("the output did not land in a text cell");
    };
    assert_eq!(tail.lines, ["first-q7k", "second-q7k"]);

    let line = format!("{}\n", "z".repeat(LATE_OUTPUT_LIMIT / 4));
    for _ in 0..12 {
        harness.app.transcript.append_tool_output(
            harness.app.turn_first_cell(),
            harness.app.turn.is_some(),
            Some("bg".to_string()),
            line.as_bytes(),
        );
    }
    assert_eq!(harness.app.transcript.len(), cells_before + 1);
    let Some(Cell::Text { tail, .. }) = harness.app.transcript.cells().last() else {
        panic!("the output did not stay in its text cell");
    };
    let total: usize = tail.lines.iter().map(|line| line.len() + 1).sum();
    assert!(total <= LATE_OUTPUT_LIMIT, "{total} bytes kept");
    assert!(
        !tail.lines.iter().any(|line| line.contains("q7k")),
        "the oldest lines were kept"
    );
}

#[test]
fn a_resize_and_back_reflows_without_duplicating_rows() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.app.handle_msg(UiMsg::TextDelta(
        "A first paragraph long enough to wrap when the screen is narrow, which is \
         what a resize does to it.\n\n- one bullet\n- two bullets\n\nA closing line."
            .to_string(),
    ));
    harness.app.handle_msg(UiMsg::StreamDone);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.app.handle_msg(UiMsg::Notice {
        kind: NoticeKind::Checkpoint,
        text: "checkpoint saved".to_string(),
    });

    let wide = harness.draw();
    insta::assert_snapshot!("resize_80x24", &wide);
    harness.resize(40, 24);
    let narrow = harness.draw();
    insta::assert_snapshot!("resize_40x24", &narrow);
    harness.resize(80, 24);
    let wide_again = harness.draw();

    assert_eq!(wide, wide_again);
    assert_ne!(wide, narrow);
    assert_eq!(duplicated_adjacent_rows(&wide), 0, "{wide}");
    assert_eq!(duplicated_adjacent_rows(&narrow), 0, "{narrow}");
}

#[test]
fn every_widget_survives_a_tiny_screen() {
    for (width, height) in [(1, 1), (0, 0), (3, 2), (10, 3)] {
        let mut harness = Harness::standalone(width, height);
        harness.render();
        harness.app.begin_turn("hi", false);
        narrate(
            &mut harness,
            "call-1",
            "Call fs_read \u{2714}\u{fe0f} {\"path\":\"x\"}",
        );
        start_tool(&mut harness, "call-1", "fs_read", None);
        tool_output(&mut harness, "call-1", "\u{2714}\u{fe0f} done\n");
        harness.render();
        finish_tool(&mut harness, "call-1", true, None);
        harness.app.handle_key(ctrl(KeyCode::Up));
        harness.render();
        harness
            .app
            .handle_msg(UiMsg::TextDelta("reply".to_string()));
        harness
            .app
            .handle_msg(UiMsg::UsageUpdated("12 tokens".to_string()));
        harness
            .app
            .handle_msg(UiMsg::TodoUpdated(todo_list("", todo_items())));
        harness.app.handle_key(ctrl(KeyCode::Char('x')));
        harness.render();
        harness.app.handle_key(ctrl(KeyCode::Char('x')));
        harness.press(KeyCode::PageUp);
        harness.app.transcript.push(Cell::user("late"));
        harness.render();
        let _asker = ask_on_a_thread(&mut harness, confirm_request(Some("fs_write")));
        harness.render();
        harness.press(KeyCode::Esc);
    }
}

#[test]
fn the_footer_strips_the_right_prompt_colours() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::UsageUpdated(
        "\x1b[36m[low] \x1b[35m$0.0012 \x1b[0m".to_string(),
    ));
    let rendered = harness.draw();
    assert!(rendered.contains("[low] $0.0012"), "{rendered}");
    assert!(!rendered.contains('\x1b'), "{rendered:?}");
}

#[test]
fn a_pending_prefill_lands_in_the_composer_on_idle_return() {
    let mut ctx = chat_ctx();
    ctx.pending_prefill = Some("edited line".to_string());
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    assert_eq!(harness.app.composer_text(), "edited line");
    assert_eq!(ctx.pending_prefill, None);
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("edited line".to_string(), Vec::new()))
    );
    assert_eq!(harness.app.composer_text(), "");
}

/// The status row animates while a turn runs: the throbber's next frame
/// is asked for after the scheduler forgets the frame just drawn, so it
/// is not wiped with it, and each interval turns the glyph. Idle, no
/// frame is asked for.
#[test]
fn the_status_row_animates_while_a_turn_runs() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("work", false);
    let first = harness.draw();
    assert!(
        first.contains(&format!("{} Working . 0s", SPINNER_FRAMES[0])),
        "{first}"
    );
    harness.app.frame_drawn();
    let due = harness.app.frames.due_at().expect("a tick is pending");
    assert_eq!(due, harness.clock.now() + THROBBER_INTERVAL);
    harness.clock.advance(THROBBER_INTERVAL);
    let next = harness.draw();
    assert!(
        next.contains(&format!("{} Working . 0s", SPINNER_FRAMES[1])),
        "{next}"
    );
    harness.clock.advance(STATUS_TICK - THROBBER_INTERVAL);
    let rendered = harness.draw();
    assert!(
        rendered.contains(&format!(
            "{} Working . 1s  Esc to interrupt",
            SPINNER_FRAMES[0]
        )),
        "{rendered}"
    );

    harness.app.end_turn(false, &TurnOutcome::default());
    harness.render();
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);
}

/// A job row still running with no turn keeps its throbber turning and
/// is drawn anew each frame; once the job ends, idle asks for nothing.
#[test]
fn a_running_job_row_animates_while_idle() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    harness.clock.advance(Duration::from_secs(12));
    let frame = harness.draw();
    assert!(
        frame.contains(&format!("job_1a2b3c4d  {} running 12s", SPINNER_FRAMES[0])),
        "{frame}"
    );
    harness.app.frame_drawn();
    assert_eq!(
        harness.app.frames.due_at(),
        Some(harness.clock.now() + THROBBER_INTERVAL)
    );
    harness.clock.advance(THROBBER_INTERVAL);
    let frame = harness.draw();
    assert!(
        frame.contains(&format!("job_1a2b3c4d  {} running 12s", SPINNER_FRAMES[1])),
        "{frame}"
    );

    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
        ok: true,
        error: None,
        root: true,
    });
    harness.draw();
    harness.app.frame_drawn();
    // The job's toast still asks for the frames that fade and close it.
    assert_eq!(
        harness.app.frames.due_at(),
        Some(harness.clock.now() + TOAST_SHOW - TOAST_FADE)
    );
    // The toast would cover the row, so it is let run out first.
    harness.clock.advance(TOAST_SHOW);
    let frame = harness.draw();
    assert!(frame.contains("job_1a2b3c4d  done"), "{frame}");
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);
}

/// An open tasks pop-up asks for a read every tick, but not while the
/// pager it opened covers it and nothing of it is drawn.
#[test]
fn the_roster_ticks_only_while_no_pager_covers_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('t')));
    harness.render();
    harness.app.frame_drawn();
    assert!(harness.app.frames.due_at().is_some(), "no roster tick");

    harness.app.handle_key(ctrl(KeyCode::Char('t')));
    assert!(harness.app.pager().is_some());
    harness.render();
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);
}

/// Ctrl+G is bound to nothing: no roster, and the draft stays as typed.
#[test]
fn ctrl_g_neither_opens_the_roster_nor_types() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    harness.app.handle_key(ctrl(KeyCode::Char('g')));
    assert!(harness.app.roster().is_none());
    assert_eq!(harness.app.composer_text(), "draft");
}

#[test]
fn the_status_row_names_thinking_and_the_running_tool() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("work", false);
    harness.app.handle_msg(UiMsg::ThinkingStarted);
    harness.clock.advance(Duration::from_secs(3));
    let rendered = harness.draw();
    assert!(rendered.contains("Thinking for 3s"), "{rendered}");

    harness
        .app
        .handle_msg(UiMsg::ToolRunning(Some("execute_command".to_string())));
    harness.clock.advance(Duration::from_secs(9));
    let rendered = harness.draw();
    assert!(
        rendered.contains(&format!(
            "{} Working . 12s . execute_command  Esc to interrupt",
            SPINNER_FRAMES[0]
        )),
        "{rendered}"
    );
    assert!(!rendered.contains("Running"), "{rendered}");
    harness.app.handle_msg(UiMsg::ToolRunning(None));
    harness.app.handle_msg(UiMsg::ThinkingStopped);
    let rendered = harness.draw();
    assert!(rendered.contains("Working . 12s  Esc"), "{rendered}");
}

/// Once the teardown task owns the context the keys that would start
/// something new (a line, the editor, an interrupt, another quit) are
/// inert, typing still works, and the strip says what is happening.
#[test]
fn teardown_keys_do_nothing_new_and_the_strip_says_leaving() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    harness.app.begin_exit();
    assert!(harness.app.key_context().turn_running);
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.press(KeyCode::Esc), None);
    for c in ['o', 'd', 'c'] {
        assert_eq!(
            harness
                .app
                .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)),
            None,
            "Ctrl+{c} during teardown"
        );
    }
    harness.type_text("!");
    assert_eq!(harness.app.composer_text(), "draft!");
    let rendered = harness.draw();
    assert!(rendered.contains("Leaving..."), "{rendered}");
}

#[test]
fn only_root_tool_hooks_drive_the_status_row() {
    let (tx, mut rx) = unbounded_channel();
    let sink = TuiSink::new(tx);
    let hook = |origin: Origin| Event::ToolStarted {
        origin,
        name: "fs_write".to_string(),
        call_id: String::new(),
        args: "{}".to_string(),
    };
    sink.on_event(&hook(Origin {
        agent_id: Some("agent_1".to_string()),
        depth: 1,
        node: None,
    }));
    assert!(matches!(
        rx.try_recv(),
        Ok(UiMsg::ChildToolStarted { agent_id, .. }) if agent_id == "agent_1"
    ));
    sink.on_event(&hook(Origin {
        agent_id: None,
        depth: 1,
        node: None,
    }));
    assert!(rx.try_recv().is_err());
    sink.on_event(&hook(Origin::detached()));
    assert!(matches!(
        rx.try_recv(),
        Ok(UiMsg::ToolRunning(Some(tool))) if tool == "fs_write"
    ));
}

/// A child agent's tool output stays out of the root transcript, as
/// the REPL keeps it off the terminal; the root's own still lands.
#[test]
fn only_root_tool_output_reaches_the_transcript() {
    use crate::events::OutputStream;
    use crate::turn::UiSink;
    let (tx, mut rx) = unbounded_channel();
    let sink = TuiSink::new(tx);
    sink.tool_output(Some("child-c3t"), OutputStream::Stdout, 1, b"child line\n");
    sink.tool_output(None, OutputStream::Stderr, 2, b"grandchild line\n");
    assert!(rx.try_recv().is_err(), "a child's output reached the UI");
    sink.tool_output(Some("root-c3t"), OutputStream::Stdout, 0, b"root line\n");
    assert!(matches!(
        rx.try_recv(),
        Ok(UiMsg::ToolOutput { call_id: Some(id), bytes })
            if id == "root-c3t" && bytes == b"root line\n"
    ));
}

/// Thinking events reach the status row through the sink, the same
/// way the tool hooks do.
#[test]
fn thinking_events_pass_through_the_sink() {
    let (tx, mut rx) = unbounded_channel();
    let sink = TuiSink::new(tx);
    sink.on_event(&Event::ThinkingStarted {
        origin: Origin::detached(),
    });
    assert!(matches!(rx.try_recv(), Ok(UiMsg::ThinkingStarted)));
    sink.on_event(&Event::ThinkingStopped {
        origin: Origin::detached(),
    });
    assert!(matches!(rx.try_recv(), Ok(UiMsg::ThinkingStopped)));
    assert!(rx.try_recv().is_err());
}

/// A child agent's reasoning says nothing about what the root is
/// doing, so only root-origin thinking events reach the status row.
#[test]
fn a_child_agents_thinking_never_drives_the_status_row() {
    let (tx, mut rx) = unbounded_channel();
    let sink = TuiSink::new(tx);
    let child = Origin {
        agent_id: Some("agent_c".into()),
        depth: 1,
        node: None,
    };
    sink.on_event(&Event::ThinkingStarted {
        origin: child.clone(),
    });
    sink.on_event(&Event::ThinkingText {
        text: "a child's reasoning".into(),
        origin: child.clone(),
    });
    sink.on_event(&Event::ThinkingStopped { origin: child });
    assert!(rx.try_recv().is_err(), "a child's thinking reached the UI");
    sink.on_event(&Event::ThinkingStarted {
        origin: Origin::detached(),
    });
    assert!(matches!(rx.try_recv(), Ok(UiMsg::ThinkingStarted)));
    sink.on_event(&Event::ThinkingText {
        text: "the root's reasoning".into(),
        origin: Origin::detached(),
    });
    assert!(matches!(
        rx.try_recv(),
        Ok(UiMsg::ThinkingText(text)) if text == "the root's reasoning"
    ));
}

/// Emitters paint notices for the REPL (`error_text`, a leading
/// newline for spacing); the sink strips that so the cell shows the
/// words on its first row and no escape bytes.
#[test]
fn a_painted_notice_reaches_the_frame_as_plain_words() {
    use crate::turn::UiSink;
    let (tx, mut rx) = unbounded_channel();
    let sink = TuiSink::new(tx);
    sink.notice(
        NoticeKind::Interrupted,
        "\n\x1b[31mResponse interrupted\x1b[0m",
    );
    let mut harness = Harness::standalone(40, 10);
    harness.app.handle_msg(rx.try_recv().unwrap());
    let frame = harness.draw();
    let first_row = frame.lines().next().unwrap();
    assert!(first_row.contains("Response interrupted"), "{frame}");
    assert!(!frame.contains("[31m"), "{frame}");
}

/// Cells drawn as plain lines are scrubbed at the draw whatever path
/// fed them: a user line, an error and a notice pushed straight into
/// the transcript show their words and no escape or format bytes.
#[test]
fn plain_cells_are_scrubbed_when_drawn() {
    let mut harness = Harness::standalone(60, 14);
    harness.app.begin_turn("hi\x1b[2Jthere\u{200b}u7p", false);
    harness.app.transcript.push(Cell::Error {
        text: "\x1b[31mbroken\x1b[0m e7p".to_string(),
        cache: LineCache::default(),
    });
    harness.app.transcript.push(Cell::notice(
        NoticeKind::Routing,
        "\x1b]8;;x\x07note\x1b]8;;\x07 n7p".to_string(),
    ));
    let frame = harness.draw();
    for word in ["> hithereu7p", "broken e7p", "note n7p"] {
        assert!(frame.contains(word), "{word:?} missing:\n{frame}");
    }
    assert!(
        !frame.contains('\x1b') && !frame.contains('\u{200b}'),
        "{frame}"
    );
}

/// The final text of a reply is authoritative: it replaces whatever
/// the stream had accumulated and closes the cell.
#[test]
fn assistant_text_replaces_an_open_stream_cell() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hi", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("partial".to_string()));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("the whole reply".to_string()));
    assert_eq!(harness.app.transcript.len(), 2);
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Assistant { source, done: true, .. } if source == "the whole reply"
    ));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("a second reply".to_string()));
    assert_eq!(harness.app.transcript.len(), 3);
}

/// A cell pushed while the reply streams (a background job's output
/// here) lands after the reply, and the next delta still extends the
/// reply rather than opening a second one.
#[test]
fn a_stream_survives_a_cell_pushed_between_deltas() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hi", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("Hello".to_string()));
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"job noise\n".to_vec(),
    });
    harness
        .app
        .handle_msg(UiMsg::TextDelta(" world".to_string()));
    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 3);
    assert!(matches!(
        &cells[1],
        Cell::Assistant { source, done: false, .. } if source == "Hello world"
    ));
    assert!(matches!(
        &cells[2],
        Cell::Text { call_id: None, tail, .. } if tail.lines == ["job noise"]
    ));
    harness.app.handle_msg(UiMsg::StreamDone);
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Assistant { done: true, .. }
    ));
    harness.app.handle_msg(UiMsg::TextDelta("next".to_string()));
    assert_eq!(harness.app.transcript.len(), 4);
}

/// Undoing past the streaming cell forgets it; a later delta opens a
/// fresh cell instead of writing into whatever took its index.
#[test]
fn truncating_past_the_stream_cell_forgets_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hi", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("partial".to_string()));
    harness.app.transcript.truncate(1);
    harness.app.transcript.push(Cell::notice(
        NoticeKind::ToolWarning,
        "took the slot".to_string(),
    ));
    harness
        .app
        .handle_msg(UiMsg::TextDelta("fresh".to_string()));
    let cells = harness.app.transcript.cells();
    assert!(matches!(&cells[1], Cell::Notice { .. }));
    assert!(matches!(
        &cells[2],
        Cell::Assistant { source, done: false, .. } if source == "fresh"
    ));
}

#[test]
fn chrome_colours_are_dropped_under_no_color_but_attributes_stay() {
    for kind in [
        ChromeKind::Notice(NoticeKind::ToolWarning),
        ChromeKind::Error,
    ] {
        assert!(chrome_style(kind, false).fg.is_some(), "{kind:?}");
        assert_eq!(chrome_style(kind, true).fg, None, "{kind:?}");
    }
    let dim = ChromeKind::Notice(NoticeKind::Checkpoint);
    for no_color in [false, true] {
        let style = chrome_style(dim, no_color);
        assert_eq!(style.fg, None);
        assert!(style.add_modifier.contains(Modifier::DIM));
    }
}

/// The transcript's cells take the colour decision from the same
/// switch the composer does, so one flip covers the whole frame.
#[test]
fn a_drawn_error_cell_follows_the_no_color_switch() {
    for (no_color, fg) in [(false, Color::Red), (true, Color::Reset)] {
        let mut harness = Harness::standalone(60, 12);
        harness.app.set_no_color(no_color);
        harness.app.transcript.push(Cell::Error {
            text: "broken q8c".to_string(),
            cache: LineCache::default(),
        });
        let frame = harness.draw();
        let row = screen_row(&harness, "broken q8c");
        let buffer = harness.terminal.backend().buffer();
        assert_eq!(buffer[(0, row)].fg, fg, "{no_color}: {frame}");
    }
}

/// The colour and attributes of the cell where `needle` starts in the
/// last frame drawn, searched from the bottom up so the chrome under the
/// transcript is found before the welcome block's text above it.
fn style_at(harness: &Harness, needle: &str) -> (Color, Modifier) {
    let buffer = harness.terminal.backend().buffer();
    let area = buffer.area;
    let chars: Vec<String> = needle.chars().map(String::from).collect();
    for y in (0..area.height).rev() {
        for x in 0..area.width {
            let fits = usize::from(area.width - x) >= chars.len();
            if fits
                && (x..)
                    .zip(&chars)
                    .all(|(column, c)| buffer[(column, y)].symbol() == c.as_str())
            {
                let cell = &buffer[(x, y)];
                return (cell.fg, cell.modifier);
            }
        }
    }
    panic!("no cell starts {needle:?}:\n{buffer:?}");
}

/// The chrome's parts as drawn: the rule, the idle hint, the footer and
/// the todo panel on an idle frame, then the status row and the queued
/// preview during a turn.
fn chrome_styles(no_color: bool) -> Vec<(&'static str, (Color, Modifier))> {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(no_color);
    harness.app.todo.set(todo_list("ship it", todo_items()));
    harness.app.todo.toggle();
    let idle = harness.draw();
    let rule_row = screen_row(&harness, &fitted(IDLE_STATUS_WITH_HELP, 80)) - 1;
    assert!(
        row_text(&harness, rule_row) == ratatui::symbols::line::HORIZONTAL.repeat(80),
        "{idle}"
    );
    let rule = harness.terminal.backend().buffer()[(0, rule_row)].clone();
    let mut styles = vec![
        ("rule", (rule.fg, rule.modifier)),
        ("hint key", style_at(&harness, "? = keys")),
        ("hint label", style_at(&harness, "= keys")),
        ("footer field", style_at(&harness, "openai:test-model")),
        ("footer separator", style_at(&harness, ". no session")),
        ("todo goal", style_at(&harness, "ship it")),
        ("todo done", style_at(&harness, "[x] wire")),
        ("todo open", style_at(&harness, "[ ] snapshot")),
    ];
    harness.app.begin_turn("read it", false);
    harness
        .app
        .handle_msg(UiMsg::ToolRunning(Some("fs_read".to_string())));
    harness.app.queued.push(QueuedLine {
        text: "later q2w".to_string(),
        images: Vec::new(),
        command: false,
    });
    harness.draw();
    styles.extend([
        ("throbber", style_at(&harness, SPINNER_FRAMES[0])),
        ("runtime", style_at(&harness, "Working . 0s . fs_read")),
        ("interrupt key", style_at(&harness, "Esc to interrupt")),
        ("queued header", style_at(&harness, "pending: 1")),
        ("queued text", style_at(&harness, "later q2w")),
    ]);
    styles
}

/// Each distinction the chrome draws carries a colour rather than an
/// attribute alone, and the rule takes the theme's rule colour.
#[test]
fn the_chrome_parts_are_told_apart_by_colour() {
    let styles = chrome_styles(false);
    let fg = |name: &str| {
        styles
            .iter()
            .find(|(part, _)| *part == name)
            .map(|(_, (fg, _))| *fg)
            .unwrap()
    };
    assert_eq!(Some(fg("rule")), Theme::fallback(false).rule.fg);
    assert_ne!(fg("rule"), Color::Reset);
    assert_ne!(fg("todo goal"), Color::Reset);
    for (a, b) in [
        ("footer field", "footer separator"),
        ("runtime", "interrupt key"),
        ("queued header", "queued text"),
        ("todo done", "todo open"),
        ("todo open", "hint key"),
        ("todo open", "hint label"),
        ("todo done", "hint key"),
        ("todo done", "hint label"),
        ("todo open", "runtime"),
        ("todo done", "runtime"),
        ("todo open", "footer field"),
        ("todo done", "footer field"),
        ("runtime", "footer field"),
        ("interrupt key", "footer field"),
        ("queued header", "footer field"),
        ("queued text", "footer separator"),
        ("queued header", "runtime"),
        ("throbber", "interrupt key"),
        ("throbber", "hint key"),
        ("throbber", "hint label"),
    ] {
        assert_ne!(fg(a), fg(b), "{a} and {b} share a colour: {styles:?}");
    }
}

/// Under `NO_COLOR` the same parts lose every colour and keep the
/// attributes they are drawn with in colour; faded text is dimmed instead.
#[test]
fn no_color_strips_the_chrome_colours_and_keeps_the_attributes() {
    let coloured = chrome_styles(false);
    let plain = chrome_styles(true);
    for ((name, (_, modifier)), (_, (fg, plain_modifier))) in coloured.iter().zip(&plain) {
        assert_eq!(*fg, Color::Reset, "{name}");
        let faded = matches!(
            *name,
            "hint label" | "queued text" | "footer field" | "footer separator"
        );
        let expected = match *name {
            "hint key" => *modifier | Modifier::BOLD,
            _ if faded => *modifier | Modifier::DIM,
            _ => *modifier,
        };
        assert_eq!(*plain_modifier, expected, "{name}");
    }
}

/// What a prompt turn printed around the modal becomes a notice with
/// its escapes removed; the spinner's glyph is text and stays.
#[test]
fn captured_output_becomes_a_clean_notice() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("ask", false);
    harness.app.end_turn(
        false,
        &TurnOutcome {
            captured: "\x1b[0G\u{280b}\x1b[?25l Thinking\x1b[1m!\x1b[0m\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Notice { text, .. }) if text == "\u{280b} Thinking!"
    ));
}

/// Anonymous tool output continues the cell it is streaming into, but
/// never one left over from an earlier turn.
#[test]
fn anonymous_tool_output_never_joins_an_older_turn() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn(".run", true);
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"first".to_vec(),
    });
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b" turn\n".to_vec(),
    });
    assert_eq!(harness.app.transcript.len(), 2);
    harness.app.end_turn(true, &TurnOutcome::default());
    let cells_after_first = harness.app.transcript.len();

    harness.app.begin_turn(".run", true);
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"second turn\n".to_vec(),
    });
    assert_eq!(harness.app.transcript.len(), cells_after_first + 2);
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Text { call_id: None, tail, .. }) if tail.lines == ["second turn"]
    ));
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Text { tail, .. } if tail.lines == ["first turn"]
    ));
}

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

/// Sends what the sink sends for the narration `Call <name> <args>`.
fn narrate(harness: &mut Harness, call_id: &str, line: &str) {
    let call = line.strip_prefix("Call ").unwrap_or(line);
    let (name, args) = call.split_once(' ').unwrap_or((call, ""));
    harness.app.handle_msg(UiMsg::ToolNarration {
        call_id: call_id.to_string(),
        name: name.to_string(),
        args: vec![args.to_string()],
        line: line.to_string(),
    });
}

/// The row takes its name and arguments from the message, not from the
/// styled line it draws when opened.
#[test]
fn a_narration_names_its_row_from_its_call_not_its_line() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("read it", false);
    let line = "\x1b[2mCall \x1b[0m\x1b[1;36mfs_read\x1b[0m {\"path\": \"a\"}";
    harness.app.handle_msg(UiMsg::ToolNarration {
        call_id: "call-1".to_string(),
        name: "fs_read".to_string(),
        args: vec!["--fast".to_string(), "{\"path\":\"a\"}".to_string()],
        line: line.to_string(),
    });
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Tool { call_id, name, args, narrated_args, summary, .. })
            if call_id == "call-1"
                && name == "fs_read"
                && args == "--fast {\"path\":\"a\"}"
                && narrated_args == "--fast {\"path\":\"a\"}"
                && summary == line
    ));
}

/// What the model writes in a round that also calls tools stays on
/// screen as its own reply above that round's tool rows, once, whether
/// the round streamed or came back whole, and the final reply follows.
#[test]
fn a_tool_rounds_text_stays_above_its_tool_rows_once() {
    for streamed in [true, false] {
        let mut harness = Harness::standalone(80, 24);
        harness.app.begin_turn("look around", false);
        let reply = |harness: &mut Harness, text: &str| {
            if streamed {
                harness.app.handle_msg(UiMsg::TextDelta(text.to_string()));
                harness.app.handle_msg(UiMsg::StreamDone);
            } else {
                harness
                    .app
                    .handle_msg(UiMsg::AssistantText(text.to_string()));
            }
        };
        reply(&mut harness, "Let me check the file i9n.");
        narrate(&mut harness, "call-1", "Call fs_read {\"path\":\"a\"}");
        start_tool(&mut harness, "call-1", "fs_read", None);
        tool_output(&mut harness, "call-1", "contents\n");
        finish_tool(&mut harness, "call-1", true, None);
        reply(&mut harness, "All done f4l.");
        harness.app.end_turn(false, &TurnOutcome::default());

        let kinds: Vec<String> = harness
            .app
            .transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Assistant { source, .. } => Some(source.clone()),
                Cell::Tool { name, .. } => Some(format!("tool {name}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "Let me check the file i9n.",
                "tool fs_read",
                "All done f4l."
            ],
            "streamed: {streamed}"
        );
        let frame = harness.draw();
        assert_eq!(
            frame.matches("Let me check the file i9n.").count(),
            1,
            "{frame}"
        );
        assert!(frame.contains("All done f4l."), "{frame}");
    }
}

/// A tool that starts while the round's reply is still streaming ends
/// that reply where it is: the reply, then the thinking staged after it,
/// then the tool row, and what streams next lands below the row.
#[test]
fn a_tool_starting_mid_stream_closes_the_reply_above_its_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("look around", false);
    harness
        .app
        .handle_msg(UiMsg::TextDelta("Let me check i9n.".to_string()));
    harness
        .app
        .handle_msg(UiMsg::ThinkingText("weighing w3k".to_string()));
    narrate(&mut harness, "call-1", "Call fs_read {\"path\":\"a\"}");
    harness
        .app
        .handle_msg(UiMsg::TextDelta("All done f4l.".to_string()));
    harness.app.handle_msg(UiMsg::StreamDone);
    harness.app.end_turn(false, &TurnOutcome::default());

    let kinds: Vec<String> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Assistant { source, done, .. } => Some(format!("{source} done: {done}")),
            Cell::Tool { name, .. } => Some(format!("tool {name}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "Let me check i9n. done: true",
            "<think>weighing w3k</think>\n\n done: true",
            "tool fs_read",
            "All done f4l. done: true"
        ]
    );
}

/// Sends what the sink sends for a tool's start hook: the status
/// row's name first, then the row's own message.
fn start_tool(harness: &mut Harness, call_id: &str, name: &str, args: Option<Value>) {
    harness
        .app
        .handle_msg(UiMsg::ToolRunning(Some(name.to_string())));
    harness.app.handle_msg(UiMsg::ToolStarted {
        call_id: call_id.to_string(),
        name: name.to_string(),
        args,
    });
}

fn tool_output(harness: &mut Harness, call_id: &str, bytes: &str) {
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: Some(call_id.to_string()),
        bytes: bytes.as_bytes().to_vec(),
    });
}

fn finish_tool(harness: &mut Harness, call_id: &str, ok: bool, error: Option<&str>) {
    harness.app.handle_msg(UiMsg::ToolRunning(None));
    harness.app.handle_msg(UiMsg::ToolFinished {
        call_id: call_id.to_string(),
        ok,
        error: error.map(str::to_string),
        duration_ms: Some(1200),
    });
}

/// A turn with one `fs_read` call under way: narrated, started and
/// two chunks of output in.
fn running_fs_read(harness: &mut Harness) {
    harness.app.begin_turn("read it", false);
    narrate(harness, "call-1", "Call fs_read {\"path\":\"src/main.rs\"}");
    start_tool(harness, "call-1", "fs_read", None);
    tool_output(harness, "call-1", "fn main() {\n");
    tool_output(harness, "call-1", "    println!(\"hi\");\n}\n");
}

fn todo_items() -> Vec<crate::config::todo::TodoItem> {
    use crate::config::todo::TodoItem;
    vec![
        TodoItem {
            id: 1,
            desc: "wire the panel".to_string(),
            done: true,
            ..Default::default()
        },
        TodoItem {
            id: 2,
            desc: "snapshot it narrow".to_string(),
            ..Default::default()
        },
    ]
}

fn todo_list(goal: &str, todos: Vec<crate::config::todo::TodoItem>) -> TodoList {
    TodoList {
        goal: goal.to_string(),
        todos,
    }
}

/// The first screen row of the last frame that starts with `prefix`.
fn screen_row(harness: &Harness, prefix: &str) -> u16 {
    let buffer = harness.terminal.backend().buffer();
    for y in 0..buffer.area.height {
        let text: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if text.starts_with(prefix) {
            return y;
        }
    }
    panic!("no row starts with {prefix:?}:\n{buffer:?}");
}

/// The leading entries of an idle status row that fit in `width`
/// columns whole, as the status row draws them.
fn fitted(status: &str, width: usize) -> String {
    let mut row = String::new();
    for entry in status.split("  ") {
        let next = if row.is_empty() {
            entry.to_string()
        } else {
            format!("{row}  {entry}")
        };
        if next.width() > width {
            break;
        }
        row = next;
    }
    row
}

/// The modifiers on the first cell of the first screen row that
/// starts with `prefix`.
fn row_modifier(harness: &Harness, prefix: &str) -> Modifier {
    let row = screen_row(harness, prefix);
    harness.terminal.backend().buffer()[(0, row)].modifier
}

#[test]
fn a_running_tool_row_starts_collapsed_behind_its_arrow() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    let frame = harness.draw();
    insta::assert_snapshot!("tool_running_80x24", &frame);
    assert!(
        frame.contains(&format!(
            "\u{25B8} fs_read({{\"path\":\"src/main.rs\"}})  {} running 0s",
            SPINNER_FRAMES[0]
        )),
        "{frame}"
    );
    assert!(!frame.contains("Call fs_read"), "{frame}");
    assert!(!frame.contains("println!(\"hi\");"), "{frame}");
}

/// Opened, the row's arrow turns down and the narration and output sit
/// two columns in under the header.
#[test]
fn an_opened_tool_row_indents_its_call_line_under_the_header() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    harness.draw();
    harness.app.handle_key(ctrl(KeyCode::Up));
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    let header = screen_row(&harness, "\u{25BE} fs_read(");
    assert_eq!(
        row_text(&harness, header + 1).trim_end(),
        "  Call fs_read {\"path\":\"src/main.rs\"}",
        "{frame}"
    );
    assert_eq!(
        row_text(&harness, header + 2).trim_end(),
        "  fn main() {",
        "{frame}"
    );
}

/// The header takes the REPL call line's colours: the name in its
/// function colour and bold, the arrow and arguments in its muted
/// colour. `NO_COLOR` keeps the attributes and drops the colours.
#[test]
fn a_tool_header_is_painted_like_the_repl_call_line() {
    for no_color in [false, true] {
        let mut harness = Harness::standalone(80, 24);
        harness.app.set_no_color(no_color);
        running_fs_read(&mut harness);
        harness.draw();
        let arrow = style_at(&harness, "\u{25B8} fs_read(");
        let name = style_at(&harness, "fs_read(");
        let args = style_at(&harness, "({\"path\"");
        assert!(name.1.contains(Modifier::BOLD), "{no_color}: {name:?}");
        assert!(!args.1.contains(Modifier::BOLD), "{no_color}: {args:?}");
        if no_color {
            for style in [arrow, name, args] {
                assert_eq!(style.0, Color::Reset);
            }
        } else {
            let repl = |colour| match colour {
                nu_ansi_term::Color::Fixed(index) => Color::Indexed(index),
                other => panic!("the REPL default is a palette entry: {other:?}"),
            };
            assert_eq!(name.0, repl(crate::utils::tool_fn_color()));
            assert_eq!(args.0, repl(crate::utils::tool_dim_color()));
            assert_eq!(arrow.0, args.0);
            assert_ne!(name.0, args.0);
        }
    }
}

/// A tool row opens while a confirm its own call asked is up, so what
/// is being approved is on screen, and folds back once it is answered.
/// Another call's confirm, or one with no call, leaves it folded.
#[test]
fn a_tool_row_stays_open_while_its_own_confirm_waits() {
    let folded = "\u{25B8} fs_read(";
    let opened = "\u{25BE} fs_read(";
    let has_row = |harness: &Harness, prefix: &str| {
        let buffer = harness.terminal.backend().buffer();
        (0..buffer.area.height).any(|y| row_text(harness, y).starts_with(prefix))
    };
    for (call_id, opens) in [
        (Some("call-1"), true),
        (Some("call-9"), false),
        (None, false),
    ] {
        let mut harness = Harness::standalone(80, 30);
        running_fs_read(&mut harness);
        let req = PromptRequest {
            call_id: call_id.map(str::to_string),
            ..confirm_request(Some("fs_read"))
        };
        let asker = ask_on_a_thread(&mut harness, req);
        let frame = harness.draw();
        assert_eq!(has_row(&harness, opened), opens, "{call_id:?}\n{frame}");
        assert_eq!(
            frame.contains("Call fs_read {\"path\":\"src/main.rs\"}"),
            opens,
            "{call_id:?}\n{frame}"
        );

        harness.clock.advance(debug_timing::hotkey_idle());
        harness.press(KeyCode::Char('n'));
        assert_eq!(
            asker.join().unwrap().unwrap(),
            PromptAnswer::Confirmed(false)
        );
        let frame = harness.draw();
        assert!(has_row(&harness, folded), "{call_id:?}\n{frame}");
        assert!(!frame.contains("Call fs_read"), "{call_id:?}\n{frame}");
    }
}

/// The start hook's compact JSON and the narration's text after the
/// name are the same arguments, so the header reads the same from
/// either.
#[test]
fn the_hooks_arguments_render_the_same_header_as_the_narration() {
    let mut from_narration = Harness::standalone(80, 24);
    running_fs_read(&mut from_narration);
    let mut from_hook = Harness::standalone(80, 24);
    from_hook.app.begin_turn("read it", false);
    narrate(
        &mut from_hook,
        "call-1",
        "Call fs_read {\"path\":\"src/main.rs\"}",
    );
    start_tool(
        &mut from_hook,
        "call-1",
        "fs_read",
        Some(serde_json::json!({"path": "src/main.rs"})),
    );
    tool_output(&mut from_hook, "call-1", "fn main() {\n");
    tool_output(&mut from_hook, "call-1", "    println!(\"hi\");\n}\n");
    let header = |harness: &mut Harness| {
        let frame = harness.draw();
        let row = screen_row(harness, "\u{25B8} fs_read(");
        frame.lines().nth(usize::from(row)).unwrap().to_string()
    };
    let expected = header(&mut from_narration);
    assert!(expected.contains(&format!(
        "fs_read({{\"path\":\"src/main.rs\"}})  {} running 0s",
        SPINNER_FRAMES[0]
    )));
    assert_eq!(header(&mut from_hook), expected);
}

#[test]
fn a_finished_tool_row_collapses_and_opens_from_the_keyboard() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    insta::assert_snapshot!("tool_collapsed_ok_80x24", &frame);
    assert!(frame.contains(")  1s  ok"), "{frame}");
    assert!(!frame.contains("fn main()"), "{frame}");
    assert!(!frame.contains("Call fs_read"), "{frame}");

    assert!(harness.app.handle_key(ctrl(KeyCode::Up)).is_none());
    assert!(harness.app.transcript.focused());
    assert!(harness.press(KeyCode::Enter).is_none());
    let frame = harness.draw();
    insta::assert_snapshot!("tool_expanded_80x24", &frame);
    assert!(frame.contains("fn main()"), "{frame}");
    assert!(
        frame.contains("Call fs_read {\"path\":\"src/main.rs\"}"),
        "{frame}"
    );
    assert!(
        row_modifier(&harness, "\u{25BE} fs_read(").contains(Modifier::REVERSED),
        "the focused header is not reversed"
    );
}

#[test]
fn a_failed_tool_row_shows_the_first_error_line_until_opened() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(
        &mut harness,
        "call-1",
        false,
        Some("exit 2\nno such file: src/main.rs"),
    );
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    insta::assert_snapshot!("tool_failed_80x24", &frame);
    assert!(frame.contains(")  1s  failed: exit 2"), "{frame}");
    assert!(!frame.contains("no such file"), "{frame}");

    harness.app.handle_key(ctrl(KeyCode::Up));
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    assert!(frame.contains("no such file: src/main.rs"), "{frame}");
    assert!(frame.contains("fn main()"), "{frame}");
}

/// A folded header wider than the row gives up arguments, not its
/// state: at 40 columns a 48-character argument string is cut to
/// what leaves `failed: exit 2` on screen.
#[test]
fn a_narrow_folded_header_keeps_its_state_and_cuts_the_arguments() {
    let mut harness = Harness::standalone(40, 20);
    harness.app.begin_turn("read it", false);
    let path = format!("src/{}.rs", "x".repeat(30));
    let args = serde_json::json!({ "path": path }).to_string();
    assert_eq!(args.chars().count(), 48);
    narrate(&mut harness, "call-1", &format!("Call fs_read {args}"));
    start_tool(&mut harness, "call-1", "fs_read", None);
    finish_tool(
        &mut harness,
        "call-1",
        false,
        Some("exit 2\nno such file: src/main.rs"),
    );
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    insta::assert_snapshot!("tool_failed_40x20", &frame);
    assert!(frame.contains(")  1s  failed: exit 2"), "{frame}");
    assert!(
        frame.contains("fs_read({\"path...)  1s  failed: exit 2"),
        "{frame}"
    );
}

#[test]
fn a_job_takes_its_start_calls_row_and_folds_the_checks_in() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("build it", false);
    narrate(
        &mut harness,
        "call-1",
        "Call job__start {\"tool\":\"execute_command\"}",
    );
    start_tool(&mut harness, "call-1", "job__start", None);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    tool_output(&mut harness, "call-1", "started\n");
    finish_tool(&mut harness, "call-1", true, None);
    narrate(
        &mut harness,
        "call-2",
        "Call job__check {\"id\":\"job_1a2b3c4d\"}",
    );
    start_tool(
        &mut harness,
        "call-2",
        "job__check",
        Some(serde_json::json!({"id": "job_1a2b3c4d"})),
    );
    tool_output(&mut harness, "call-2", "still running\n");
    finish_tool(&mut harness, "call-2", true, None);
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
        ok: true,
        error: None,
        root: true,
    });
    harness.app.end_turn(false, &TurnOutcome::default());

    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 2, "one user cell and one job row");
    let Cell::Job { row, .. } = &cells[1] else {
        panic!("the job did not take the start call's row");
    };
    assert_eq!(row.status, JobStatus::Done);
    let names: Vec<&str> = row.calls.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(names, ["job__start", "job__check"]);
    assert_eq!(row.calls[0].tail.lines, ["started"]);
    assert_eq!(row.calls[1].tail.lines, ["still running"]);

    // The job's toast would cover the row, so it is let run out first.
    harness.render();
    harness.clock.advance(TOAST_SHOW);
    let frame = harness.draw();
    insta::assert_snapshot!("job_row_80x24", &frame);
    assert!(
        frame.contains("job execute_command job_1a2b3c4d  done  started, checked"),
        "{frame}"
    );
    assert!(!frame.contains("still running"), "{frame}");
    harness.app.handle_key(ctrl(KeyCode::Down));
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    assert!(frame.contains("still running"), "{frame}");
}

/// A check on a job from a later turn folds into the job's row, and
/// its output goes with it rather than into a loose text cell.
#[test]
fn a_later_turns_check_on_a_job_lands_on_the_jobs_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("build it", false);
    narrate(
        &mut harness,
        "call-1",
        "Call job__start {\"tool\":\"execute_command\"}",
    );
    start_tool(&mut harness, "call-1", "job__start", None);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    finish_tool(&mut harness, "call-1", true, None);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("Started it.".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    assert_eq!(harness.app.transcript.len(), 3);

    harness.app.begin_turn("how is it going", false);
    narrate(
        &mut harness,
        "call-2",
        "Call job__check {\"id\":\"job_1a2b3c4d\"}",
    );
    start_tool(
        &mut harness,
        "call-2",
        "job__check",
        Some(serde_json::json!({"id": "job_1a2b3c4d"})),
    );
    tool_output(&mut harness, "call-2", "still running\n");
    finish_tool(&mut harness, "call-2", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());

    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 4, "the check added only its user line");
    let Cell::Job { row, .. } = &cells[1] else {
        panic!("the job row moved");
    };
    assert_eq!(row.calls.len(), 2);
    assert_eq!(row.calls[1].name, "job__check");
    assert_eq!(row.calls[1].tail.lines, ["still running"]);
    assert!(matches!(&cells[3], Cell::User { .. }));
}

#[test]
fn an_agent_takes_its_spawn_calls_row_and_folds_the_collect_in() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("delegate it", false);
    narrate(
        &mut harness,
        "call-1",
        "Call agent__spawn {\"agent\":\"coder\"}",
    );
    start_tool(&mut harness, "call-1", "agent__spawn", None);
    harness.app.handle_msg(UiMsg::AgentStarted {
        agent_id: "agent_coder_1a2b3c4d".to_string(),
        name: "coder".to_string(),
        session_id: None,
        parent_agent_id: None,
        parent_session_id: None,
    });
    finish_tool(&mut harness, "call-1", true, None);
    narrate(
        &mut harness,
        "call-2",
        "Call agent__collect {\"id\":\"agent_coder_1a2b3c4d\"}",
    );
    start_tool(
        &mut harness,
        "call-2",
        "agent__collect",
        Some(serde_json::json!({"id": "agent_coder_1a2b3c4d"})),
    );
    finish_tool(&mut harness, "call-2", true, None);
    harness.app.handle_msg(UiMsg::AgentFinished {
        agent_id: "agent_coder_1a2b3c4d".to_string(),
        outcome: AgentOutcome::Completed,
    });
    harness.app.end_turn(false, &TurnOutcome::default());

    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 2, "one user cell and one agent row");
    let Cell::Agent { row, .. } = &cells[1] else {
        panic!("the agent did not take the spawn call's row");
    };
    assert_eq!(row.status, AgentStatus::Completed);
    let names: Vec<&str> = row.calls.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(names, ["agent__spawn", "agent__collect"]);

    let frame = harness.draw();
    insta::assert_snapshot!("agent_row_80x24", &frame);
    assert!(
        frame.contains("agent coder agent_coder_1a2b3c4d  completed  spawned, collected"),
        "{frame}"
    );
}

/// A reply that streams its text and then calls `agent__collect`, right
/// after a collect that a line sent mid-turn ended early, keeps that text
/// on screen once the collect folds into the agent's row and once the
/// turn ends.
fn assert_reply_beside_a_collect_stays_on_screen(harness: &mut Harness) {
    harness.app.begin_turn("delegate it", false);
    narrate(harness, "call-1", "Call agent__spawn {\"agent\":\"coder\"}");
    start_tool(harness, "call-1", "agent__spawn", None);
    harness.app.handle_msg(UiMsg::AgentStarted {
        agent_id: "agent_coder_1a2b3c4d".to_string(),
        name: "coder".to_string(),
        session_id: None,
        parent_agent_id: None,
        parent_session_id: None,
    });
    finish_tool(harness, "call-1", true, None);
    let collect = |harness: &mut Harness, call_id: &str| {
        narrate(
            harness,
            call_id,
            "Call agent__collect {\"id\":\"agent_coder_1a2b3c4d\"}",
        );
        start_tool(
            harness,
            call_id,
            "agent__collect",
            Some(serde_json::json!({"id": "agent_coder_1a2b3c4d"})),
        );
    };
    collect(harness, "call-2");
    harness.app.handle_msg(UiMsg::QueuedInputSent(
        "how is it going q2w".to_string(),
        Vec::new(),
    ));
    finish_tool(harness, "call-2", true, None);
    harness.app.handle_msg(UiMsg::ThinkingStarted);
    harness.app.handle_msg(UiMsg::ThinkingStopped);
    for delta in ["It is going well r8t.\n\n", "Still waiting on the coder."] {
        harness.app.handle_msg(UiMsg::TextDelta(delta.to_string()));
        harness.draw();
    }
    harness.app.handle_msg(UiMsg::StreamDone);
    collect(harness, "call-3");
    let frame = harness.draw();
    assert!(frame.contains("It is going well r8t."), "{frame}");
    assert!(frame.contains("Still waiting on the coder."), "{frame}");
    finish_tool(harness, "call-3", true, None);
    harness.app.handle_msg(UiMsg::AgentFinished {
        agent_id: "agent_coder_1a2b3c4d".to_string(),
        outcome: AgentOutcome::Completed,
    });
    harness
        .app
        .handle_msg(UiMsg::TextDelta("All done y6u.".to_string()));
    harness.app.handle_msg(UiMsg::StreamDone);
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    assert!(frame.contains("It is going well r8t."), "{frame}");
    assert!(frame.contains("Still waiting on the coder."), "{frame}");
    assert!(frame.contains("All done y6u."), "{frame}");
}

#[test]
fn a_reply_written_beside_a_collect_stays_on_screen() {
    assert_reply_beside_a_collect_stays_on_screen(&mut Harness::standalone(80, 30));
}

/// The same in a session: the context coming back at the turn's end,
/// with the turn's messages saved in the session, leaves the reply on
/// screen.
#[test]
fn a_reply_written_beside_a_collect_stays_on_screen_in_a_session() {
    let mut ctx = chat_ctx();
    let mut session = Session::default();
    session.set_name("collect-s8n".to_string());
    ctx.session = Some(session);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    assert_reply_beside_a_collect_stays_on_screen(&mut harness);
    let input = Input::from_str(&ctx, "delegate it", None).unwrap();
    let session = ctx.session.as_mut().unwrap();
    session.add_message(&input, "All done y6u.").unwrap();
    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();
    assert!(frame.contains("It is going well r8t."), "{frame}");
    assert!(frame.contains("Still waiting on the coder."), "{frame}");
    assert!(frame.contains("All done y6u."), "{frame}");
}

#[test]
fn a_bookkeeping_call_is_one_dim_line_that_never_takes_the_focus() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("remember", false);
    narrate(
        &mut harness,
        "call-1",
        "Call memory__search {\"query\":\"tui\"}",
    );
    start_tool(&mut harness, "call-1", "memory__search", None);
    tool_output(&mut harness, "call-1", "3 hits\n");
    let frame = harness.draw();
    assert!(
        !frame.contains("3 hits"),
        "a running bookkeeping call showed output:\n{frame}"
    );
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    insta::assert_snapshot!("bookkeeping_line_80x24", &frame);
    assert!(
        frame.contains("memory__search({\"query\":\"tui\"})  1s  ok"),
        "{frame}"
    );
    assert!(!frame.contains("3 hits"), "{frame}");

    harness.app.handle_key(ctrl(KeyCode::Up));
    assert!(!harness.app.transcript.focused());
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    assert!(!frame.contains("3 hits"), "{frame}");
}

#[test]
fn a_todo_call_leaves_no_row_in_the_transcript() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("plan it", false);
    let before = harness.app.transcript.len();
    narrate(&mut harness, "call-1", "Call todo__list {}");
    start_tool(&mut harness, "call-1", "todo__list", None);
    finish_tool(&mut harness, "call-1", true, None);
    assert_eq!(harness.app.transcript.len(), before);
    assert!(!harness.draw().contains("todo__list"));
}

#[test]
fn tool_output_routes_by_call_id_past_newer_rows() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("two reads", false);
    narrate(&mut harness, "call-1", "Call fs_read {\"path\":\"a\"}");
    start_tool(&mut harness, "call-1", "fs_read", None);
    narrate(&mut harness, "call-2", "Call fs_read {\"path\":\"b\"}");
    start_tool(&mut harness, "call-2", "fs_read", None);
    tool_output(&mut harness, "call-1", "from a\n");
    tool_output(&mut harness, "call-2", "from b\n");
    let cells = harness.app.transcript.cells();
    assert!(matches!(
        &cells[1],
        Cell::Tool { call_id, tail, .. } if call_id == "call-1" && tail.lines == ["from a"]
    ));
    assert!(matches!(
        &cells[2],
        Cell::Tool { call_id, tail, .. } if call_id == "call-2" && tail.lines == ["from b"]
    ));
}

/// A multi-byte character the pipe split across two reads renders
/// whole; a lone byte no sequence can hold still shows as U+FFFD.
#[test]
fn tool_output_split_mid_character_decodes_whole() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("accents", false);
    narrate(
        &mut harness,
        "call-1",
        "Call execute_command {\"command\":\"menu\"}",
    );
    start_tool(&mut harness, "call-1", "execute_command", None);
    for chunk in [
        &b"caf"[..],
        &[0xC3][..],
        &[0xA9, b'\n'][..],
        &[0xFF, b'\n'][..],
    ] {
        harness.app.handle_msg(UiMsg::ToolOutput {
            call_id: Some("call-1".to_string()),
            bytes: chunk.to_vec(),
        });
    }
    let Some(Cell::Tool { tail, .. }) = harness.app.transcript.cells().get(1) else {
        panic!("the tool row is gone");
    };
    assert_eq!(tail.lines, ["caf\u{e9}", "\u{FFFD}"]);
    assert!(tail.pending.is_empty());
}

/// A model that names no call id leaves the hooks with an empty one;
/// it pairs with the newest running row that has none, and once that
/// row finishes the next empty id finds the next row.
#[test]
fn an_empty_call_id_pairs_with_the_newest_running_anonymous_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("anonymous", false);
    narrate(&mut harness, "", "Call fs_read {\"path\":\"a\"}");
    start_tool(&mut harness, "", "fs_read", None);
    narrate(&mut harness, "", "Call fs_write {\"path\":\"b\"}");
    start_tool(&mut harness, "", "fs_write", None);
    finish_tool(&mut harness, "", false, Some("denied"));
    finish_tool(&mut harness, "", true, None);
    let cells = harness.app.transcript.cells();
    assert!(matches!(
        &cells[1],
        Cell::Tool { name, status: ToolStatus::Ok { .. }, .. } if name == "fs_read"
    ));
    assert!(matches!(
        &cells[2],
        Cell::Tool { name, status: ToolStatus::Failed { error, .. }, .. }
            if name == "fs_write" && error == "denied"
    ));
}

/// The output pump of a call without an id reports `None` rather
/// than an empty id; the bytes still reach the newest running row
/// without one, and a row that has finished takes no more of them.
#[test]
fn anonymous_tool_output_lands_in_the_newest_running_anonymous_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("anonymous", false);
    narrate(&mut harness, "", "Call fs_read {\"path\":\"a\"}");
    start_tool(&mut harness, "", "fs_read", None);
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"from read\n".to_vec(),
    });
    narrate(&mut harness, "", "Call fs_write {\"path\":\"b\"}");
    start_tool(&mut harness, "", "fs_write", None);
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"from write\n".to_vec(),
    });
    finish_tool(&mut harness, "", true, None);
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"late read\n".to_vec(),
    });
    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 3, "the output took no cell of its own");
    assert!(matches!(
        &cells[1],
        Cell::Tool { name, tail, status: ToolStatus::Running { .. }, .. }
            if name == "fs_read" && tail.lines == ["from read", "late read"]
    ));
    assert!(matches!(
        &cells[2],
        Cell::Tool { name, tail, status: ToolStatus::Ok { .. }, .. }
            if name == "fs_write" && tail.lines == ["from write"]
    ));
}

/// Once a call without an id has folded into the job row it started,
/// its output follows it there.
#[test]
fn anonymous_tool_output_follows_its_call_into_a_job_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("background", false);
    narrate(
        &mut harness,
        "",
        "Call job__start {\"tool\":\"execute_command\"}",
    );
    start_tool(&mut harness, "", "job__start", None);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"started\n".to_vec(),
    });
    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 2, "the output took no cell of its own");
    let Cell::Job { row, .. } = &cells[1] else {
        panic!("the job did not take the start call's row");
    };
    assert_eq!(row.calls[0].tail.lines, ["started"]);
}

/// Output without an id that arrives after the job has finished is
/// not the job's: it takes a cell of its own rather than reopening
/// the finished row.
#[test]
fn anonymous_tool_output_never_joins_a_finished_job_row() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("background", false);
    narrate(
        &mut harness,
        "",
        "Call job__start {\"tool\":\"execute_command\"}",
    );
    start_tool(&mut harness, "", "job__start", None);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
        ok: true,
        error: None,
        root: true,
    });
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: None,
        bytes: b"late\n".to_vec(),
    });
    let cells = harness.app.transcript.cells();
    let Cell::Job { row, .. } = &cells[1] else {
        panic!("the job did not take the start call's row");
    };
    let lines = &row.calls[0].tail.lines;
    assert!(lines.is_empty(), "{lines:?}");
    let Some(Cell::Text {
        call_id: None,
        tail,
        ..
    }) = cells.last()
    else {
        panic!("the late output took no cell of its own");
    };
    assert_eq!(tail.lines, ["late"]);
}

#[test]
fn an_end_for_an_unknown_job_or_agent_leaves_the_transcript_and_roster_unchanged() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("background", false);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_1a2b3c4d".to_string(),
        tool: "execute_command".to_string(),
    });
    harness.app.handle_msg(UiMsg::AgentStarted {
        agent_id: "agent_coder_1a2b3c4d".to_string(),
        name: "coder".to_string(),
        session_id: None,
        parent_agent_id: None,
        parent_session_id: None,
    });
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_other".to_string(),
        tool: "execute_command".to_string(),
        ok: false,
        error: Some("boom".to_string()),
        root: true,
    });
    harness.app.handle_msg(UiMsg::AgentFinished {
        agent_id: "agent_other".to_string(),
        outcome: AgentOutcome::Failed("boom".to_string()),
    });
    let cells = harness.app.transcript.cells();
    assert_eq!(cells.len(), 3);
    assert!(matches!(
        &cells[1],
        Cell::Job {
            row: TaskRow {
                status: JobStatus::Running { .. },
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        &cells[2],
        Cell::Agent {
            row: TaskRow {
                status: AgentStatus::Running { .. },
                ..
            },
            ..
        }
    ));
    assert_eq!(harness.app.notices.store().unread(), 1);

    harness.app.handle_msg(UiMsg::JobCancelled {
        job_id: "job_1a2b3c4d".to_string(),
    });
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Job {
            row: TaskRow {
                status: JobStatus::Cancelled,
                ..
            },
            ..
        }
    ));
}

/// One exchange plus a tool call, for the undo cases.
fn exchange(harness: &mut Harness) {
    harness.app.begin_turn("first question", false);
    narrate(harness, "call-1", "Call fs_read {\"path\":\"a\"}");
    finish_tool(harness, "call-1", true, None);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("first answer".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
}

/// A turn's worth of filler, enough to overflow the 80x24 view.
fn fill_the_view(harness: &mut Harness) {
    harness.app.begin_turn("fill", false);
    for i in 0..20 {
        harness
            .app
            .transcript
            .push(Cell::user(&format!("filler line {i}")));
    }
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
}

#[test]
fn cells_arriving_below_a_scrolled_view_are_counted_on_a_chip() {
    let mut harness = Harness::standalone(80, 24);
    fill_the_view(&mut harness);
    assert!(harness.press(KeyCode::PageUp).is_none());
    assert!(harness.app.transcript.scrolled());
    let held = harness.draw();
    for i in 0..3 {
        harness
            .app
            .transcript
            .push(Cell::user(&format!("late line {i}")));
    }
    let frame = harness.draw();
    insta::assert_snapshot!("follow_chip_80x24", &frame);
    let chip = "3 new below  End = follow";
    let buffer = harness.terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    };
    let row = (0..buffer.area.height)
        .find(|y| row_text(*y).ends_with(chip))
        .unwrap_or_else(|| panic!("no right-aligned chip:\n{frame}"));
    let column = buffer.area.width - u16::try_from(chip.len()).unwrap();
    let modifier = |x: u16| buffer[(x, row)].modifier;
    assert!(modifier(column).contains(Modifier::REVERSED), "{frame}");
    assert!(
        !modifier(column - 1).contains(Modifier::REVERSED),
        "{frame}"
    );
    assert!(!frame.contains("late line 2"), "the view moved:\n{frame}");
    // The chip sits on the transcript's last row; everything above it
    // must be the held view, unchanged.
    let above_chip = usize::from(row);
    assert_eq!(
        frame.lines().take(above_chip).collect::<Vec<_>>(),
        held.lines().take(above_chip).collect::<Vec<_>>(),
        "the view slid under the new cells:\n{frame}"
    );

    assert!(harness.press(KeyCode::End).is_none());
    assert!(!harness.app.transcript.scrolled());
    let frame = harness.draw();
    assert!(!frame.contains("new below"), "{frame}");
    assert!(!frame.contains("End = follow"), "{frame}");
    assert!(frame.contains("late line 2"), "{frame}");
}

/// Scrolled up with nothing new yet, the chip already offers the way
/// back, so a held view is never mistaken for a following one.
#[test]
fn a_scrolled_view_offers_the_way_back_before_anything_new_arrives() {
    let mut harness = Harness::standalone(80, 24);
    fill_the_view(&mut harness);
    harness.press(KeyCode::PageUp);
    let frame = harness.draw();
    insta::assert_snapshot!("follow_chip_idle_80x24", &frame);
    assert!(frame.contains("End = follow"), "{frame}");
    assert!(!frame.contains("new below"), "{frame}");
    harness.press(KeyCode::End);
    assert!(!harness.draw().contains("End = follow"));
}

/// Shift+G is a letter in the composer, so a sentence can start with
/// it: typed even from an empty composer, with the view left scrolled.
/// Only the transcript view reads g and G as jumps.
#[test]
fn shift_g_is_typed_and_leaves_a_scrolled_view_alone() {
    let mut harness = Harness::standalone(80, 24);
    fill_the_view(&mut harness);
    let shift_g = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);

    harness.press(KeyCode::PageUp);
    assert!(harness.app.composer.is_empty());
    assert!(harness.app.handle_key(shift_g).is_none());
    assert!(harness.app.transcript.scrolled());
    assert_eq!(harness.app.composer.lines(), ["G"]);
    assert!(harness.draw().contains("End = follow"));
}

/// Every custom widget draws only inside the buffer it is given, so
/// a layout handing one an area the frame does not cover (a resize
/// mid-draw, a zero-height pane) cannot panic or write out of range.
#[test]
fn every_custom_widget_clamps_its_area_to_the_buffer() {
    type Draw<'a> = Box<dyn FnMut(Rect, &mut Buffer) + 'a>;
    let mut welcome = Harness::standalone(80, 24);
    let mut plain = Harness::standalone(80, 24);
    exchange(&mut plain);
    let mut chip = Harness::standalone(80, 24);
    fill_the_view(&mut chip);
    chip.app.transcript.scroll_lines(-5);
    let mut todo = TodoPanel::default();
    todo.set(todo_list("ship it", todo_items()));
    let (reply, _answers) = mpsc::channel();
    let confirm = PendingPrompt::new(0, confirm_request(Some("fs_write")), reply.clone());
    let input = PendingPrompt::new(
        1,
        PromptRequest::new(PromptAction::Input, "Name?", Origin::detached()),
        reply.clone(),
    );
    let select = PendingPrompt::new(
        2,
        list_request(PromptAction::Select, Some("ask")),
        reply.clone(),
    );
    let checkbox = PendingPrompt::new(3, list_request(PromptAction::Checkbox, None), reply);
    let dot = crate::config::CommandPrefix::Dot;
    let palette = PaletteState::build(".in", dot, PaletteSnapshot::EMPTY, &[], None)
        .expect("`.in` lists commands");
    let mut history = ComposerHistory::default();
    history.push("one");
    let search = SearchState::new(&history);
    let (rewind, _) = RewindState::from_cells(plain.app.transcript.cells(), dot);
    let rewind = rewind.expect("the exchange is a rewind row");
    let queued = vec![QueuedLine {
        text: "later".to_string(),
        images: Vec::new(),
        command: false,
    }];
    let theme = Theme::fallback(false);
    let mut widgets: Vec<(&str, Draw<'_>)> = vec![
        (
            "transcript (welcome)",
            Box::new(|area, buf| {
                welcome
                    .app
                    .transcript
                    .view(area, &mut welcome.app.renderer)
                    .render(area, buf);
            }),
        ),
        (
            "transcript",
            Box::new(|area, buf| {
                plain
                    .app
                    .transcript
                    .view(area, &mut plain.app.renderer)
                    .render(area, buf);
            }),
        ),
        (
            "transcript (follow chip)",
            Box::new(|area, buf| {
                let view = chip.app.transcript.view(area, &mut chip.app.renderer);
                assert!(chip.app.transcript.scrolled());
                view.render(area, buf);
            }),
        ),
        (
            "status strip",
            Box::new(|area, buf| {
                StatusStrip(Some(Line::styled("thinking for 3s", DIM))).render(area, buf);
            }),
        ),
        (
            "footer bar",
            Box::new(|area, buf| {
                FooterBar {
                    left: Line::from("openai:test-model . no session"),
                    right: Line::from("in 10 out 20"),
                }
                .render(area, buf);
            }),
        ),
        (
            "confirm modal",
            Box::new(|area, buf| {
                PromptModal {
                    prompt: &confirm,
                    theme: &theme,
                    context: None,
                    locked: false,
                }
                .render(area, buf)
            }),
        ),
        (
            "input modal",
            Box::new(|area, buf| {
                PromptModal {
                    prompt: &input,
                    theme: &theme,
                    context: None,
                    locked: false,
                }
                .render(area, buf)
            }),
        ),
        (
            "select modal",
            Box::new(|area, buf| {
                PromptModal {
                    prompt: &select,
                    theme: &theme,
                    context: None,
                    locked: false,
                }
                .render(area, buf)
            }),
        ),
        (
            "checkbox modal",
            Box::new(|area, buf| {
                PromptModal {
                    prompt: &checkbox,
                    theme: &theme,
                    context: None,
                    locked: false,
                }
                .render(area, buf)
            }),
        ),
        (
            "todo panel",
            Box::new(|area, buf| todo.view(&theme).render(area, buf)),
        ),
        (
            "palette band",
            Box::new(|area, buf| {
                PaletteView {
                    state: &palette,
                    theme: &theme,
                }
                .render(area, buf)
            }),
        ),
        (
            "search band",
            Box::new(|area, buf| SearchView(&search).render(area, buf)),
        ),
        (
            "rewind band",
            Box::new(|area, buf| RewindView(&rewind).render(area, buf)),
        ),
        (
            "queued preview",
            Box::new(|area, buf| {
                QueuedPreview {
                    queued: &queued,
                    theme: &theme,
                }
                .render(area, buf)
            }),
        ),
    ];
    let screen = Rect::new(0, 0, 10, 3);
    for (name, render) in &mut widgets {
        let mut buf = Buffer::empty(screen);
        render(Rect::new(0, 0, 40, 10), &mut buf);
        assert_ne!(buf, Buffer::empty(screen), "{name}: nothing drawn");

        let mut buf = Buffer::empty(screen);
        render(Rect::new(20, 20, 5, 5), &mut buf);
        assert_eq!(
            buf,
            Buffer::empty(screen),
            "{name}: drew outside the buffer"
        );
    }
}

/// A line sent while scrolled up would otherwise land out of sight.
#[test]
fn a_submitted_line_brings_the_view_back_to_the_bottom() {
    let mut harness = Harness::standalone(80, 24);
    fill_the_view(&mut harness);
    harness.press(KeyCode::PageUp);
    assert!(harness.app.transcript.scrolled());
    harness.app.begin_turn("late question", false);
    assert!(!harness.app.transcript.scrolled());
    let frame = harness.draw();
    assert!(frame.contains("> late question"), "{frame}");
    assert!(!frame.contains("End = follow"), "{frame}");
}

/// The wheel moves the view; a left click on a row that opens
/// focuses and opens it, mapped through the rows of the last frame.
#[test]
fn the_mouse_scrolls_the_view_and_opens_the_row_it_clicks() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
    let mouse = |kind: MouseEventKind, column: u16, row: u16| {
        TermInput::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let row = screen_row(&harness, "\u{25B8} fs_read(");
    assert!(
        harness
            .app
            .handle_input(mouse(MouseEventKind::Down(MouseButton::Left), 4, row))
            .is_none()
    );
    assert!(
        harness
            .app
            .handle_input(mouse(MouseEventKind::Up(MouseButton::Left), 4, row))
            .is_none()
    );
    assert!(harness.app.transcript.focused());
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Tool { expanded: true, .. }
    ));
    let frame = harness.draw();
    assert!(frame.contains("fn main()"), "{frame}");
    assert!(
        row_modifier(&harness, "\u{25BE} fs_read(").contains(Modifier::REVERSED),
        "the clicked header is not reversed"
    );

    fill_the_view(&mut harness);
    assert!(
        harness
            .app
            .handle_input(mouse(MouseEventKind::ScrollUp, 0, 0))
            .is_none()
    );
    assert!(harness.app.transcript.scrolled());
    assert!(harness.draw().contains("End = follow"));
    harness
        .app
        .handle_input(mouse(MouseEventKind::ScrollDown, 0, 0));
    assert!(!harness.app.transcript.scrolled());
}

#[test]
fn end_on_an_unscrolled_view_moves_the_composer_cursor() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("ac");
    harness.press(KeyCode::Left);
    harness.type_text("b");
    assert!(harness.press(KeyCode::End).is_none());
    assert!(!harness.app.transcript.scrolled());
    harness.type_text("d");
    assert_eq!(harness.app.composer_text(), "abcd");
}

/// Where the composer lands at 80x24 with a one-line draft: the rules
/// above and below its three text rows, with the footer under them.
const COMPOSER_RULE_ROW: u16 = 18;
const COMPOSER_TEXT_ROW: u16 = 19;
const COMPOSER_BOTTOM_RULE_ROW: u16 = 22;

fn composer_cell(harness: &Harness, x: u16) -> (Color, bool) {
    let cell = &harness.terminal.backend().buffer()[(x, COMPOSER_TEXT_ROW)];
    (cell.fg, cell.modifier.contains(Modifier::BOLD))
}

/// The symbols of the last drawn frame's row `y`, unquoted.
fn row_text(harness: &Harness, y: u16) -> String {
    let buffer = harness.terminal.backend().buffer();
    (0..buffer.area().width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

#[test]
fn a_typed_command_is_painted_green_on_the_field_under_the_rule() {
    let mut harness = Harness::standalone(80, 24);
    // The test process's stdout is a pipe, which `NO_COLOR` reads as a
    // colourless terminal.
    harness.app.set_no_color(false);
    harness.type_text(".info tools");
    let frame = harness.draw();
    assert_welcome_snapshot("composer_command_80x24", &frame);
    let buffer = harness.terminal.backend().buffer();
    for row in [COMPOSER_RULE_ROW, COMPOSER_BOTTOM_RULE_ROW] {
        assert!(buffer[(0, row)].modifier.contains(Modifier::BOLD));
        assert_eq!(
            Some(buffer[(0, row)].bg),
            harness.app.theme.surface_raised.bg
        );
        assert_eq!(buffer[(0, row)].fg, harness.app.theme.your_turn.fg.unwrap());
    }
    assert_eq!(
        row_text(&harness, COMPOSER_BOTTOM_RULE_ROW),
        ratatui::symbols::line::HORIZONTAL.repeat(80),
        "{frame}"
    );
    assert!(
        (0..11).all(|x| composer_cell(&harness, x) == (Color::Green, true)),
        "{frame}"
    );
    assert_eq!(composer_cell(&harness, 11), (Color::Reset, false));
    let raised = harness.app.theme.surface_raised.bg;
    assert_eq!(Some(buffer[(0, COMPOSER_TEXT_ROW)].bg), raised);
    assert_eq!(Some(buffer[(79, COMPOSER_TEXT_ROW + 2)].bg), raised);
}

/// A draft's markdown is coloured in place, its marks dimmed and the
/// text as typed; with `tui_composer_markdown` off it is drawn plain.
/// The snapshot guards the text and layout only; the cell assertions
/// check the colours.
#[test]
fn a_drafts_markdown_is_coloured_unless_the_setting_is_off() {
    const DRAFT: &str = "say **hi** to `bob`";
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.type_text(DRAFT);
    let frame = harness.draw();
    assert_welcome_snapshot("composer_markdown_80x24", &frame);
    assert!(row_text(&harness, COMPOSER_TEXT_ROW).starts_with(DRAFT));
    assert_eq!(harness.app.composer_text(), DRAFT);
    let styles = harness.app.theme.composer_markdown.as_ref().unwrap();
    let buffer = harness.terminal.backend().buffer();
    let cell = |x: u16| &buffer[(x, COMPOSER_TEXT_ROW)];
    assert!(cell(4).modifier.contains(Modifier::DIM), "{frame}");
    assert!(cell(6).modifier.contains(Modifier::BOLD), "{frame}");
    assert_eq!(Some(cell(15).fg), styles.code.fg, "{frame}");
    assert_eq!(cell(0).fg, Color::Reset, "{frame}");

    let config = Arc::new(AppConfig {
        tui_composer_markdown: false,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut plain = Harness::new(80, 24, config, footer);
    plain.app.set_no_color(false);
    assert!(plain.app.theme.composer_markdown.is_some());
    plain.type_text(DRAFT);
    plain.draw();
    assert!(row_text(&plain, COMPOSER_TEXT_ROW).starts_with(DRAFT));
    assert_eq!(plain.app.composer_text(), DRAFT);
    let buffer = plain.terminal.backend().buffer();
    assert!(
        (0..u16::try_from(DRAFT.len()).unwrap()).all(|x| {
            let cell = &buffer[(x, COMPOSER_TEXT_ROW)];
            cell.fg == Color::Reset && cell.modifier.is_empty()
        }),
        "{}",
        plain.terminal.backend()
    );
}

/// A sent line's markdown is coloured in the transcript whatever
/// `tui_composer_markdown` says, and left plain bold without colour.
#[test]
fn a_sent_lines_markdown_is_coloured_even_with_the_composer_setting_off() {
    const LINE: &str = "say **hi** to `bob`";
    let config = Arc::new(AppConfig {
        tui_composer_markdown: false,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(80, 24, config, footer);
    for no_color in [false, true] {
        harness.app.set_no_color(no_color);
        harness.app.begin_turn(LINE, false);
        harness.app.end_turn(false, &TurnOutcome::default());
        let frame = harness.draw();
        let bar = if no_color { "> " } else { "\u{258E} " };
        let row = screen_row(&harness, &format!("{bar}{LINE}"));
        let buffer = harness.terminal.backend().buffer();
        let cell = |x: u16| &buffer[(x, row)];
        let text = 2..2 + u16::try_from(LINE.len()).unwrap();
        assert!(
            text.clone()
                .all(|x| cell(x).modifier.contains(Modifier::BOLD)),
            "{frame}"
        );
        if no_color {
            assert!(text.clone().all(|x| cell(x).fg == Color::Reset), "{frame}");
            assert!(
                text.clone()
                    .all(|x| !cell(x).modifier.contains(Modifier::DIM)),
                "{frame}"
            );
        } else {
            let styles = harness.app.theme.composer_markdown.as_ref().unwrap();
            assert!(cell(6).modifier.contains(Modifier::DIM), "{frame}");
            assert_eq!(Some(cell(17).fg), styles.code.fg, "{frame}");
        }
    }
}

/// Checks the composer's two rules in the last drawn frame: `style` on
/// both ends of each, and `label` ending the top one or no title on it.
fn assert_composer_rules(harness: &Harness, style: ratatui::style::Style, label: Option<&str>) {
    let frame = harness.terminal.backend().to_string();
    let top = row_text(harness, COMPOSER_RULE_ROW);
    match label {
        Some(label) => assert!(top.ends_with(label), "{frame}"),
        None => assert_eq!(
            top,
            ratatui::symbols::line::HORIZONTAL.repeat(80),
            "{frame}"
        ),
    }
    let buffer = harness.terminal.backend().buffer();
    for row in [COMPOSER_RULE_ROW, COMPOSER_BOTTOM_RULE_ROW] {
        for x in [0, 79] {
            let cell = &buffer[(x, row)];
            assert_eq!(cell.fg, style.fg.unwrap_or(Color::Reset), "{frame}");
            assert!(cell.modifier.contains(Modifier::BOLD), "{frame}");
        }
    }
}

fn assert_your_turn(harness: &mut Harness) -> String {
    let frame = harness.draw();
    let accent = harness.app.theme.your_turn;
    assert_composer_rules(harness, accent, Some(theme::YOUR_TURN_LABEL));
    frame
}

/// No turn has run yet and the user holds the composer, so the first
/// frame already waits on them.
#[test]
fn the_first_frame_after_boot_is_your_turn() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    assert_your_turn(&mut harness);
}

#[test]
fn a_turn_that_ends_normally_hands_the_composer_back() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = assert_your_turn(&mut harness);
    insta::assert_snapshot!("your_turn_idle_80x24", &frame);
}

#[test]
fn an_auto_continue_pause_hands_the_composer_back() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    harness.app.handle_msg(UiMsg::Notice {
        kind: NoticeKind::AutoContinue,
        text: "auto-continue paused".to_string(),
    });
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = assert_your_turn(&mut harness);
    assert!(frame.contains("auto-continue paused"), "{frame}");
}

#[test]
fn a_turn_that_ends_on_an_error_hands_the_composer_back() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    harness.app.end_turn(
        false,
        &TurnOutcome {
            error: Some("boom".to_string()),
            ..Default::default()
        },
    );
    assert_your_turn(&mut harness);
}

#[test]
fn an_interrupted_turn_hands_the_composer_back() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    harness.app.end_turn(false, &TurnOutcome::default());
    assert_your_turn(&mut harness);
}

/// A question up mid-turn takes the highlight in place of the composer,
/// which is not drawn while it is.
#[test]
fn an_open_question_carries_the_your_turn_highlight() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    let (reply, _answer) = mpsc::channel();
    harness.app.handle_msg(UiMsg::Prompt {
        req: Box::new(confirm_request(None)),
        reply,
    });
    let frame = harness.draw();
    insta::assert_snapshot!("your_turn_question_80x24", &frame);
    assert!(!frame.contains("Type a prompt"), "{frame}");
    let accent = harness.app.theme.your_turn.fg.unwrap();
    let top = (0..24)
        .find(|y| row_text(&harness, *y).ends_with(theme::YOUR_TURN_LABEL))
        .expect("a labelled rule");
    let buffer = harness.terminal.backend().buffer();
    assert_eq!(buffer[(0, top)].fg, accent, "{frame}");
    assert_eq!(buffer[(78, top)].fg, accent, "{frame}");
    let rules: Vec<u16> = (top + 1..24)
        .filter(|y| row_text(&harness, *y) == ratatui::symbols::line::HORIZONTAL.repeat(80))
        .collect();
    assert_eq!(rules.len(), 1, "{frame}");
    assert_eq!(buffer[(0, rules[0])].fg, accent, "{frame}");
}

#[test]
fn sending_takes_the_highlight_away() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    let frame = harness.draw();
    let rule = harness.app.theme.rule;
    assert_composer_rules(&harness, rule, None);
    insta::assert_snapshot!("your_turn_working_80x24", &frame);
}

#[test]
fn typing_mid_turn_fades_the_highlight_without_a_label() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("x", false);
    harness.type_text("next");
    let frame = harness.draw();
    let soft = harness.app.theme.your_turn_soft;
    assert_composer_rules(&harness, soft, None);
    insta::assert_snapshot!("your_turn_typing_80x24", &frame);
}

/// Under `NO_COLOR` the label still marks the turn and the rules keep
/// their plain bold.
#[test]
fn no_color_keeps_the_your_turn_label_without_colour() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(true);
    harness.app.begin_turn("x", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    let rule = harness.app.theme.rule;
    assert_eq!(rule.fg, None);
    assert_composer_rules(&harness, rule, Some(theme::YOUR_TURN_LABEL));
    insta::assert_snapshot!("your_turn_no_color_80x24", &frame);
}

/// Each change of state is drawn by the one frame its event asks for,
/// and an idle composer asks for none after it, typing or not.
#[test]
fn a_state_change_costs_one_frame_and_idle_asks_for_none() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("x", false);
    assert!(harness.app.frames.due_at().is_some());
    harness.render();
    harness.app.frame_drawn();

    harness.app.end_turn(false, &TurnOutcome::default());
    assert!(harness.app.frames.due_at().is_some());
    harness.render();
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);

    harness.type_text("draft");
    assert!(harness.app.frames.due_at().is_some());
    harness.render();
    harness.app.frame_drawn();
    assert_eq!(harness.app.frames.due_at(), None);
}

fn active_agent(name: &str) -> crate::config::Agent {
    crate::config::Agent::test_new(crate::config::AgentConfig {
        name: name.to_string(),
        ..Default::default()
    })
}

fn session_named(name: &str) -> Session {
    let mut session = Session::default();
    session.set_name(name.to_string());
    session
}

fn dividers(harness: &Harness) -> Vec<String> {
    harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Divider { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The root thread in the Ctrl+T pager, from its top.
fn pager_frame(harness: &mut Harness) -> String {
    press_ctrl(harness, 't');
    harness.press(KeyCode::Char('g'));
    let frame = harness.draw();
    harness.press(KeyCode::Char('q'));
    frame
}

/// What a launch starts in has nothing before it to leave, so the rule
/// names it and no divider is drawn.
#[test]
fn a_context_active_at_launch_is_labelled_without_a_divider() {
    let mut ctx = chat_ctx();
    ctx.agent = Some(active_agent("architect"));
    ctx.session = Some(session_named("coyote-tui"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.draw();
    assert!(dividers(&harness).is_empty());
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    assert!(top.starts_with(" architect > coyote-tui "), "{top:?}");
    assert!(top.ends_with(theme::YOUR_TURN_LABEL), "{top:?}");
}

#[test]
fn entering_an_agent_appends_a_divider_and_keeps_the_view() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-k7m", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    ctx.agent = Some(active_agent("sisyphus"));
    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();
    assert_eq!(dividers(&harness), ["entered agent sisyphus"]);
    assert!(frame.contains("before-k7m"), "{frame}");
    assert!(frame.contains(" entered agent sisyphus "), "{frame}");
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    assert!(top.starts_with(" sisyphus "), "{top:?}");
}

#[test]
fn leaving_an_agent_clears_the_view_and_the_pager_keeps_what_came_before() {
    let mut ctx = chat_ctx();
    ctx.agent = Some(active_agent("architect"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-k7m", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    ctx.agent = None;
    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();
    assert_eq!(dividers(&harness), ["left agent architect"]);
    assert!(frame.contains(" left agent architect "), "{frame}");
    assert!(!frame.contains("before-k7m"), "{frame}");
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    assert!(!top.contains("architect"), "{top:?}");
    let pager = pager_frame(&mut harness);
    assert!(pager.contains("before-k7m"), "{pager}");
    assert!(pager.contains("left agent architect"), "{pager}");
}

#[test]
fn a_role_entered_then_left_gets_a_divider_each_and_only_leaving_clears() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-k7m", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    ctx.role = Some(crate::config::Role::new("coder", "You write code."));
    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();
    assert!(frame.contains("before-k7m"), "{frame}");
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    assert!(top.starts_with(" coder "), "{top:?}");

    harness.app.begin_turn("during-k7m", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    ctx.role = None;
    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();
    assert_eq!(
        dividers(&harness),
        ["entered role coder", "left role coder"]
    );
    assert!(!frame.contains("before-k7m"), "{frame}");
    assert!(!frame.contains("during-k7m"), "{frame}");
    assert!(frame.contains(" left role coder "), "{frame}");
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    assert!(!top.contains(" coder "), "{top:?}");
}

/// Leaves a session the way `.exit session` does: the command prints the
/// save line, then the context comes back without the session.
fn leave_saved_session(harness: &mut Harness, ctx: &mut RequestContext) {
    harness.app.begin_turn(".exit session", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: "\u{2713} Saved the session to '/tmp/coyote-tui.yaml'.\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    ctx.session = None;
    harness.app.sync_from_ctx(ctx);
}

#[test]
fn leaving_a_saved_session_says_saved_in_place_of_the_save_line() {
    let mut ctx = chat_ctx();
    ctx.session = Some(session_named("coyote-tui"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-k7m", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    leave_saved_session(&mut harness, &mut ctx);
    assert_eq!(dividers(&harness), ["left session coyote-tui saved"]);
    let saved_line_kept = harness.app.transcript.cells().iter().any(
        |cell| matches!(cell, Cell::Command { output, .. } if output.contains("Saved the session")),
    );
    assert!(!saved_line_kept);
    let frame = harness.draw();
    assert!(!frame.contains("before-k7m"), "{frame}");
    let pager = pager_frame(&mut harness);
    assert!(pager.contains("> .exit session"), "{pager}");
    assert!(!pager.contains("Saved the session"), "{pager}");
}

/// `.save session <name>` on a temp session renames it: the earlier
/// turns stay in the main view, the divider says what it was saved as in
/// place of the save line, and the view is not cleared.
#[test]
fn saving_a_temp_session_under_a_name_keeps_the_view() {
    let mut ctx = chat_ctx();
    ctx.session = Some(session_named("temp"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-s9v", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
    harness.app.begin_turn(".save session notes", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: "\u{2713} Saved the session to '/tmp/notes.yaml'.\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    ctx.session.as_mut().unwrap().set_name("notes".to_string());
    harness.app.sync_from_ctx(&mut ctx);
    assert_eq!(dividers(&harness), ["session temp saved as notes"]);
    assert_eq!(harness.app.transcript.view_floor(), 0);
    let frame = harness.draw();
    assert!(frame.contains("before-s9v"), "{frame}");
    assert!(frame.contains("> .save session notes"), "{frame}");
    assert!(frame.contains(" session temp saved as notes "), "{frame}");
    assert!(!frame.contains("Saved the session"), "{frame}");
}

/// A real leave clears and repaints in the frame right after it: the old
/// turn is gone and the divider shows, with no redraw asked for.
#[test]
fn leaving_a_session_repaints_in_the_next_frame() {
    let mut ctx = chat_ctx();
    ctx.session = Some(session_named("coyote-tui"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("before-r2p", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    assert!(harness.draw().contains("before-r2p"));
    leave_saved_session(&mut harness, &mut ctx);
    let frame = harness.draw();
    assert!(!frame.contains("before-r2p"), "{frame}");
    assert!(frame.contains(" left session coyote-tui saved "), "{frame}");
}

/// The footer names the model the next turn is sent to: an agent's own
/// model, carried into the session it seats, not the config default.
#[test]
fn footer_shows_the_agents_model_with_and_without_its_session() {
    let mut ctx = chat_ctx();
    let mut agent = active_agent("sisyphus");
    agent.set_model(Model::new("openai", "agent-model"));
    ctx.agent = Some(agent);
    assert_eq!(FooterInfo::from_ctx(&ctx).model, "openai:agent-model");

    let app = Arc::clone(&ctx.app.config);
    ctx.session = Some(Session::new_from_ctx(&ctx, &app, "temp").unwrap());
    assert_eq!(FooterInfo::from_ctx(&ctx).model, "openai:agent-model");
}

#[test]
fn footer_follows_a_model_switch_under_an_agent_with_and_without_its_session() {
    let mut ctx = chat_ctx();
    let mut agent = active_agent("sisyphus");
    agent.set_model(Model::new("openai", "agent-model"));
    ctx.agent = Some(agent);
    let app = Arc::clone(&ctx.app.config);

    ctx.set_model_on_role_like(&app, "test-seeded:switched-model")
        .unwrap();
    assert_eq!(
        FooterInfo::from_ctx(&ctx).model,
        "test-seeded:switched-model"
    );

    ctx.session = Some(Session::new_from_ctx(&ctx, &app, "temp").unwrap());
    ctx.set_model_on_role_like(&app, "test-seeded:session-model")
        .unwrap();
    assert_eq!(
        FooterInfo::from_ctx(&ctx).model,
        "test-seeded:session-model"
    );
}

/// An agent's session left saved: the rule keeps the agent alone and the
/// fresh view holds only the divider.
fn context_label_frame(width: u16, height: u16, no_color: bool) -> (Harness, String) {
    let mut ctx = chat_ctx();
    let mut agent = active_agent("architect");
    agent.set_model(ctx.model.clone());
    ctx.agent = Some(agent);
    let mut session = session_named("coyote-tui");
    session.set_model(ctx.model.clone());
    ctx.session = Some(session);
    let mut harness = Harness::new(
        width,
        height,
        Arc::clone(&ctx.app.config),
        FooterInfo::from_ctx(&ctx),
    );
    harness.app.set_no_color(no_color);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("hello", false);
    harness.app.end_turn(false, &TurnOutcome::default());
    leave_saved_session(&mut harness, &mut ctx);
    let frame = harness.draw();
    (harness, frame)
}

#[test]
fn context_label_and_a_left_divider_at_80x24() {
    let (harness, frame) = context_label_frame(80, 24, false);
    let top = row_text(&harness, COMPOSER_RULE_ROW);
    let rule = top
        .strip_prefix(" architect ")
        .and_then(|rest| rest.strip_suffix(" your turn "))
        .unwrap_or_else(|| panic!("{top:?}"));
    assert!(
        !rule.is_empty() && rule.chars().all(|c| c == '\u{2500}'),
        "{top:?}"
    );
    let label = &harness.terminal.backend().buffer()[(1, COMPOSER_RULE_ROW)];
    assert_eq!(
        label.fg,
        harness.app.theme.your_turn.fg.unwrap_or(Color::Reset)
    );
    insta::assert_snapshot!("context_label_80x24", &frame);
}

#[test]
fn context_label_and_a_left_divider_at_40x20() {
    let (_, frame) = context_label_frame(40, 20, false);
    insta::assert_snapshot!("context_label_40x20", &frame);
}

/// Under `NO_COLOR` the label stays, bold and uncoloured like the rule.
#[test]
fn context_label_under_no_color_is_bold_and_uncoloured() {
    let (harness, frame) = context_label_frame(80, 24, true);
    let label = &harness.terminal.backend().buffer()[(1, COMPOSER_RULE_ROW)];
    assert_eq!(label.symbol(), "a");
    assert_eq!(label.fg, Color::Reset);
    assert!(label.modifier.contains(Modifier::BOLD));
    insta::assert_snapshot!("context_label_no_color_80x24", &frame);
}

/// A question's panel stands in for the composer, its top rule naming
/// the context too.
#[test]
fn an_open_question_names_the_context_on_its_top_rule() {
    let mut ctx = chat_ctx();
    ctx.agent = Some(active_agent("architect"));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("x", false);
    let (reply, _answer) = mpsc::channel();
    harness.app.handle_msg(UiMsg::Prompt {
        req: Box::new(confirm_request(None)),
        reply,
    });
    let frame = harness.draw();
    let top = (0..24)
        .map(|y| row_text(&harness, y))
        .find(|row| row.ends_with(theme::YOUR_TURN_LABEL))
        .expect("a labelled rule");
    assert!(top.starts_with(" architect "), "{frame}");
}

/// The rows of the last drawn frame that are a full-width rule, with or
/// without the your-turn label at its right end.
fn full_rules(harness: &Harness) -> Vec<u16> {
    let width = harness.terminal.backend().buffer().area().width;
    let height = harness.terminal.backend().buffer().area().height;
    let horizontal = ratatui::symbols::line::HORIZONTAL;
    let rule = horizontal.repeat(usize::from(width));
    let label = theme::YOUR_TURN_LABEL;
    let labelled = format!(
        "{}{label}",
        horizontal.repeat(usize::from(width).saturating_sub(label.len()))
    );
    (0..height)
        .filter(|&y| {
            let row = row_text(harness, y);
            row == rule || row == labelled
        })
        .collect()
}

/// The three rules a turn draws, above and below the Working row and
/// under the composer, share one bold token: white on a dark theme,
/// black on a light one, uncoloured and still bold under `NO_COLOR`.
#[test]
fn every_separator_rule_is_bold_in_the_rule_colour() {
    for (width, height) in [(80, 24), (40, 20)] {
        for (light, no_color, colour) in [
            (false, false, Color::White),
            (true, false, Color::Black),
            (false, true, Color::Reset),
        ] {
            let config = Arc::new(AppConfig {
                theme: light.then(|| "light".to_string()),
                ..(*plain_config()).clone()
            });
            let footer = FooterInfo {
                model: "openai:test-model".to_string(),
                ..FooterInfo::default()
            };
            let mut harness = Harness::new(width, height, config, footer);
            harness.app.set_no_color(no_color);
            harness.app.begin_turn("read it", false);
            let frame = harness.draw();
            if !light && !no_color {
                assert_welcome_snapshot(&format!("separator_rules_{width}x{height}"), &frame);
            }
            let rows = full_rules(&harness);
            assert_eq!(rows.len(), 3, "{frame}");
            let working = (0..height)
                .find(|&y| row_text(&harness, y).contains("Working"))
                .expect("a Working row");
            assert_eq!(rows[0] + 1, working, "{frame}");
            assert_eq!(rows[1], working + 1, "{frame}");
            let buffer = harness.terminal.backend().buffer();
            for row in rows {
                for x in [0, width - 1] {
                    let cell = &buffer[(x, row)];
                    assert_eq!(cell.fg, colour, "{light} {no_color} row {row}");
                    assert!(cell.modifier.contains(Modifier::BOLD), "row {row}");
                    assert!(!cell.modifier.contains(Modifier::DIM), "row {row}");
                }
            }
        }
    }
}

#[test]
fn no_color_keeps_the_command_bold_without_colour_or_surface() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(true);
    harness.type_text(".info tools");
    let frame = harness.draw();
    assert_welcome_snapshot("composer_command_no_color_80x24", &frame);
    assert!(
        (0..11).all(|x| composer_cell(&harness, x) == (Color::Reset, true)),
        "{frame}"
    );
    let buffer = harness.terminal.backend().buffer();
    assert!((0..80).all(|x| buffer[(x, COMPOSER_TEXT_ROW)].bg == Color::Reset));
}

/// The background of column 0 on each row of the last frame drawn.
fn row_backgrounds(harness: &Harness) -> Vec<Color> {
    let buffer = harness.terminal.backend().buffer();
    (0..buffer.area().height)
        .map(|y| buffer[(0, y)].bg)
        .collect()
}

/// An idle frame on the dark or light theme after a command and a turn
/// with a line sent mid-turn, so the transcript holds both faded headers.
fn surface_frame(width: u16, height: u16, light: bool, no_color: bool) -> (Harness, String) {
    let config = Arc::new(AppConfig {
        theme: light.then(|| "light".to_string()),
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(width, height, config, footer);
    harness.app.set_no_color(no_color);
    harness.app.begin_turn(".info", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: "model    openai:test-model\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    let frame = mid_turn_transcript(&mut harness);
    (harness, frame)
}

/// Each region sits on its own surface: the transcript and the rule under
/// it on the base, the status row and the footer on the chrome, the
/// composer with its two rules on the raised one, and each row of a
/// user's line on the tint across the whole width. The echoed command and
/// the mid-turn marker take the faded colour.
#[test]
fn each_region_is_drawn_on_its_theme_surface() {
    for (width, height) in [(80, 24), (40, 20)] {
        for light in [false, true] {
            let (harness, frame) = surface_frame(width, height, light, false);
            if !light {
                assert_welcome_snapshot(&format!("surface_colours_{width}x{height}"), &frame);
            }
            let theme = &harness.app.theme;
            let [base, raised, chrome, tint] = [
                theme.surface_base,
                theme.surface_raised,
                theme.surface_chrome,
                theme.user_prompt_tint,
            ]
            .map(|surface| surface.bg.expect("a coloured surface"));
            let follow_up = screen_row(&harness, "\u{258E} follow-up k4e-m");
            let explain = screen_row(&harness, "\u{258E} explain");
            let rules = full_rules(&harness);
            let [rule, composer_top, composer_bottom] = rules[..] else {
                panic!("three rules expected: {rules:?}\n{frame}");
            };
            let footer = height - 1;
            assert_eq!(composer_bottom + 1, footer, "{frame}");
            let expected: Vec<Color> = (0..height)
                .map(|y| match y {
                    y if y == rule + 1 || y == footer => chrome,
                    y if (composer_top..=composer_bottom).contains(&y) => raised,
                    y if y == follow_up || y == explain => tint,
                    _ => base,
                })
                .collect();
            assert_eq!(row_backgrounds(&harness), expected, "{light}: {frame}");
            let buffer = harness.terminal.backend().buffer();
            for y in 0..height {
                assert!(
                    (0..width).all(|x| buffer[(x, y)].bg == expected[usize::from(y)]),
                    "{light} row {y}: {frame}"
                );
            }
            let faded = theme.faded.fg;
            for needle in ["> .info", "(sent mid-turn)"] {
                assert_eq!(Some(style_at(&harness, needle).0), faded, "{needle}");
            }
        }
    }
}

const MARKDOWN_SAMPLE: &str = "# Heading\n\n1. a numbered item with `inline code`\n2. a **bold** word and a [link](https://example.com)\n\nPlain prose under the list.\n\n```rust\nfn main() {}\n```\n";

/// A themed reply in markdown drawn on an idle frame.
fn markdown_frame(width: u16, height: u16, no_color: bool) -> (Harness, String) {
    let config = Arc::new(AppConfig {
        highlight: true,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(width, height, config, footer);
    harness.app.set_no_color(no_color);
    harness.app.begin_turn("show markdown", false);
    harness
        .app
        .handle_msg(UiMsg::AssistantText(MARKDOWN_SAMPLE.to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    (harness, frame)
}

/// Every cell of a rendered markdown reply (heading, list, inline code,
/// link, prose and the fenced block) sits on the transcript's surface:
/// no span carries the terminal's own background over it. The prompt
/// above it sits on the tint.
#[test]
fn rendered_markdown_sits_on_the_transcript_surface() {
    for (width, height) in [(80, 24), (40, 20)] {
        let (harness, frame) = markdown_frame(width, height, false);
        assert_welcome_snapshot(&format!("markdown_on_surface_{width}x{height}"), &frame);
        assert!(
            frame.contains("Heading") && frame.contains("main"),
            "{frame}"
        );
        let base = harness.app.theme.surface_base.bg.expect("a coloured base");
        let tint = harness.app.theme.user_prompt_tint.bg.expect("a tint");
        let rule = full_rules(&harness)[0];
        let buffer = harness.terminal.backend().buffer();
        for y in 0..rule {
            let expected = if buffer[(0, y)].symbol() == "\u{258E}" {
                tint
            } else {
                base
            };
            for x in 0..width {
                assert_eq!(
                    buffer[(x, y)].bg,
                    expected,
                    "({x}, {y}) {:?}:\n{frame}",
                    buffer[(x, y)].symbol()
                );
            }
        }
    }
    let (harness, frame) = markdown_frame(80, 24, true);
    let buffer = harness.terminal.backend().buffer();
    assert!(
        buffer.content().iter().all(|cell| cell.bg == Color::Reset),
        "{frame}"
    );
}

/// One row on a frame 80 columns wide and two on one 40 wide.
const LONG_PROMPT: &str = "explain how the transcript marks the lines I typed apart from replies";

/// An idle frame after one turn sent `LONG_PROMPT` and got a reply.
fn prompt_frame(width: u16, height: u16, no_color: bool) -> (Harness, String) {
    let mut harness = Harness::standalone(width, height);
    harness.app.set_no_color(no_color);
    harness.app.begin_turn(LONG_PROMPT, false);
    harness
        .app
        .handle_msg(UiMsg::AssistantText("a reply".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    (harness, frame)
}

/// The rows of the last frame a user's line took, from the one that
/// starts with the bar and `text` to the last that starts with the bar,
/// each checked for the look: the bar in the your-turn colour, the tint
/// across the whole width, and the text bold at the terminal's own
/// brightness.
fn assert_user_prompt_rows(harness: &Harness, text: &str, frame: &str) -> Vec<u16> {
    let theme = &harness.app.theme;
    let tint = theme.user_prompt_tint.bg.expect("a tint");
    let bar = theme.user_prompt_bar.fg.expect("a bar colour");
    let buffer = harness.terminal.backend().buffer();
    let first = screen_row(harness, &format!("{}{text}", cells::PROMPT_BAR));
    let rows: Vec<u16> = (first..buffer.area.height)
        .take_while(|&y| buffer[(0, y)].symbol() == "\u{258E}")
        .collect();
    for &y in &rows {
        assert_eq!(buffer[(0, y)].fg, bar, "row {y}: {frame}");
        for x in 0..buffer.area.width {
            assert_eq!(buffer[(x, y)].bg, tint, "({x}, {y}): {frame}");
        }
        let text = &buffer[(2, y)];
        assert_eq!(text.fg, Color::Reset, "row {y}: {frame}");
        assert!(text.modifier.contains(Modifier::BOLD), "row {y}: {frame}");
        assert!(!text.modifier.contains(Modifier::DIM), "row {y}: {frame}");
    }
    rows
}

/// Every row of a user's line, the wrapped one too, leads with the bar
/// and sits on the tint across the transcript's width; the rows around
/// it stay on the base.
#[test]
fn a_user_line_sits_on_a_full_width_tint_behind_an_accent_bar() {
    for (width, height, rows) in [(80, 24, 1), (40, 20, 2)] {
        let (harness, frame) = prompt_frame(width, height, false);
        assert_welcome_snapshot(&format!("user_prompt_{width}x{height}"), &frame);
        let prompt = assert_user_prompt_rows(&harness, "explain", &frame);
        assert_eq!(prompt.len(), rows, "{frame}");
        let base = harness.app.theme.surface_base.bg;
        let below = prompt[rows - 1] + 1;
        let buffer = harness.terminal.backend().buffer();
        assert_eq!(Some(buffer[(0, below)].bg), base, "{frame}");
    }
}

/// Under `NO_COLOR` each row of a user's line leads with an ASCII `> `
/// and nothing is tinted or coloured; the text stays bold.
#[test]
fn under_no_color_a_user_line_keeps_an_ascii_bar_and_no_tint() {
    for (width, height, rows) in [(80, 24, 1), (40, 20, 2)] {
        let (harness, frame) = prompt_frame(width, height, true);
        assert_welcome_snapshot(&format!("user_prompt_nocolor_{width}x{height}"), &frame);
        assert!(!frame.contains('\u{258E}'), "{frame}");
        let first = screen_row(&harness, "> explain");
        let buffer = harness.terminal.backend().buffer();
        for y in first..first + rows {
            assert!(row_text(&harness, y).starts_with("> "), "row {y}: {frame}");
            for x in 0..width {
                let cell = &buffer[(x, y)];
                assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset), "{frame}");
            }
            assert!(buffer[(2, y)].modifier.contains(Modifier::BOLD), "{frame}");
        }
        assert!(
            !row_text(&harness, first + rows).starts_with("> "),
            "{frame}"
        );
    }
}

/// The transcript view draws a user's line as the main view does.
#[test]
fn the_transcript_view_draws_a_user_line_as_the_main_view_does() {
    for (width, height, rows) in [(80, 24, 1), (40, 20, 2)] {
        let (mut harness, _) = prompt_frame(width, height, false);
        harness.app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(harness.app.pager().is_some());
        let frame = harness.draw();
        let prompt = assert_user_prompt_rows(&harness, "explain", &frame);
        assert_eq!(prompt.len(), rows, "{frame}");
    }
}

/// Under `NO_COLOR` no region is filled.
#[test]
fn no_color_fills_no_region() {
    for (width, height) in [(80, 24), (40, 20)] {
        let (harness, frame) = surface_frame(width, height, false, true);
        let buffer = harness.terminal.backend().buffer();
        for y in 0..height {
            assert!(
                (0..width).all(|x| buffer[(x, y)].bg == Color::Reset),
                "row {y}: {frame}"
            );
        }
    }
}

/// The textarea draws its cursor as a reversed cell; after the draft
/// it has to sit on the field's text rows, not on the rule.
#[test]
fn the_cursor_sits_inside_the_field_under_the_rule() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    harness.render();
    let buffer = harness.terminal.backend().buffer();
    let cursor = buffer
        .area
        .positions()
        .find(|position| buffer[*position].modifier.contains(Modifier::REVERSED))
        .expect("the composer draws its cursor");
    assert_eq!((cursor.x, cursor.y), (5, COMPOSER_TEXT_ROW));
}

fn palette(harness: &Harness) -> Option<&PaletteState> {
    match &harness.app.view {
        View::Palette(palette) => Some(palette),
        _ => None,
    }
}

#[test]
fn a_typed_sigil_opens_the_palette_with_no_highlight() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".");
    let palette = palette(&harness).expect("the palette opens on a sigil");
    assert_eq!(palette.highlight, None);
    assert!(palette.rows.iter().any(|row| row.value == ".help "));
    assert_eq!(palette.token_range, 0..1);
    harness.type_text("in");
    let frame = harness.draw();
    assert_welcome_snapshot("palette_open_80x24", &frame);
    assert!(frame.contains(".info"), "{frame}");
    assert!(frame.contains("Show system info"), "{frame}");
}

/// Seeded from the context, the first `.` lists what the context
/// allows, the rows the REPL completer gives: the tool and skill
/// commands a state without function calling hides, and `.agent`,
/// since function calling and skills are capabilities, not an active
/// role, session, RAG or agent.
#[test]
fn the_palette_seeded_from_the_context_lists_what_the_context_allows() {
    let mut ctx = chat_ctx();
    assert!(ctx.app.config.function_calling_support);
    assert!(ctx.resolved_skills_enabled());
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.press_with_ctx(KeyCode::Char('.'), Some(&ctx));
    let rows: Vec<&str> = palette(&harness)
        .expect("the palette opens on a sigil")
        .rows
        .iter()
        .map(|row| row.value.trim_end())
        .collect();
    for present in [".info tools", ".skill load", ".tool enable", ".agent"] {
        assert!(rows.contains(&present), "{present} missing from {rows:?}");
    }
}

#[test]
fn enter_with_no_highlight_submits_the_line() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".in");
    assert!(palette(&harness).is_some());
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(".in".to_string(), Vec::new()))
    );
    assert!(palette(&harness).is_none());
    assert!(harness.app.composer.is_empty());
}

/// Mid-turn the same Enter holds the line instead; a command waits
/// without reaching the loop.
#[test]
fn enter_with_the_palette_open_and_no_highlight_queues_the_command_mid_turn() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text(".macro");
    assert_eq!(
        palette(&harness).map(|palette| palette.highlight),
        Some(None)
    );
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: ".macro".to_string(),
            images: Vec::new(),
            command: true
        }]
    );
    assert!(palette(&harness).is_none());
    assert!(harness.app.composer.is_empty());
}

/// A bare `.agent` mid-turn opens the Agents pop-up rather than waiting
/// behind the turn.
#[test]
fn a_bare_agent_mid_turn_opens_its_popup_instead_of_queueing() {
    let mut harness = Harness::with_control(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text(".agent");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.top_popup(), Some(PopupId::Agents));
    assert!(harness.app.queued.is_empty());
    assert!(harness.app.composer.is_empty());
}

/// A command that only reads goes to the loop to run beside the turn,
/// from the palette as from the bare composer.
#[test]
fn enter_with_the_palette_open_runs_a_reading_command_mid_turn() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text(".info");
    assert_eq!(
        palette(&harness).map(|palette| palette.highlight),
        Some(None)
    );
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::RunNow(".info".to_string()))
    );
    assert!(harness.app.queued.is_empty());
    assert!(palette(&harness).is_none());
    assert!(harness.app.composer.is_empty());
}

#[test]
fn tab_highlights_the_first_row_and_enter_takes_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".inf");
    assert!(harness.press(KeyCode::Tab).is_none());
    let open = palette(&harness).expect("still open");
    assert_eq!(open.highlight, Some(0));
    let first = open.rows[0].value.clone();
    assert!(
        first.starts_with(".in") && first.ends_with(' '),
        "{first:?}"
    );
    assert!(harness.press(KeyCode::Enter).is_none());
    assert_eq!(harness.app.composer_text(), first);
    assert!(palette(&harness).is_none_or(|open| open.token_range.start > 0));
    harness.type_text("x");
    assert_eq!(harness.app.composer_text(), format!("{first}x"));
}

#[test]
fn up_from_the_first_row_clears_the_highlight() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".");
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    assert_eq!(palette(&harness).unwrap().highlight, Some(1));
    harness.press(KeyCode::BackTab);
    assert_eq!(palette(&harness).unwrap().highlight, Some(0));
    harness.press(KeyCode::Up);
    assert_eq!(palette(&harness).unwrap().highlight, None);
}

#[test]
fn esc_closes_the_palette_without_interrupting_or_losing_the_draft() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hello", false);
    harness.type_text(".in");
    assert!(palette(&harness).is_some());
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(palette(&harness).is_none());
    assert_eq!(harness.app.composer_text(), ".in");
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    harness.type_text("f");
    assert!(palette(&harness).is_some(), "an edit reopens it");
}

#[test]
fn tab_reopens_a_closed_palette_on_a_command_line() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".in");
    harness.press(KeyCode::Esc);
    assert!(palette(&harness).is_none());
    harness.press(KeyCode::Tab);
    assert!(palette(&harness).is_some());
    assert_eq!(harness.app.composer_text(), ".in");
}

/// A fence opened in front of the command still gets the palette,
/// with the token to replace behind the fence.
#[test]
fn a_fenced_command_line_opens_the_palette_behind_the_fence() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("::: .in");
    let palette = palette(&harness).expect("the fenced line opens the palette");
    assert!(palette.rows.iter().any(|row| row.value == ".info "));
    assert_eq!(palette.token_range, 4..7);
}

#[test]
fn a_space_after_a_full_command_keeps_the_palette_only_for_arguments() {
    let ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    for c in ".help".chars() {
        harness.press_with_ctx(KeyCode::Char(c), Some(&ctx));
    }
    assert!(palette(&harness).is_some());
    harness.press_with_ctx(KeyCode::Char(' '), Some(&ctx));
    assert!(palette(&harness).is_none());

    harness.app.set_composer_text(".set");
    harness.app.refresh_palette(Some(&ctx));
    harness.press_with_ctx(KeyCode::Char(' '), Some(&ctx));
    let palette = palette(&harness).expect("the settable keys are rows");
    assert!(palette.rows.iter().all(|row| !row.value.starts_with('.')));
    // Argument values keep the completer's trailing space, so the
    // accepted token ends ready for the next one.
    assert!(
        palette.rows.iter().any(|row| row.value == "highlight "),
        "{:?}",
        palette.rows
    );
    assert_eq!(palette.token_range, 5..5);
    harness.press_with_ctx(KeyCode::Tab, Some(&ctx));
    let first = palette_first_value(&harness);
    harness.press_with_ctx(KeyCode::Enter, Some(&ctx));
    assert_eq!(harness.app.composer_text(), format!(".set {first}"));
}

fn palette_first_value(harness: &Harness) -> String {
    palette(harness).unwrap().rows[0].value.clone()
}

#[test]
fn mid_turn_the_palette_lists_commands_from_the_snapshot_only() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hello", false);
    harness.type_text(".set ");
    assert!(palette(&harness).is_none());
    harness.app.set_composer_text(".h");
    harness.app.refresh_palette(None);
    let palette = palette(&harness).expect("commands need no context");
    assert!(palette.rows.iter().any(|row| row.value == ".help "));
}

/// The palette's rows for `line`, with the context in hand when `ctx` is
/// given and from what the app cached of it otherwise.
fn palette_for_line(
    harness: &mut Harness,
    line: &str,
    ctx: Option<&RequestContext>,
) -> Option<PaletteState> {
    harness.app.set_composer_text(line);
    harness.app.refresh_palette(ctx);
    palette(harness).cloned()
}

#[test]
fn mid_turn_mesh_arguments_are_the_rows_the_context_offered() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    let lines = [
        ".mesh ",
        ".mesh people ",
        ".mesh session ",
        ".mesh access trust ",
        ".mesh access revoke --stale ",
        ".mesh steering grant ",
    ];
    let live: Vec<Option<PaletteState>> = lines
        .iter()
        .map(|line| palette_for_line(&mut harness, line, Some(&ctx)))
        .collect();
    harness.app.begin_turn("hello", false);
    for (line, live) in lines.iter().zip(live) {
        assert!(live.is_some(), "{line:?} has rows with the context in hand");
        assert_eq!(palette_for_line(&mut harness, line, None), live, "{line:?}");
    }
}

/// The peers the context listed when it was last in hand are offered
/// while a turn has it, even for a peer heard since; the next sync
/// brings that peer in.
// The mesh test node it runs on is built for unix only.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn mid_turn_mesh_peer_rows_are_the_ones_last_listed() {
    use crate::mesh::test_support::{derived_sighting, started_runtime};

    let _guard = TestConfigDirGuard::new("tui-mesh-arguments");
    let started = started_runtime("tui-mesh-arguments").await;
    let mut ctx = chat_ctx();
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    let now = std::time::SystemTime::now();
    started
        .runtime
        .peers()
        .observe(derived_sighting("tui-mesh-arguments-bea", Some("Bea")), now);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    let line = ".mesh people info ";
    let live = palette_for_line(&mut harness, line, Some(&ctx)).expect("Bea is a row");

    started
        .runtime
        .peers()
        .observe(derived_sighting("tui-mesh-arguments-cal", Some("Cal")), now);
    assert_ne!(
        palette_for_line(&mut harness, line, Some(&ctx)),
        Some(live.clone())
    );
    harness.app.begin_turn("hello", false);
    assert_eq!(
        palette_for_line(&mut harness, line, None),
        Some(live.clone())
    );

    harness.app.sync_from_ctx(&mut ctx);
    let refreshed = palette_for_line(&mut harness, line, Some(&ctx)).expect("Cal is a row");
    assert_eq!(refreshed.rows.len(), live.rows.len() + 1);
    assert_eq!(palette_for_line(&mut harness, line, None), Some(refreshed));

    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

/// Completing a `.mesh` line mid-turn leaves the submit as it was: a
/// command that reads runs beside the turn, one that changes the tools
/// waits for it.
#[test]
fn a_mesh_command_completed_mid_turn_runs_or_waits_as_before() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("explain", false);

    harness.type_text(".mesh status ");
    let band = palette(&harness).expect("the cached arguments are rows");
    assert!(band.rows.iter().any(|row| row.value == "clear"), "{band:?}");
    assert!(matches!(
        harness.press(KeyCode::Enter),
        Some(Command::RunNow(line)) if line.trim_end() == ".mesh status"
    ));
    assert!(harness.app.queued.is_empty());

    harness.type_text(".mesh off ");
    let band = palette(&harness).expect("the cached arguments are rows");
    assert!(band.rows.iter().any(|row| row.value == "--yes"), "{band:?}");
    assert_eq!(harness.press(KeyCode::Enter), None);
    let queued: Vec<&str> = harness
        .app
        .queued
        .iter()
        .map(|line| line.text.trim_end())
        .collect();
    assert_eq!(queued, [".mesh off"]);
    assert!(harness.draw().contains("pending: 1"));
}

#[test]
fn a_prompt_arriving_closes_the_palette() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("hello", false);
    harness.type_text(".in");
    assert!(palette(&harness).is_some());
    let asker = ask_on_a_thread(&mut harness, confirm_request(None));
    assert!(palette(&harness).is_none());
    assert!(matches!(
        harness.app.key_context().modal,
        Some(ModalKind::Confirm { .. })
    ));
    harness.press(KeyCode::Esc);
    assert!(matches!(asker.join().unwrap(), Ok(PromptAnswer::Cancelled)));
}

#[test]
fn a_second_line_closes_the_palette() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".in");
    assert!(palette(&harness).is_some());
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    harness.app.refresh_palette(None);
    assert!(palette(&harness).is_none());
}

/// The composer can change under an open band without a key (an
/// editor's result, a rewind's prefill). Enter on the highlight then
/// closes the band and leaves the draft as it is: the band's token
/// range belongs to a line that is gone.
#[test]
fn enter_on_a_palette_left_behind_by_an_edit_closes_it_and_keeps_the_draft() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".in");
    harness.press(KeyCode::Tab);
    assert!(palette(&harness).is_some_and(|open| open.highlighted().is_some()));
    harness.app.set_composer_text(".i");
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(harness.app.handle_key(enter), None);
    assert!(palette(&harness).is_none());
    assert_eq!(harness.app.composer_text(), ".i");

    harness.type_text("n");
    harness.press(KeyCode::Tab);
    assert!(palette(&harness).is_some_and(|open| open.highlighted().is_some()));
    harness.app.set_composer_text("x");
    assert_eq!(harness.app.handle_key(enter), None);
    assert!(palette(&harness).is_none());
    assert_eq!(harness.app.composer_text(), "x");
}

#[test]
fn the_palette_band_sits_above_the_rule_and_keeps_the_transcript_minimum() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text(".");
    harness.render();
    let rows = harness.app.band_rows(Rect::new(0, 0, 80, 24));
    assert_eq!(rows, bottom_pane::BAND_MAX_ROWS);
    let frame = harness.terminal.backend().to_string();
    assert!(row_text(&harness, COMPOSER_RULE_ROW).contains(ratatui::symbols::line::HORIZONTAL));
    assert!(
        row_text(&harness, COMPOSER_RULE_ROW - 1).contains("(+"),
        "{frame}"
    );
    assert!(
        row_text(&harness, COMPOSER_RULE_ROW - rows).starts_with('.'),
        "{frame}"
    );
    assert_eq!(
        row_text(&harness, COMPOSER_RULE_ROW - rows - 1).trim(),
        fitted(IDLE_STATUS, 80),
        "the status row sits between the transcript and the band\n{frame}"
    );
    assert!(
        row_text(&harness, COMPOSER_RULE_ROW - rows - 2)
            .starts_with(ratatui::symbols::line::HORIZONTAL),
        "the rule sits between the transcript and the status row\n{frame}"
    );

    harness.resize(80, 14);
    harness.render();
    let room = 14 - (harness.app.composer.rows(80) + FIXED_ROWS + TRANSCRIPT_MIN_ROWS);
    assert_eq!(harness.app.band_rows(Rect::new(0, 0, 80, 14)), room);
    let frame = harness.terminal.backend().to_string();
    let band_top = 14 - 1 - harness.app.composer.rows(80) - room;
    let transcript_rule = screen_row(&harness, ratatui::symbols::line::HORIZONTAL);
    assert_eq!(transcript_rule, band_top - 2, "{frame}");
    assert!(
        transcript_rule >= TRANSCRIPT_MIN_ROWS,
        "the band took the transcript's minimum\n{frame}"
    );
    assert!(row_text(&harness, band_top).starts_with('.'), "{frame}");
    assert!(
        row_text(&harness, band_top + room - 1).contains("(+"),
        "the hidden count is the band's last row\n{frame}"
    );
    assert!(
        row_text(&harness, band_top + room).contains(ratatui::symbols::line::HORIZONTAL),
        "the rule follows the band\n{frame}"
    );
}

fn submit(harness: &mut Harness, line: &str) {
    harness.type_text(line);
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(line.to_string(), Vec::new()))
    );
}

#[test]
fn up_and_down_on_a_single_line_walk_the_history_around_the_draft() {
    let mut harness = Harness::standalone(80, 24);
    assert!(harness.app.history_file.is_none(), "tests keep no file");
    submit(&mut harness, "first");
    submit(&mut harness, "second");
    harness.type_text("draft");
    assert!(harness.press(KeyCode::Up).is_none());
    assert_eq!(harness.app.composer_text(), "second");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "first");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "first", "the oldest holds");
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "second");
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "draft");
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "draft");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("draft".to_string(), Vec::new()))
    );
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "draft");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "second");
}

/// A recalled multi-line entry is walked through a line at a time: Up
/// from its end climbs to its top line before stepping older, and Down
/// back into it lands on that top line and descends before stepping
/// newer, to the draft.
#[test]
fn up_and_down_walk_through_a_multi_line_entry_before_leaving_it() {
    let mut harness = Harness::standalone(80, 24);
    for line in ["first", "two\nlines"] {
        harness.app.history.push(line);
    }
    harness.type_text("draft");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "two\nlines");
    assert!(harness.app.composer.cursor_on_last_line());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "two\nlines", "Up moved a line");
    assert!(harness.app.composer.cursor_on_first_line());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "first");
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "two\nlines");
    assert!(harness.app.composer.cursor_on_first_line());
    harness.press(KeyCode::Down);
    assert_eq!(
        harness.app.composer_text(),
        "two\nlines",
        "Down moved a line"
    );
    assert!(harness.app.composer.cursor_on_last_line());
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "draft");
}

/// Ctrl+P and Ctrl+N walk a recalled multi-line entry the way Up and
/// Down do: a line at a time inside it, and on to the neighbouring entry
/// from its first or last line.
#[test]
fn ctrl_p_and_ctrl_n_walk_through_a_multi_line_entry_before_leaving_it() {
    let mut harness = Harness::standalone(80, 24);
    for line in ["first", "two\nlines"] {
        harness.app.history.push(line);
    }
    harness.type_text("draft");
    harness.app.handle_key(ctrl(KeyCode::Char('p')));
    assert_eq!(harness.app.composer_text(), "two\nlines");
    assert!(harness.app.composer.cursor_on_last_line());
    harness.app.handle_key(ctrl(KeyCode::Char('p')));
    assert_eq!(
        harness.app.composer_text(),
        "two\nlines",
        "Ctrl+P moved a line"
    );
    assert!(harness.app.composer.cursor_on_first_line());
    harness.app.handle_key(ctrl(KeyCode::Char('p')));
    assert_eq!(harness.app.composer_text(), "first");
    harness.app.handle_key(ctrl(KeyCode::Char('n')));
    assert_eq!(harness.app.composer_text(), "two\nlines");
    assert!(harness.app.composer.cursor_on_first_line());
    harness.app.handle_key(ctrl(KeyCode::Char('n')));
    assert_eq!(
        harness.app.composer_text(),
        "two\nlines",
        "Ctrl+N moved a line"
    );
    assert!(harness.app.composer.cursor_on_last_line());
    harness.app.handle_key(ctrl(KeyCode::Char('n')));
    assert_eq!(harness.app.composer_text(), "draft");
}

/// A recalled command line is not an edit: the palette stays shut so
/// Up keeps walking instead of moving a highlight, and the first real
/// edit brings the palette back.
#[test]
fn walking_the_history_does_not_reopen_the_palette() {
    let mut harness = Harness::standalone(80, 24);
    for line in [".info", "plain", ".help"] {
        harness.app.history.push(line);
    }
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), ".help");
    assert!(palette(&harness).is_none());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "plain");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), ".info");
    assert!(palette(&harness).is_none());
    harness.press(KeyCode::Backspace);
    assert_eq!(harness.app.composer_text(), ".inf");
    assert!(palette(&harness).is_some());
}

/// A command line recalled through the Ctrl+R search is a history
/// walk too: no palette over it, and the next Up walks on.
#[test]
fn recalling_from_the_search_does_not_reopen_the_palette() {
    let mut harness = Harness::standalone(80, 24);
    for line in [".info", "plain", ".help"] {
        harness.app.history.push(line);
    }
    harness.app.handle_key(ctrl(KeyCode::Char('r')));
    harness.type_text(".he");
    assert_eq!(search(&harness).unwrap().matches, [".help"]);
    assert!(harness.press(KeyCode::Enter).is_none());
    assert_eq!(harness.app.composer_text(), ".help");
    assert!(palette(&harness).is_none());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), ".help");
    assert!(palette(&harness).is_none());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "plain");
}

/// Clearing the composer mid-walk, or recalling an entry through the
/// search mid-walk, ends the walk: the next Up starts from the newest
/// entry rather than carrying on from where the walk was.
#[test]
fn clearing_or_searching_ends_the_history_walk() {
    let mut harness = Harness::standalone(80, 24);
    for line in [".info", "plain", ".help"] {
        harness.app.history.push(line);
    }
    harness.press(KeyCode::Up);
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "plain");
    harness.app.handle_key(ctrl(KeyCode::Char('c')));
    assert!(harness.app.composer.is_empty());
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), ".help");

    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "plain");
    harness.app.handle_key(ctrl(KeyCode::Char('r')));
    harness.type_text(".in");
    assert!(harness.press(KeyCode::Enter).is_none());
    assert_eq!(harness.app.composer_text(), ".info");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), ".help");
}

#[test]
fn the_arrows_of_a_multi_line_draft_stay_with_the_cursor() {
    let mut harness = Harness::standalone(80, 24);
    submit(&mut harness, "old line");
    harness.type_text("one");
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    harness.type_text("two");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "one\ntwo");
    harness.type_text("!");
    assert_eq!(harness.app.composer_text(), "one!\ntwo");
}

#[test]
fn a_submitted_line_is_recorded_in_the_history_file_when_one_is_kept() {
    let dir = std::env::temp_dir().join(format!(
        "coyote-tui-history-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("history");
    let mut harness = Harness::standalone(80, 24);
    harness.app.history_file = Some(path.clone());
    submit(&mut harness, "hello");
    submit(&mut harness, ".info");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n.info\n");
    std::fs::remove_dir_all(dir).unwrap();

    let saving = AppConfig {
        save_shell_history: true,
        ..Default::default()
    };
    assert!(history_file(&saving, None).is_some_and(|p| p.ends_with("default")));
    assert!(history_file(&saving, Some("a/b")).is_some_and(|p| p.ends_with("session_a_b")));
    assert_eq!(history_file(&plain_config(), Some("a")), None);
}

/// The plain REPL shares the history file and does not know `.keys`,
/// so the line never reaches the file, while Up in this session
/// still brings it back.
#[test]
fn dot_keys_is_recalled_in_the_session_but_never_written_to_the_history_file() {
    let dir = crate::testing::ScratchDirGuard::new("tui-history-keys");
    let path = dir.path.join("history");
    let mut harness = Harness::standalone(80, 24);
    harness.app.history_file = Some(path.clone());
    submit(&mut harness, "hello");
    harness.type_text(".keys");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert!(harness.app.help_mut().is_some(), ".keys opens the help");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(harness.app.help_mut().is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
    assert_eq!(ComposerHistory::load(&path).unwrap().search(""), ["hello"]);
    assert_eq!(harness.press(KeyCode::Up), None);
    assert_eq!(harness.app.composer_text(), ".keys");
    assert_eq!(harness.press(KeyCode::Up), None);
    assert_eq!(harness.app.composer_text(), "hello");
}

fn search(harness: &Harness) -> Option<&SearchState> {
    match &harness.app.view {
        View::HistorySearch(search) => Some(search),
        _ => None,
    }
}

#[test]
fn ctrl_r_opens_the_search_band_whose_filter_narrows_and_enter_recalls() {
    let mut harness = Harness::standalone(80, 24);
    submit(&mut harness, "git status");
    submit(&mut harness, "cargo test");
    submit(&mut harness, "git log");
    assert!(harness.app.handle_key(ctrl(KeyCode::Char('r'))).is_none());
    let open = search(&harness).expect("the band opens");
    assert_eq!(open.matches, ["git log", "cargo test", "git status"]);
    harness.type_text("git");
    let open = search(&harness).unwrap();
    assert_eq!(open.filter, "git");
    assert_eq!(open.matches, ["git log", "git status"]);
    assert_eq!(harness.app.composer_text(), "", "typing goes to the filter");
    let frame = harness.draw();
    assert!(frame.contains("history: git"), "{frame}");
    assert!(!frame.contains("cargo test"), "{frame}");
    harness.press(KeyCode::Down);
    assert!(harness.press(KeyCode::Enter).is_none());
    assert!(search(&harness).is_none());
    assert_eq!(harness.app.composer_text(), "git status");

    harness.app.handle_key(ctrl(KeyCode::Char('r')));
    harness.type_text("x");
    harness.press(KeyCode::Backspace);
    assert_eq!(search(&harness).unwrap().filter, "");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(search(&harness).is_none());
    assert_eq!(harness.app.composer_text(), "git status");
}

#[test]
fn the_search_band_with_no_matches_closes_on_enter_leaving_the_draft() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    harness.app.handle_key(ctrl(KeyCode::Char('r')));
    assert!(search(&harness).unwrap().matches.is_empty());
    let frame = harness.draw();
    assert!(frame.contains("(no matches)"), "{frame}");
    assert!(harness.press(KeyCode::Enter).is_none());
    assert!(search(&harness).is_none());
    assert_eq!(harness.app.composer_text(), "draft");
}

fn vi_harness() -> Harness {
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let config = Arc::new(AppConfig {
        keybindings: "vi".to_string(),
        ..(*plain_config()).clone()
    });
    Harness::new(80, 24, config, footer)
}

#[test]
fn emacs_bindings_have_no_vi_mode() {
    let mut harness = Harness::standalone(80, 24);
    assert_eq!(harness.app.vi_mode, None);
    harness.type_text("text");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(harness.app.vi_mode, None);
    assert!(!harness.draw().contains(composer::NORMAL_TAG));
}

#[test]
fn vi_esc_enters_normal_mode_where_the_letters_move_delete_and_return_to_insert() {
    let mut harness = vi_harness();
    assert_eq!(harness.app.vi_mode, Some(ViMode::Insert));
    harness.type_text("one two");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(harness.app.vi_mode, Some(ViMode::Normal));
    assert!(harness.draw().contains(composer::NORMAL_TAG));
    harness.type_text("0x");
    assert_eq!(harness.app.composer_text(), "ne two");
    harness.type_text("$hx");
    assert_eq!(harness.app.composer_text(), "ne to");
    harness.type_text("0wx");
    assert_eq!(harness.app.composer_text(), "ne o");
    harness.type_text("$bx");
    assert_eq!(harness.app.composer_text(), "e o");
    harness.type_text("qz");
    assert_eq!(
        harness.app.composer_text(),
        "e o",
        "unbound letters are swallowed"
    );
    harness.type_text("dd");
    assert_eq!(harness.app.composer_text(), "");
    harness.type_text("i");
    assert_eq!(harness.app.vi_mode, Some(ViMode::Insert));
    harness.type_text("abc");
    assert_eq!(harness.app.composer_text(), "abc");
    assert!(!harness.draw().contains(composer::NORMAL_TAG));
    harness.press(KeyCode::Esc);
    harness.type_text("Ad");
    assert_eq!(harness.app.composer_text(), "abcd");
    harness.press(KeyCode::Esc);
    harness.type_text("0aX");
    assert_eq!(harness.app.composer_text(), "aXbcd");
    harness.press(KeyCode::Esc);
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("aXbcd".to_string(), Vec::new()))
    );
    assert_eq!(
        harness.app.vi_mode,
        Some(ViMode::Insert),
        "a sent line starts the next in insert"
    );
}

#[test]
fn a_lone_d_is_forgotten_by_the_next_key_and_j_k_move_between_lines() {
    let mut harness = vi_harness();
    harness.type_text("top");
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    harness.type_text("bottom");
    harness.press(KeyCode::Esc);
    harness.type_text("hdxd");
    assert_eq!(harness.app.composer_text(), "top\nbotto");
    harness.type_text("k0dd");
    assert_eq!(harness.app.composer_text(), "botto");
    harness.type_text("jdd");
    assert_eq!(harness.app.composer_text(), "");
}

#[test]
fn vi_esc_still_interrupts_a_turn_and_closes_a_popup_first() {
    let mut harness = vi_harness();
    harness.app.begin_turn("hello", false);
    harness.type_text("draft");
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    assert_eq!(harness.app.vi_mode, Some(ViMode::Insert));
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.app.set_composer_text(".in");
    harness.app.refresh_palette(None);
    assert!(palette(&harness).is_some());
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(palette(&harness).is_none());
    assert_eq!(harness.app.vi_mode, Some(ViMode::Insert));
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert_eq!(harness.app.vi_mode, Some(ViMode::Normal));
}

#[test]
fn ctrl_x_shows_the_todo_panel_beside_the_transcript_and_hides_it_again() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("plan it", false);
    harness
        .app
        .todo
        .set(todo_list("ship the panel", Vec::new()));
    harness.app.handle_msg(UiMsg::TodoUpdated(todo_list(
        "ship the panel",
        todo_items(),
    )));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("Working through it.".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    assert!(harness.app.handle_key(ctrl(KeyCode::Char('x'))).is_none());
    let frame = harness.draw();
    insta::assert_snapshot!("todo_panel_80x24", &frame);
    for text in [
        "Todo",
        "ship the panel",
        "[x] wire the panel",
        "[ ] snapshot it narrow",
        "Working through it.",
    ] {
        assert!(frame.contains(text), "{text:?} missing:\n{frame}");
    }
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    let frame = harness.draw();
    assert!(!frame.contains("Todo"), "{frame}");
    assert!(frame.contains("Working through it."), "{frame}");
}

#[test]
fn on_a_narrow_frame_the_todo_panel_takes_the_transcripts_place() {
    let mut harness = Harness::standalone(40, 20);
    harness.app.begin_turn("plan it", false);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", todo_items())));
    harness
        .app
        .handle_msg(UiMsg::AssistantText("Working through it.".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    let frame = harness.draw();
    insta::assert_snapshot!("todo_panel_40x20", &frame);
    assert!(frame.contains("[ ] snapshot it narrow"), "{frame}");
    assert!(!frame.contains("Working through it."), "{frame}");
}

#[test]
fn a_todo_update_carries_the_goal_to_the_panel() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("G", Vec::new())));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    let frame = harness.draw();
    assert!(frame.contains("│G "), "{frame}");
}

/// A todo list longer than its panel scrolls: Alt+PgDn pages it with the
/// borders counting what is out of view, the wheel over the panel moves
/// it a line and leaves the transcript where it was, and the wheel over
/// the transcript moves only the transcript. With the panel hidden,
/// Alt+PgUp pages the transcript as PgUp does.
#[test]
fn a_long_todo_list_scrolls_by_alt_page_keys_and_the_wheel_over_it() {
    use crate::config::todo::TodoItem;
    let wheel = |kind: MouseEventKind, column: u16| {
        TermInput::Mouse(MouseEvent {
            kind,
            column,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
    };
    let mut harness = Harness::standalone(80, 16);
    for n in 0..30 {
        harness.app.begin_turn(&format!("prompt {n}"), false);
        harness.app.end_turn(false, &TurnOutcome::default());
    }
    let items = (1..=30)
        .map(|id| TodoItem {
            id,
            desc: format!("step {id}"),
            ..Default::default()
        })
        .collect();
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", items)));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    let frame = harness.draw();
    assert!(frame.contains("[ ] step 1 "), "{frame}");
    assert!(frame.contains("below)"), "{frame}");
    assert!(!frame.contains("above)"), "{frame}");

    harness.app.handle_key(alt(KeyCode::PageDown));
    let frame = harness.draw();
    assert!(!frame.contains("[ ] step 1 "), "{frame}");
    assert!(frame.contains("above)"), "{frame}");
    assert!(
        !harness.app.transcript.scrolled(),
        "Alt+PgDn moved the transcript"
    );

    harness
        .app
        .handle_input(wheel(MouseEventKind::ScrollUp, 70));
    harness
        .app
        .handle_input(wheel(MouseEventKind::ScrollUp, 70));
    harness.app.handle_key(alt(KeyCode::PageUp));
    let frame = harness.draw();
    assert!(frame.contains("[ ] step 1 "), "{frame}");
    assert!(
        !harness.app.transcript.scrolled(),
        "the wheel over the panel moved the transcript"
    );

    harness.app.handle_input(wheel(MouseEventKind::ScrollUp, 5));
    harness.draw();
    assert!(
        harness.app.transcript.scrolled(),
        "the wheel over the transcript did nothing"
    );
    assert!(
        harness.draw().contains("[ ] step 1 "),
        "the panel moved with the transcript"
    );

    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    harness.draw();
    harness.app.handle_key(alt(KeyCode::PageUp));
    harness.draw();
    assert!(
        harness.app.transcript.scrolled(),
        "Alt+PgUp with the panel hidden"
    );
}

fn numbered_todos(count: usize) -> Vec<crate::config::todo::TodoItem> {
    (1..=count)
        .map(|id| crate::config::todo::TodoItem {
            id,
            desc: format!("step {id}"),
            ..Default::default()
        })
        .collect()
}

fn mouse_at(kind: MouseEventKind, column: u16, row: u16) -> TermInput {
    TermInput::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

/// The wheel over the todo panel scrolls the panel, with a question up
/// as well as over the composer, and the wheel over the transcript
/// beside it leaves the panel where it was.
#[test]
fn the_wheel_over_the_todo_panel_scrolls_it_under_a_question_too() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", numbered_todos(30))));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    harness.draw();
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 70, 3));
    assert!(harness.draw().contains("(+1 above)"));
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 5, 3));
    assert!(
        harness.draw().contains("(+1 above)"),
        "the wheel over the transcript moved the panel"
    );

    let (reply, _answers) = mpsc::channel();
    harness.app.enqueue_prompt(confirm_request(None), reply);
    harness.draw();
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 70, 3));
    let frame = harness.draw();
    assert!(frame.contains("(+2 above)"), "{frame}");
    assert!(harness.app.overlay.is_none());
}

/// Alt+X opens the todo pop-up over the main screen without touching the
/// panel, an update shows while it is open, and Esc, q, Alt+Q, Ctrl+C and
/// Alt+X each go back to the main screen with the draft as it was and the
/// composer taking the next key.
#[test]
fn alt_x_opens_the_todo_popup_and_its_close_keys_go_back() {
    let close_keys = [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        alt(KeyCode::Char('q')),
        ctrl(KeyCode::Char('c')),
        alt(KeyCode::Char('x')),
    ];
    for close in close_keys {
        let mut harness = Harness::standalone(80, 24);
        harness.app.todo.set(todo_list("ship it", todo_items()));
        harness.type_text("half a prompt");
        harness.app.handle_key(alt(KeyCode::Char('x')));
        let frame = harness.draw();
        assert!(
            matches!(harness.app.overlay, Some(Overlay::Todo(_))),
            "{close:?}"
        );
        assert!(frame.contains("j/k move  h/l fold"), "{frame}");
        assert!(frame.contains("[x] wire the panel"), "{frame}");
        assert!(!harness.app.todo.visible(), "the pop-up showed the panel");

        harness
            .app
            .handle_msg(UiMsg::TodoUpdated(todo_list("ship it", numbered_todos(2))));
        let frame = harness.draw();
        assert!(frame.contains("[ ] step 2"), "{frame}");

        harness.app.handle_key(close);
        let frame = harness.draw();
        assert!(harness.app.overlay.is_none(), "{close:?}");
        assert!(harness.app.overlay_stack.is_empty(), "{close:?}");
        assert!(!frame.contains("j/k move  h/l fold"), "{close:?}: {frame}");
        assert_eq!(harness.app.composer_text(), "half a prompt", "{close:?}");
        assert!(!harness.app.todo.visible(), "{close:?}");
        harness.type_text("q");
        assert_eq!(harness.app.composer_text(), "half a promptq", "{close:?}");
    }
}

/// A click on the todo panel's title opens the pop-up, a click inside
/// the panel does not, and closing it leaves the panel shown.
#[test]
fn a_click_on_the_todo_panels_title_opens_the_popup() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.todo.set(todo_list("ship it", todo_items()));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    harness.draw();
    let click = |row| mouse_at(MouseEventKind::Down(MouseButton::Left), 60, row);
    harness.app.handle_input(click(1));
    assert!(harness.app.overlay.is_none(), "a click under the title");
    harness.app.handle_input(click(0));
    assert!(matches!(harness.app.overlay, Some(Overlay::Todo(_))));
    assert!(harness.draw().contains("j/k move  h/l fold"));
    harness.press(KeyCode::Esc);
    assert!(harness.app.overlay.is_none());
    assert!(harness.app.todo.visible());
}

/// An item wider than the pop-up wraps under its text rather than being
/// cut: every word of it shows, its last one too.
#[test]
fn a_long_todo_item_wraps_whole_in_the_popup() {
    use crate::config::todo::TodoItem;
    let words: Vec<String> = (1..=40).map(|n| format!("word{n:02}")).collect();
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::TodoUpdated(todo_list(
        "",
        vec![TodoItem {
            id: 1,
            desc: words.join(" "),
            ..Default::default()
        }],
    )));
    harness.app.handle_key(alt(KeyCode::Char('x')));
    let frame = harness.draw();
    for word in &words {
        assert!(frame.contains(word.as_str()), "{word} missing:\n{frame}");
    }
    assert!(frame.contains("[ ] word01"), "{frame}");
}

/// j and k move the highlight, scrolling only to keep it in view; PgDn,
/// Home and End and the wheel scroll the pop-up's list.
#[test]
fn the_todo_popup_scrolls_by_keys_and_the_wheel() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", numbered_todos(40))));
    harness.app.handle_key(alt(KeyCode::Char('x')));
    let first = "[ ] step 1 ";
    let last = "[ ] step 40";
    let frame = harness.draw();
    assert!(frame.contains(first) && !frame.contains(last), "{frame}");
    assert!(frame.contains("/40"), "{frame}");
    harness.press(KeyCode::Char('j'));
    assert!(harness.draw().contains(first), "j scrolled the list");
    for _ in 0..30 {
        harness.press(KeyCode::Char('j'));
    }
    assert!(!harness.draw().contains(first));
    for _ in 0..31 {
        harness.press(KeyCode::Char('k'));
    }
    assert!(harness.draw().contains(first));
    harness.press(KeyCode::PageDown);
    assert!(!harness.draw().contains(first));
    harness.press(KeyCode::End);
    assert!(harness.draw().contains(last));
    harness.press(KeyCode::Home);
    assert!(harness.draw().contains(first));
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 40, 10));
    let frame = harness.draw();
    assert!(
        !frame.contains(first) && frame.contains("[ ] step 2 "),
        "{frame}"
    );
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollUp, 40, 10));
    assert!(harness.draw().contains(first));
}

/// The todo pop-up over the main screen: the goal, a done item, an open
/// one wrapped under its text and a short one, inside a margin of the
/// transcript with the composer under it.
#[test]
fn the_todo_popup_snapshots() {
    use crate::config::todo::TodoItem;
    for (width, height, name) in [(80, 24, "todo_popup_80x24"), (40, 20, "todo_popup_40x20")] {
        let mut harness = Harness::standalone(width, height);
        exchange(&mut harness);
        harness.app.todo.set(todo_list(
            "ship the todo pop-up",
            vec![
                TodoItem {
                    id: 1,
                    desc: "wire the panel".to_string(),
                    done: true,
                    ..Default::default()
                },
                TodoItem {
                    id: 2,
                    desc: "snapshot the pop-up at two sizes, so the long item shows how \
                           it wraps under its own text"
                        .to_string(),
                    ..Default::default()
                },
                TodoItem {
                    id: 3,
                    desc: "ship it".to_string(),
                    ..Default::default()
                },
            ],
        ));
        harness.type_text("half a prompt");
        harness.app.handle_key(alt(KeyCode::Char('x')));
        let frame = harness.draw();
        insta::assert_snapshot!(name, &frame);
        assert!(frame.contains("half a prompt"), "{frame}");
        assert!(frame.contains("own text"), "{frame}");
    }
}

#[test]
fn the_welcome_greets_an_empty_transcript_until_the_first_turn() {
    let mut harness = Harness::standalone(80, 24);
    let frame = harness.draw();
    assert_welcome_snapshot("welcome_80x24", &frame);
    assert!(frame.contains(WELCOME_VERSION), "{frame}");
    assert!(frame.contains(BIG_MARK_ROW), "{frame}");
    harness.type_text("hello there");
    let frame = harness.draw();
    assert!(
        frame.contains(BIG_MARK_ROW),
        "typing removed the welcome:\n{frame}"
    );
    harness.app.begin_turn("hi", false);
    let frame = harness.draw();
    assert!(!frame.contains(BIG_MARK_ROW), "{frame}");
    harness
        .app
        .handle_msg(UiMsg::AssistantText("hello".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    let frame = harness.draw();
    assert!(!frame.contains(WELCOME_VERSION), "{frame}");
    assert!(
        !harness
            .app
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell, Cell::Welcome { .. }))
    );

    let mut narrow = Harness::standalone(40, 20);
    let frame = narrow.draw();
    assert_welcome_snapshot("welcome_40x20", &frame);
    assert!(frame.contains(SMALL_MARK_ROW), "{frame}");
    assert!(frame.contains(WELCOME_VERSION), "{frame}");
}

/// The welcome's version line, as `assert_welcome_snapshot` leaves it.
const WELCOME_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// A row of the wide wordmark, and one of the small one.
const BIG_MARK_ROW: &str = "██║     ██║   ██║ ╚████╔╝ ██║   ██║   ██║   █████╗";
const SMALL_MARK_ROW: &str = r"/ _/ _ \ || / _ \  _/ -_)";

/// The wide wordmark shows where it fits, the small one where only it
/// does, and the version alone on a frame too short for either.
#[test]
fn the_welcome_wordmark_shows_only_where_it_fits() {
    for (name, width, height, big, small) in [
        ("welcome_120x40", 120, 40, true, false),
        ("welcome_60x24", 60, 24, true, false),
        ("welcome_53x24", 53, 24, false, true),
        ("welcome_80x12", 80, 12, false, false),
    ] {
        let frame = Harness::standalone(width, height).draw();
        assert_welcome_snapshot(name, &frame);
        assert_eq!(frame.contains(BIG_MARK_ROW), big, "{frame}");
        assert_eq!(frame.contains(SMALL_MARK_ROW), small, "{frame}");
        assert!(frame.contains(WELCOME_VERSION), "{frame}");
    }
}

/// Settled, the wordmark runs from the running thread colour at its left
/// to the failed one at its right.
#[test]
fn the_settled_wordmark_carries_the_accent_gradient() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    let frame = harness.draw();
    let row = big_wordmark_row_at(&harness).unwrap_or_else(|| panic!("no wordmark in\n{frame}"));
    let columns = wordmark_columns(80, cells::BIG_WORDMARK_WIDTH);
    let (left, right) = (columns.start, columns.end - 1);
    let buffer = harness.terminal.backend().buffer();
    let accent = harness.app.theme.accent;
    let markdown = harness.app.renderer.markdown_render();
    let end = |column: usize| {
        accent
            .style_at(column, cells::BIG_WORDMARK_WIDTH, markdown)
            .fg
            .unwrap()
    };
    assert_eq!(buffer[(left, row)].fg, end(0), "{frame}");
    assert_eq!(
        buffer[(right, row)].fg,
        end(cells::BIG_WORDMARK_WIDTH - 1),
        "{frame}"
    );
    assert_ne!(buffer[(left, row)].fg, buffer[(right, row)].fg);
    assert!(buffer[(left, row)].modifier.contains(Modifier::BOLD));
}

/// Under `NO_COLOR` the wordmark has no colour and the version is dim.
#[test]
fn the_welcome_has_no_colour_under_no_color() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(true);
    harness.app.start_welcome_sweep();
    let frame = harness.draw();
    assert_welcome_snapshot("welcome_no_color_80x24", &frame);
    let buffer = harness.terminal.backend().buffer();
    let row = big_wordmark_row_at(&harness).unwrap_or_else(|| panic!("no wordmark in\n{frame}"));
    let art: Vec<_> = wordmark_columns(80, cells::BIG_WORDMARK_WIDTH)
        .map(|x| &buffer[(x, row)])
        .filter(|cell| cell.symbol() != " ")
        .collect();
    assert!(!art.is_empty(), "{frame}");
    for cell in art {
        assert_eq!(cell.fg, Color::Reset, "{frame}");
        assert!(!cell.modifier.contains(Modifier::DIM), "{frame}");
    }
    let version_row = (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains(WELCOME_VERSION)
        })
        .unwrap_or_else(|| panic!("no version in\n{frame}"));
    let v = (0..buffer.area.width)
        .find(|&x| buffer[(x, version_row)].symbol() == "v")
        .unwrap();
    assert_eq!(buffer[(v, version_row)].fg, Color::Reset);
    assert!(buffer[(v, version_row)].modifier.contains(Modifier::DIM));
}

/// The columns a centred wordmark `mark_width` wide takes on a frame
/// `width` wide.
fn wordmark_columns(width: u16, mark_width: usize) -> std::ops::Range<u16> {
    let mark = u16::try_from(mark_width).unwrap();
    let left = (width - mark) / 2;
    left..left + mark
}

/// The screen row of the wide wordmark's fifth row, the only one that
/// starts with a corner and a block.
fn big_wordmark_row_at(harness: &Harness) -> Option<u16> {
    let buffer = harness.terminal.backend().buffer();
    let left = wordmark_columns(buffer.area.width, cells::BIG_WORDMARK_WIDTH).start;
    (0..buffer.area.height).find(|&y| {
        buffer[(left, y)].symbol() == "\u{255a}" && buffer[(left + 1, y)].symbol() == "\u{2588}"
    })
}

/// Typing a command opens the completion list over the composer and
/// narrows it; the greeting stays where it was, the list covering its
/// bottom rows on a short frame rather than pushing it up, and it is
/// whole again once the list closes.
#[test]
fn the_wordmark_holds_still_while_the_completion_list_comes_and_goes() {
    for (width, height) in [(80, 40), (80, 24)] {
        let mut harness = Harness::standalone(width, height);
        harness.press(KeyCode::Char('x'));
        harness.press(KeyCode::Backspace);
        let idle = harness.draw();
        let mark_row = big_wordmark_row_at(&harness).expect("the wide wordmark");
        let rows: Vec<String> = (0..height).map(|y| row_text(&harness, y)).collect();
        let check = |harness: &Harness, step: &str| {
            let frame = harness.terminal.backend().to_string();
            let transcript_rows = full_rules(harness)[0];
            for y in 0..transcript_rows {
                assert_eq!(
                    row_text(harness, y),
                    rows[usize::from(y)],
                    "{width}x{height} {step}: row {y} moved\nbefore:\n{idle}\nafter:\n{frame}"
                );
            }
        };
        for (step, keys) in [(".", "."), (".in", "in")] {
            harness.type_text(keys);
            let frame = harness.draw();
            assert!(
                palette(&harness).is_some(),
                "{step}: no completion list\n{frame}"
            );
            check(&harness, step);
        }
        for _ in 0..3 {
            harness.press(KeyCode::Backspace);
        }
        harness.draw();
        check(&harness, "closed");
        assert_eq!(big_wordmark_row_at(&harness), Some(mark_row));
    }
}

/// The startup animation builds the wordmark in from the left, then a
/// bright band crosses it. It counts from the first frame drawn, settles
/// on its own, at once on the first key, keeps going through a resize or
/// an ignored event, asks for no more frames once settled, and never
/// starts under `NO_COLOR`.
#[test]
fn the_welcome_sweep_animates_then_settles() {
    let wordmark_row = |harness: &Harness, y: u16| -> Vec<(String, Color, Modifier)> {
        let buffer = harness.terminal.backend().buffer();
        wordmark_columns(buffer.area.width, cells::BIG_WORDMARK_WIDTH)
            .map(|x| {
                let cell = &buffer[(x, y)];
                (cell.symbol().to_string(), cell.fg, cell.modifier)
            })
            .collect()
    };
    let row_of_mark = |harness: &Harness| big_wordmark_row_at(harness).expect("no wordmark");
    let is_settled = |cells: &[(String, Color, Modifier)]| {
        cells.iter().all(|(symbol, fg, modifier)| {
            *fg != theme::SWEEP_HIGHLIGHT && (symbol == " " || modifier.contains(Modifier::BOLD))
        })
    };
    let settled_frames = |harness: &mut Harness| {
        harness.app.frame_drawn();
        harness.app.frames.due_at().is_none()
    };
    let last = cells::BIG_WORDMARK_WIDTH - 1;

    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.start_welcome_sweep();
    // Time before the first frame (entering the screen) does not count.
    harness.clock.advance(WELCOME_SWEEP_INTERVAL * 100);
    harness.draw();
    let y = row_of_mark(&harness);
    let cells = wordmark_row(&harness, y);
    assert!(
        cells[0].0 != " " && cells[last].0 == " ",
        "the sweep was used up before the first frame"
    );
    harness.app.handle_input(TermInput::Resize);
    harness.app.handle_input(TermInput::Ignored);
    harness
        .clock
        .advance(WELCOME_SWEEP_INTERVAL * (cells::BUILD_STEPS + 20) as u32);
    let mid = harness.draw();
    let cells = wordmark_row(&harness, y);
    assert_ne!(cells[last].0, " ", "the build-in did not finish:\n{mid}");
    assert!(
        cells[..20]
            .iter()
            .any(|(_, fg, _)| *fg == theme::SWEEP_HIGHLIGHT),
        "no bright band mid-sweep:\n{mid}"
    );
    assert!(
        cells[20..]
            .iter()
            .all(|(_, fg, _)| *fg != theme::SWEEP_HIGHLIGHT),
        "the band ran ahead mid-sweep:\n{mid}"
    );
    harness.app.frame_drawn();
    assert!(
        harness.app.frames.due_at().is_some(),
        "no next frame asked for mid-sweep"
    );
    harness
        .clock
        .advance(WELCOME_SWEEP_INTERVAL * cells::WELCOME_STEPS as u32);
    let settled = harness.draw();
    assert!(
        is_settled(&wordmark_row(&harness, y)),
        "the sweep did not settle:\n{settled}"
    );
    assert!(
        settled_frames(&mut harness),
        "frames are still asked for once settled"
    );
    harness.clock.advance(WELCOME_SWEEP_INTERVAL * 10);
    harness.draw();
    assert!(
        settled_frames(&mut harness),
        "a later frame asked for another after the sweep settled"
    );

    let mut keyed = Harness::standalone(80, 24);
    keyed.app.set_no_color(false);
    keyed.app.start_welcome_sweep();
    keyed.draw();
    keyed.clock.advance(WELCOME_SWEEP_INTERVAL * 2);
    keyed.press(KeyCode::Char('h'));
    keyed.draw();
    assert!(
        is_settled(&wordmark_row(&keyed, row_of_mark(&keyed))),
        "a key did not settle the sweep"
    );
    assert!(
        settled_frames(&mut keyed),
        "frames are still asked for after a key"
    );

    let mut plain = Harness::standalone(80, 24);
    plain.app.set_no_color(true);
    plain.app.start_welcome_sweep();
    plain.draw();
    let cells = wordmark_row(&plain, row_of_mark(&plain));
    assert!(
        cells.iter().all(|(_, fg, _)| *fg == Color::Reset),
        "the sweep ran under NO_COLOR"
    );
    assert!(is_settled(&cells), "the sweep ran under NO_COLOR");
}

#[test]
fn esc_on_a_focused_row_interrupts_the_running_turn_and_drops_the_focus() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.handle_key(ctrl(KeyCode::Up));
    assert!(harness.app.transcript.focused());
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    assert!(!harness.app.transcript.focused());
}

/// A submitted line is a new context: the focus goes when the line
/// leaves the composer and again when its turn begins, so the Esc
/// that follows reaches the turn.
#[test]
fn a_submitted_line_drops_the_focus_so_esc_interrupts_its_turn() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.app.handle_key(ctrl(KeyCode::Up));
    assert!(harness.app.transcript.focused());
    harness.type_text("next question");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("next question".to_string(), Vec::new()))
    );
    assert!(!harness.app.transcript.focused());

    harness.app.handle_key(ctrl(KeyCode::Up));
    assert!(harness.app.transcript.focused());
    harness.app.begin_turn("next question", false);
    assert!(!harness.app.transcript.focused());
    assert_eq!(harness.press(KeyCode::Esc), Some(Command::Interrupt));
    assert!(!harness.app.transcript.focused());
}

#[test]
fn enter_with_a_focused_row_and_a_draft_still_submits() {
    let mut harness = Harness::standalone(80, 24);
    running_fs_read(&mut harness);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.app.handle_key(ctrl(KeyCode::Up));
    harness.type_text("next question");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("next question".to_string(), Vec::new()))
    );
    assert!(matches!(
        &harness.app.transcript.cells()[1],
        Cell::Tool {
            expanded: false,
            ..
        }
    ));
}

/// With a modal up the strip's interrupt hint would contradict the
/// modal's own `Esc = cancel`. The hint also names what Enter answers,
/// which follows the request's default; a tool's confirm without one
/// answers no.
#[test]
fn the_interrupt_hint_yields_to_an_open_modal() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("ask", false);
    assert!(harness.draw().contains("Esc to interrupt"));
    let _asker = ask_on_a_thread(&mut harness, confirm_request(None));
    let rendered = harness.draw();
    assert!(!rendered.contains("Esc to interrupt"), "{rendered}");
    assert!(
        rendered.contains("y = yes  n = no  Enter = yes  Esc = cancel"),
        "{rendered}"
    );
    harness.clock.advance(debug_timing::hotkey_idle());
    harness.press(KeyCode::Esc);
    let _asker = ask_on_a_thread(&mut harness, confirm_request(Some("fs_write")));
    assert!(
        harness
            .draw()
            .contains("y = yes  n = no  a = yes for this session  Enter = no  Esc = cancel")
    );
    harness.press(KeyCode::Esc);
    let no_by_default = PromptRequest {
        default: Some(serde_json::json!(false)),
        ..confirm_request(None)
    };
    let _asker = ask_on_a_thread(&mut harness, no_by_default);
    let rendered = harness.draw();
    assert!(rendered.contains("Enter = no"), "{rendered}");
    harness.press(KeyCode::Esc);
}

#[test]
fn the_rule_gives_its_row_to_a_confirm_on_a_five_row_frame() {
    let rule = ratatui::symbols::line::HORIZONTAL;
    let mut harness = Harness::standalone(40, 5);
    harness.app.begin_turn("ask", false);
    let _asker = ask_on_a_thread(&mut harness, confirm_request(Some("fs_write")));
    let rendered = harness.draw();
    assert!(rendered.contains("Proceed? tui-x7x"), "{rendered}");
    assert!(rendered.contains("y = yes"), "{rendered}");
    assert!(
        (0..5).all(|y| row_text(&harness, y) != rule.repeat(40)),
        "{rendered}"
    );
    harness.press(KeyCode::Esc);

    let mut harness = Harness::standalone(80, 24);
    let rendered = harness.draw();
    let status_row = screen_row(&harness, &fitted(IDLE_STATUS_WITH_HELP, 80));
    assert_eq!(
        row_text(&harness, status_row - 1),
        rule.repeat(80),
        "{rendered}"
    );
}

/// The text from `signature` to the first column-zero closing brace,
/// with CRLF line ends (a Windows checkout) read as LF.
fn fn_body(source: &str, signature: &str) -> String {
    let source = source.replace("\r\n", "\n");
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("{signature} not found"));
    let body = &source[start..];
    body[..body.find("\n}\n").unwrap()].to_string()
}

/// Every `.rs` file under `dir`, sorted.
fn rust_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, &mut files);
    files.sort();
    files
}

/// Each binding names one path `clippy.toml` bans, under an
/// expectation of the lint: drop the path from the list and the
/// expectation goes unfulfilled, which fails clippy. The two
/// `wait_for_status` fns are private to `utils::command`, so their
/// canary lives in that module's tests. Nothing here is called.
#[test]
fn every_terminal_reader_stays_banned() {
    #[expect(clippy::disallowed_methods, reason = "canary: crossterm::event::read")]
    let _read = crossterm::event::read;
    #[expect(clippy::disallowed_methods, reason = "canary: crossterm::event::poll")]
    let _poll = crossterm::event::poll;
    #[expect(clippy::disallowed_methods, reason = "canary: inquire::Confirm::new")]
    let _confirm = inquire::Confirm::new;
    #[expect(clippy::disallowed_methods, reason = "canary: inquire::Select::new")]
    let _select = inquire::Select::<&str>::new;
    #[expect(
        clippy::disallowed_methods,
        reason = "canary: inquire::MultiSelect::new"
    )]
    let _multi_select = inquire::MultiSelect::<&str>::new;
    #[expect(clippy::disallowed_methods, reason = "canary: inquire::Text::new")]
    let _text = inquire::Text::new;
    #[expect(clippy::disallowed_methods, reason = "canary: inquire::Password::new")]
    let _password = inquire::Password::new;
    #[expect(clippy::disallowed_methods, reason = "canary: read_single_key")]
    let _read_single_key = crate::utils::read_single_key;
    #[expect(clippy::disallowed_methods, reason = "canary: edit_file")]
    let _edit_file = crate::utils::edit_file;
    #[expect(clippy::disallowed_methods, reason = "canary: run_command")]
    let _run_command = crate::utils::run_command::<&str>;
    #[expect(clippy::disallowed_methods, reason = "canary: InquirePrompter::new")]
    let _inquire_prompter = crate::prompt::InquirePrompter::new;
}

/// The stdin readers outside this module stand down while the UI owns
/// the terminal: no spinner polls the keyboard, no stale-input drain
/// toggles raw mode under the event stream, and no cursor query waits
/// for a reply the event stream would take. The inquire prompter's
/// drain runs before every widget, tool approvals included, so keys
/// typed ahead of a tool approval never answer it.
#[test]
fn every_other_stdin_reader_checks_the_tui_flag() {
    let spinner = include_str!("../../utils/spinner.rs");
    assert!(fn_body(spinner, "\nasync fn run_with_spinner_rx<").contains("crate::tui::active()"));
    let utils = include_str!("../../utils/mod.rs");
    assert!(fn_body(utils, "pub fn drain_stale_tty_input").contains("stale_drain_stands_down("));
    let stands_down = fn_body(utils, "fn stale_drain_stands_down");
    assert!(
        stands_down.contains("crate::tui::active()"),
        "{stands_down}"
    );
    assert!(
        stands_down.contains("line_editor_reading()"),
        "{stands_down}"
    );
    let cursor_sync = include_str!("../../utils/cursor_sync.rs");
    assert!(fn_body(cursor_sync, "fn resync_stdout").contains("crate::tui::active()"));
    let prompt = include_str!("../../prompt/mod.rs");
    let prompter = fn_body(prompt, "impl Prompter for InquirePrompter");
    assert!(prompter.contains("drain_stale_tty_input()"));
    assert!(!prompter.contains("req.tool.is_some()"), "{prompter}");
}

/// A document loader that writes to its output file still runs under
/// the TUI, with stdin at EOF instead of the raw tty: the `-` here
/// reads stdin and adds nothing.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn a_file_writing_loader_still_runs_under_the_tui() {
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let source = crate::utils::temp_file("-loader-source-", ".txt");
    std::fs::write(&source, "loaded under the tui x7x\n").unwrap();
    let loaded = crate::utils::run_loader_command(
        source.to_str().unwrap(),
        "txt",
        "sh -c \"cat $1 - > $2\"",
    )
    .await;
    let _ = std::fs::remove_file(&source);
    assert_eq!(loaded.unwrap(), "loaded under the tui x7x\n");
}

/// A task id in the source names the owner of a debt marker and
/// nothing else: every line carrying one is a lint suppression, a
/// `todo!`, an ignored test, or an entry of the allowlist below.
/// An id quoted as data (inside a string literal or a backtick code
/// span, the way the planning-debris lint and its fixtures spell
/// theirs) is a needle, not a reference. The needles here are spelled
/// in halves so this test's source does not match itself.
#[test]
fn task_ids_mark_only_owned_debt() {
    fn quoted(line: &str, at: usize) -> bool {
        let before = &line[..at];
        let quotes = before
            .match_indices('"')
            .filter(|(i, _)| !before[..*i].ends_with('\\'))
            .count();
        quotes % 2 == 1 || before.matches('`').count() % 2 == 1
    }
    let id_prefix = concat!("TA", "SK-");
    // Split so a grep for suppression attributes does not match this list.
    let debt_markers = [
        concat!("#[", "allow("),
        concat!("#![", "allow("),
        concat!("#[", "expect("),
        concat!("#![", "expect("),
        "cfg_attr(",
        "todo!",
        "unimplemented!",
        concat!("#[", "ignore"),
    ];
    // Each entry is a refusal or a parked test whose line carries the
    // id of the work that removes it.
    let allowlisted: &[(&str, &str)] = &[];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut offenders = Vec::new();
    for dir in ["src", "tests"] {
        for path in rust_files(&root.join(dir)) {
            let file = path.strip_prefix(root).unwrap().display().to_string();
            let text = std::fs::read_to_string(&path).unwrap();
            for (index, line) in text.lines().enumerate() {
                let bare: Vec<usize> = line
                    .match_indices(id_prefix)
                    .map(|(at, _)| at)
                    .filter(|at| !quoted(line, *at))
                    .collect();
                if bare.is_empty() {
                    continue;
                }
                let owned = debt_markers.iter().any(|marker| line.contains(marker));
                let listed = allowlisted
                    .iter()
                    .any(|(f, needle)| *f == file && line.contains(needle));
                if !owned && !listed {
                    offenders.push(format!("{file}:{}: {}", index + 1, line.trim()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "task ids outside a debt marker:\n{}",
        offenders.join("\n")
    );
}

fn press_ctrl(harness: &mut Harness, c: char) {
    harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
}

/// The pager reads the whole output a tool printed, where its row in
/// the transcript keeps the newest lines only; `q` gives the
/// transcript back as it was.
#[test]
fn ctrl_t_shows_a_tools_whole_output_and_q_closes_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("count", false);
    narrate(
        &mut harness,
        "call-1",
        "Call execute_command {\"command\":\"seq 30\"}",
    );
    start_tool(&mut harness, "call-1", "execute_command", None);
    let output: String = (1..=30).map(|n| format!("count {n:02}\n")).collect();
    tool_output(&mut harness, "call-1", &output);
    finish_tool(&mut harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
    let Some(Cell::Tool { tail, .. }) = harness.app.transcript.cells().get(1) else {
        panic!("the tool row is gone");
    };
    assert_eq!(tail.lines.first().map(String::as_str), Some("count 11"));
    let before = harness.draw();

    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    let frame = harness.draw();
    insta::assert_snapshot!("pager_over_a_turn_80x24", &frame);
    assert!(frame.contains("count 01"), "{frame}");
    assert!(frame.contains("Thread: root thread"), "{frame}");
    harness.press(KeyCode::Char('q'));
    assert!(harness.app.pager().is_none());
    assert_eq!(harness.draw(), before);
}

/// The style of the first screen cell of `needle`.
fn style_of(harness: &Harness, needle: &str) -> Style {
    let buffer = harness.terminal.backend().buffer();
    for y in 0..buffer.area.height {
        let mut text = String::new();
        let mut starts = Vec::new();
        for x in 0..buffer.area.width {
            starts.push(text.len());
            text.push_str(buffer[(x, y)].symbol());
        }
        if let Some(at) = text.find(needle)
            && let Some(x) = starts.iter().position(|start| *start == at)
        {
            return buffer[(u16::try_from(x).unwrap(), y)].style();
        }
    }
    panic!("{needle:?} is not on screen:\n{buffer:?}");
}

/// Hands `ctx` a config that differs from the one it has only in
/// whether replies are shown as raw markdown.
fn swap_raw_markdown(ctx: &mut RequestContext, raw_markdown: bool) {
    let mut state = (*ctx.app).clone();
    state.config = Arc::new(AppConfig {
        raw_markdown,
        ..(*ctx.app.config).clone()
    });
    ctx.app = Arc::new(state);
}

/// A new config brings a new renderer, and every view restyles what
/// it already laid out: the transcript, the pager's root thread and
/// a child's thread open in the pager. The swap is to raw markdown,
/// which changes the text itself: a highlight swap shows only as
/// colour, and a `NO_COLOR` in the environment turns crossterm's
/// colour off for the whole test process.
#[test]
#[serial]
fn a_new_renderer_restyles_the_transcript_and_the_pager() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-renderer-swap");
        let root = ChildSessionRoot::Proc { pid: 1, start: 15 };
        write_child(&root, "reviewer-c5s", &child_yaml("'**bold c5s**'"));
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(root));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        harness
            .app
            .transcript
            .push(Cell::assistant("**bold t5s**".to_string(), true));

        harness.draw();
        let plain_transcript = style_of(&harness, "bold t5s");
        press_ctrl(&mut harness, 't');
        harness.draw();
        let plain_root = style_of(&harness, "bold t5s");
        harness.press(KeyCode::Char('q'));
        harness
            .app
            .open_child("reviewer-c5s".to_string(), "reviewer".to_string());
        run_control_requests(&mut harness).await;
        let rendered = harness.draw();
        assert!(!rendered.contains("**bold c5s**"), "{rendered}");

        swap_raw_markdown(&mut ctx, true);
        harness.app.sync_from_ctx(&mut ctx);
        let rendered = harness.draw();
        assert!(rendered.contains("**bold c5s**"), "{rendered}");
        harness.press(KeyCode::Char('q'));
        let rendered = harness.draw();
        assert!(rendered.contains("**bold t5s**"), "{rendered}");
        press_ctrl(&mut harness, 't');
        let rendered = harness.draw();
        assert!(rendered.contains("**bold t5s**"), "{rendered}");

        swap_raw_markdown(&mut ctx, false);
        harness.app.sync_from_ctx(&mut ctx);
        let rendered = harness.draw();
        assert!(!rendered.contains("**bold t5s**"), "{rendered}");
        assert_eq!(style_of(&harness, "bold t5s"), plain_root);
        harness.press(KeyCode::Char('q'));
        harness.draw();
        assert_eq!(style_of(&harness, "bold t5s"), plain_transcript);
    });
}

fn counted_turn(harness: &mut Harness, lines: usize) {
    harness.app.begin_turn("count", false);
    narrate(
        harness,
        "call-1",
        "Call execute_command {\"command\":\"seq\"}",
    );
    start_tool(harness, "call-1", "execute_command", None);
    let output: String = (1..=lines).map(|n| format!("count {n:02}\n")).collect();
    tool_output(harness, "call-1", &output);
    finish_tool(harness, "call-1", true, None);
    harness.app.end_turn(false, &TurnOutcome::default());
}

/// Enter closes the find field on the first match and keeps the text,
/// so `n` and `N` step through the matches from the key legend.
#[test]
fn enter_in_the_pagers_find_field_leaves_n_and_shift_n_stepping() {
    let mut harness = Harness::standalone(80, 24);
    counted_turn(&mut harness, 30);
    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    harness.press(KeyCode::Char('/'));
    for c in "count 0".chars() {
        harness.press(KeyCode::Char(c));
    }
    harness.press(KeyCode::Enter);
    let top_line = |frame: &str| frame.lines().nth(1).unwrap_or_default().to_string();
    let frame = harness.draw();
    assert!(top_line(&frame).contains("count 01"), "{frame}");
    assert!(
        frame.lines().last().unwrap_or_default().contains("/ find"),
        "the key legend is not back: {frame}"
    );
    harness.press(KeyCode::Char('n'));
    let frame = harness.draw();
    assert!(top_line(&frame).contains("count 02"), "{frame}");
    harness.press(KeyCode::Char('N'));
    let frame = harness.draw();
    assert!(top_line(&frame).contains("count 01"), "{frame}");
}

/// Under the pager the wheel scrolls the pager, a click does nothing
/// and a paste reaches the find field only; the composer and the
/// transcript under it are left as they were.
#[test]
fn the_pager_keeps_the_mouse_and_pastes_from_what_it_covers() {
    let mut harness = Harness::standalone(80, 24);
    counted_turn(&mut harness, 60);
    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    let top = harness.draw();
    let mouse = |kind: MouseEventKind| {
        TermInput::Mouse(MouseEvent {
            kind,
            column: 4,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
    };
    harness.app.handle_input(mouse(MouseEventKind::ScrollDown));
    let scrolled = harness.draw();
    assert_ne!(scrolled, top, "the wheel did not move the pager");
    harness
        .app
        .handle_input(mouse(MouseEventKind::Down(MouseButton::Left)));
    assert!(!harness.app.transcript.focused());
    assert_eq!(harness.draw(), scrolled);

    harness
        .app
        .handle_input(TermInput::Paste("dropped-p5x".to_string()));
    harness.press(KeyCode::Char('/'));
    harness
        .app
        .handle_input(TermInput::Paste("count\n59".to_string()));
    let frame = harness.draw();
    assert!(
        frame
            .lines()
            .last()
            .unwrap_or_default()
            .contains("/count 59"),
        "{frame}"
    );
    assert!(!frame.contains("dropped-p5x"), "{frame}");
    assert_eq!(harness.app.composer.text(), "");
}

/// Output of a call no row is waiting for (a background job still
/// writing after its turn) keeps a tail in its cell, and the pager
/// shows all of it.
#[test]
fn the_pager_shows_a_stray_calls_whole_output() {
    let mut harness = Harness::standalone(80, 60);
    let output: String = (1..=30).map(|n| format!("noise {n:02}\n")).collect();
    harness.app.handle_msg(UiMsg::ToolOutput {
        call_id: Some("job-call".to_string()),
        bytes: output.into_bytes(),
    });
    let inline = harness.draw();
    assert!(inline.contains("noise 30"), "{inline}");
    assert!(!inline.contains("noise 01"), "{inline}");
    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    let frame = harness.draw();
    for n in [1, 10, 30] {
        assert!(frame.contains(&format!("noise {n:02}")), "{frame}");
    }
}

/// A question arriving while the pager is open closes the pager: it
/// must never wait out of sight.
#[test]
fn a_question_closes_the_pager() {
    let mut harness = Harness::standalone(80, 24);
    press_ctrl(&mut harness, 't');
    assert!(harness.app.pager().is_some());
    let (reply, _answer) = mpsc::channel();
    harness.app.handle_msg(UiMsg::Prompt {
        req: Box::new(confirm_request(None)),
        reply,
    });
    assert!(harness.app.pager().is_none());
    assert!(harness.draw().contains("Proceed? tui-x7x"));
}

/// `?` on an empty composer pops the key help up over the transcript
/// and Esc closes it; typed after text, `?` is just typing.
#[test]
fn question_mark_opens_the_key_help_and_esc_closes_it() {
    let mut harness = Harness::standalone(80, 24);
    assert!(harness.draw().contains(&fitted(IDLE_STATUS_WITH_HELP, 80)));
    assert_eq!(harness.press(KeyCode::Char('?')), None);
    let frame = harness.draw();
    assert!(frame.contains("Keys"), "{frame}");
    assert!(frame.contains("Suspend to the shell"), "{frame}");
    harness.press(KeyCode::PageDown);
    assert!(!harness.draw().contains("Suspend to the shell"));
    harness
        .app
        .handle_input(TermInput::Paste("pasted".to_string()));
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(harness.app.help_mut().is_none());
    assert_eq!(harness.app.composer_text(), "");
    assert!(harness.draw().contains(&fitted(IDLE_STATUS_WITH_HELP, 80)));

    harness.type_text("why?");
    assert!(harness.app.help_mut().is_none());
    assert_eq!(harness.app.composer_text(), "why?");
}

/// Each chord either status row names is a key the help lists, and the
/// todo entry names the key the help binds to the todo pop-up, as the
/// `.info todo` tip does.
#[test]
fn the_idle_status_names_only_keys_the_help_lists() {
    let chords = |status: &'static str| -> Vec<&'static str> {
        status
            .split("  ")
            .map(|entry| entry.split_once(" = ").expect(entry).0)
            .collect()
    };
    assert_eq!(
        chords(IDLE_STATUS),
        ["Alt+T", "Alt+S", "Alt+R", "Alt+X", "Alt+M", "Alt+O"]
    );
    assert_eq!(
        chords(IDLE_STATUS_WITH_HELP),
        ["?", "Alt+T", "Alt+S", "Alt+R", "Alt+X", "Alt+M", "Alt+O"]
    );
    for status in [IDLE_STATUS, IDLE_STATUS_WITH_HELP] {
        let todo = status
            .split("  ")
            .find_map(|entry| entry.strip_suffix(" = todo"))
            .expect(status);
        assert_eq!(
            Some(todo),
            keys::composer_keys(&keys::Action::ToggleTodoPopup),
            "{status}"
        );
    }
    for chord in chords(IDLE_STATUS_WITH_HELP) {
        assert!(
            keys::KEY_HELP
                .iter()
                .any(|row| row.keys.split(" / ").any(|token| token == chord)),
            "{chord} is in no help row"
        );
    }
}

/// The status row offers `?` only where it opens the help: a draft
/// or a band open above the composer takes it as typing.
#[test]
fn the_idle_status_drops_the_help_key_where_it_types() {
    let status = |harness: &Harness| harness.app.status_text(80).map(|line| line.to_string());
    let mut harness = Harness::standalone(80, 24);
    assert_eq!(status(&harness), Some(fitted(IDLE_STATUS_WITH_HELP, 80)));
    harness.type_text("draft");
    assert_eq!(status(&harness), Some(fitted(IDLE_STATUS, 80)));
    let frame = harness.draw();
    assert!(frame.contains(&fitted(IDLE_STATUS, 80)), "{frame}");
    assert!(!frame.contains("? = keys"), "{frame}");
    press_ctrl(&mut harness, 'c');
    assert_eq!(harness.app.composer_text(), "");
    press_ctrl(&mut harness, 'r');
    assert!(matches!(harness.app.view, View::HistorySearch(_)));
    assert_eq!(status(&harness), Some(fitted(IDLE_STATUS, 80)));
    harness.press(KeyCode::Esc);
    assert_eq!(status(&harness), Some(fitted(IDLE_STATUS_WITH_HELP, 80)));
}

/// A frame too narrow for the whole idle hint drops whole entries from
/// the right rather than cutting one.
#[test]
fn the_idle_status_never_ends_in_a_cut_hint() {
    let harness = Harness::standalone(80, 24);
    let entries: Vec<&str> = IDLE_STATUS_WITH_HELP.split("  ").collect();
    for width in 30..=80u16 {
        let row = harness
            .app
            .status_text(width)
            .map(|line| line.to_string())
            .unwrap_or_default();
        assert!(row.len() <= usize::from(width), "{width}: {row:?}");
        let kept: Vec<&str> = row.split("  ").collect();
        assert_eq!(kept, entries[..kept.len()], "{width}: {row:?}");
        let next = entries.get(kept.len()).map_or(0, |entry| entry.len() + 2);
        assert!(
            next == 0 || row.len() + next > usize::from(width),
            "{width}: {row:?} leaves room for the next hint"
        );
    }
}

/// After Alt+O the row names every area's letter with its label where it
/// fits, and the letters alone wherever the labelled row does not fit, with
/// the reopen and cancel keys still on it; narrower still, whole entries drop
/// from the right.
#[test]
fn the_leader_row_keeps_every_entry_at_80_columns_and_never_cuts_one() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('o')));
    let row = |width: u16| {
        harness
            .app
            .status_text(width)
            .map(|line| line.to_string())
            .unwrap_or_default()
    };
    assert_eq!(row(120), LEADER_STATUS);
    assert_eq!(row(80), LEADER_STATUS_COMPACT);
    let compact: Vec<&str> = LEADER_STATUS_COMPACT.split("  ").collect();
    assert_eq!(compact.len(), LEADER_STATUS.split("  ").count());
    assert!(compact.contains(&"Alt+O last") && compact.contains(&"Esc cancel"));
    for width in 30..=120u16 {
        let row = row(width);
        assert!(row.len() <= usize::from(width), "{width}: {row:?}");
        let kept: Vec<&str> = row.split("  ").collect();
        let full: Vec<&str> = LEADER_STATUS.split("  ").collect();
        assert!(
            kept == full || kept == compact[..kept.len()],
            "{width}: {row:?} cuts an entry"
        );
    }
}

/// The wide idle row ends in the pop-ups chord, which 80 columns have no
/// room for, and after Alt+O the row lists each area's letter instead.
#[test]
fn the_idle_and_leader_rows_wide_and_narrow() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = Harness::standalone(width, height);
        harness.app.set_theme(Theme::fallback(true));
        assert_welcome_snapshot(&format!("idle_row_{width}x{height}"), &harness.draw());
        assert_eq!(harness.app.handle_key(alt(KeyCode::Char('o'))), None);
        assert_welcome_snapshot(&format!("leader_row_{width}x{height}"), &harness.draw());
    }
}

/// A turn's first frame rewrites every cell of the working text over
/// either idle hint, with and without colour, so the output stream
/// carries the words whole rather than only the letters that differ.
/// The throbber in front is neither dim nor italic; the words are dim.
#[test]
fn the_first_working_frame_rewrites_the_idle_hint_whole() {
    let text = format!("{} Working . 0s  Esc to interrupt", SPINNER_FRAMES[0]);
    for no_color in [false, true] {
        for draft in ["", "draft"] {
            let mut harness = Harness::standalone(80, 24);
            harness.app.set_no_color(no_color);
            harness.type_text(draft);
            let idle = harness.draw();
            let hint = if draft.is_empty() {
                fitted(IDLE_STATUS_WITH_HELP, 80)
            } else {
                fitted(IDLE_STATUS, 80)
            };
            assert!(idle.contains(&hint), "{idle}");
            let before = harness.terminal.backend().buffer().clone();
            harness.app.begin_turn("work", false);
            let working = harness.draw();
            let after = harness.terminal.backend().buffer();
            let row = (0..after.area.height)
                .find(|&y| {
                    (0..after.area.width)
                        .map(|x| after[(x, y)].symbol())
                        .collect::<String>()
                        .starts_with(&text)
                })
                .unwrap_or_else(|| panic!("no working row: {working}"));
            let updated: Vec<u16> = before
                .diff(after)
                .into_iter()
                .filter(|&(_, y, _)| y == row)
                .map(|(x, _, _)| x)
                .collect();
            for (x, c) in (0u16..).zip(text.chars()) {
                assert!(
                    updated.contains(&x),
                    "no_color {no_color}, draft {draft:?}: column {x} ({c}) kept from {hint:?}"
                );
                let modifier = after[(x, row)].modifier;
                assert!(
                    (x == 0 || modifier.contains(Modifier::DIM))
                        && !modifier.contains(Modifier::ITALIC),
                    "no_color {no_color}, draft {draft:?}: column {x} ({c}) is {modifier:?}"
                );
            }
        }
    }
}

/// The wheel scrolls whatever covers the screen: the key help, the
/// pager, or else the transcript.
#[test]
fn the_wheel_scrolls_the_help_the_pager_and_the_transcript() {
    let mut harness = Harness::standalone(80, 24);
    counted_turn(&mut harness, 60);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
    let wheel = |kind: MouseEventKind| {
        TermInput::Mouse(MouseEvent {
            kind,
            column: 4,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
    };

    harness.press(KeyCode::Char('?'));
    let top = harness.draw();
    harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
    let scrolled = harness.draw();
    assert_ne!(scrolled, top, "the wheel did not move the key help");
    harness.app.handle_input(wheel(MouseEventKind::ScrollUp));
    assert_eq!(harness.draw(), top);
    assert!(!harness.app.transcript.scrolled());
    harness.press(KeyCode::Esc);

    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    let top = harness.draw();
    harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
    assert_ne!(harness.draw(), top, "the wheel did not move the pager");
    assert!(!harness.app.transcript.scrolled());
    harness.press(KeyCode::Char('q'));

    harness.app.handle_input(wheel(MouseEventKind::ScrollUp));
    assert!(harness.app.transcript.scrolled());
    harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
    assert!(!harness.app.transcript.scrolled());
}

/// One wheel notch moves the key help, the pager and the transcript
/// by one row: a row in the middle of the screen is found one row
/// further along after it.
#[test]
fn a_wheel_notch_moves_one_row() {
    let mut harness = Harness::standalone(80, 24);
    counted_turn(&mut harness, 60);
    harness.app.end_turn(false, &TurnOutcome::default());
    harness.draw();
    let wheel = |kind: MouseEventKind| {
        TermInput::Mouse(MouseEvent {
            kind,
            column: 4,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
    };
    let row = |frame: &str, at: usize| frame.lines().nth(at).unwrap_or_default().to_string();

    harness.press(KeyCode::Char('?'));
    let top = harness.draw();
    harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
    let scrolled = harness.draw();
    assert_eq!(
        row(&scrolled, 9),
        row(&top, 10),
        "the key help\n{top}\n{scrolled}"
    );
    harness.press(KeyCode::Esc);

    press_ctrl(&mut harness, 't');
    harness.press(KeyCode::Char('g'));
    let top = harness.draw();
    harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
    let scrolled = harness.draw();
    assert_eq!(
        row(&scrolled, 9),
        row(&top, 10),
        "the pager\n{top}\n{scrolled}"
    );
    harness.press(KeyCode::Char('q'));

    let bottom = harness.draw();
    harness.app.handle_input(wheel(MouseEventKind::ScrollUp));
    let scrolled = harness.draw();
    assert_eq!(
        row(&scrolled, 11),
        row(&bottom, 10),
        "the transcript\n{bottom}\n{scrolled}"
    );
}

/// The key help is a pop-up inside the transcript's rows: the composer
/// and the footer stay as they were, the status row names no chord
/// since the help takes them all, and the transcript shows in the
/// margin around it.
#[test]
fn the_key_help_pops_up_over_the_transcript_wide_and_narrow() {
    for (width, height, name) in [
        (80, 24, "help_overlay_80x24"),
        (40, 20, "help_overlay_40x20"),
    ] {
        let mut harness = Harness::standalone(width, height);
        let closed: Vec<String> = harness.draw().lines().map(str::to_string).collect();
        harness.press(KeyCode::Char('?'));
        let frame = harness.draw();
        assert!(frame.contains("Suspend to the shell"), "{frame}");
        let open: Vec<&str> = frame.lines().collect();
        let below = usize::from(harness.app.composer.rows(width)) + 1;
        let first_below = open.len() - below;
        assert_eq!(open[first_below..], closed[first_below..], "{frame}");
        let status = open[first_below - 1];
        assert!(status.trim_matches(['"', ' ']).is_empty(), "{frame}");
        assert_eq!(open[0], closed[0], "{frame}");
        assert_eq!(open[first_below - 2], closed[first_below - 2], "{frame}");
        assert_welcome_snapshot(name, &frame);
    }
}

/// While the key help is up the status row keeps the turn's progress
/// but not `Esc to interrupt`: Esc closes the help.
#[test]
fn the_status_row_under_the_key_help_offers_no_interrupt() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("work", false);
    assert!(harness.draw().contains("Esc to interrupt"));
    harness.press(KeyCode::Char('?'));
    let frame = harness.draw();
    assert!(frame.contains("Working . 0s"), "{frame}");
    assert!(!frame.contains("Esc to interrupt"), "{frame}");
}

fn agent_named(id: &str, name: &str, session_id: Option<&str>) -> crate::supervisor::AgentHandle {
    crate::supervisor::AgentHandle {
        agent_name: name.to_string(),
        session_id: session_id.map(str::to_string),
        ..running_agent(id)
    }
}

/// A harness whose context runs two agents and holds a question from
/// one of them. The receiver keeps the question's asker waiting, so
/// the question keeps its row.
fn harness_with_tasks(
    ctx: &mut RequestContext,
) -> (Harness, tokio::sync::oneshot::Receiver<String>) {
    let tasks = supervisor();
    tasks
        .write()
        .register(agent_named("agent_planner_0f1e", "planner", None))
        .unwrap();
    tasks
        .write()
        .register(agent_named(
            "agent_reviewer_1a2b",
            "reviewer",
            Some("reviewer-x7x"),
        ))
        .unwrap();
    ctx.supervisor = Some(tasks);
    let queue = ctx.ensure_root_escalation_queue();
    let reply = escalate_as(&queue, "esc_9c0d", "Ship the fix to main?");
    let mut harness = Harness::for_ctx(ctx);
    harness.app.sync_from_ctx(ctx);
    (harness, reply)
}

/// The rows of the open tasks pop-up's frame: the top border with the
/// title and the bottom border with the keys, by index into `rows`, and
/// the column of its left border. Each row of a drawn frame opens with a
/// quote, which is not a column.
fn tasks_box(rows: &[&str]) -> (usize, usize, u16) {
    let top = rows
        .iter()
        .position(|row| row.contains("\u{250c}Tasks"))
        .unwrap_or_else(|| panic!("no top border with the title:\n{}", rows.join("\n")));
    let bottom = (top..rows.len())
        .find(|&y| rows[y].contains('\u{2514}'))
        .unwrap_or_else(|| panic!("no bottom border:\n{}", rows.join("\n")));
    let left = rows[top]
        .chars()
        .position(|c| c == '\u{250c}')
        .expect("the top border has its corner");
    (top, bottom, u16::try_from(left - 1).unwrap())
}

/// The tasks pop-up sits in the transcript's rows like the key help:
/// the title on its top border, the keys naming `q/Esc` close on its
/// bottom one, as tall as its rows and centred, as wide as the threads
/// pop-up, with the rows below the status row as they were. A narrow
/// frame puts `q/Esc close` first.
#[test]
#[serial]
fn the_tasks_popup_is_framed_over_the_transcript_wide_and_narrow() {
    run_async(async {
        let mut ctx = chat_ctx();
        let (mut harness, _reply) = harness_with_tasks(&mut ctx);
        harness.app.set_no_color(false);
        for (width, height, popup_width) in [(80, 24, 60), (40, 20, 38)] {
            harness.resize(width, height);
            let closed: Vec<String> = harness.draw().lines().map(str::to_string).collect();
            harness.app.handle_key(alt(KeyCode::Char('t')));
            let frame = harness.draw();
            let open: Vec<&str> = frame.lines().collect();
            let (top, bottom, left) = tasks_box(&open);
            assert_eq!(bottom - top, 4, "three rows inside the border:\n{frame}");
            assert!(open[bottom].contains("q/Esc"), "{frame}");
            assert_eq!(left, (width - popup_width) / 2, "{frame}");
            if width == 40 {
                assert!(open[bottom].contains("\u{2514}q/Esc close"), "{frame}");
                for row in &open[top + 1..top + 3] {
                    assert!(row.contains("running"), "the ids give way first:\n{frame}");
                }
            }
            for row in &open[top + 1..bottom] {
                assert!(row.contains('\u{2502}'), "{frame}");
            }
            let below = usize::from(harness.app.composer.rows(width)) + 1;
            let first_below = open.len() - below;
            let rule = first_below - 2;
            let space_above = top;
            let space_below = rule - bottom - 1;
            assert!(space_above.abs_diff(space_below) <= 1, "{frame}");
            assert_eq!(open[first_below..], closed[first_below..], "{frame}");
            let title =
                &harness.terminal.backend().buffer()[(left + 1, u16::try_from(top).unwrap())];
            assert_eq!(title.symbol(), "T");
            assert!(title.modifier.contains(Modifier::BOLD), "{title:?}");
            assert_ne!(title.fg, Color::Reset, "{title:?}");
            assert_eq!(harness.press(KeyCode::Esc), None);
            assert!(harness.app.roster().is_none());
        }
    });
}

/// Under `NO_COLOR` the pop-up keeps its text, the same as in colour,
/// the bold title and the reversed focus, and loses every colour.
#[test]
#[serial]
fn the_tasks_popup_drops_its_colours_under_no_color() {
    run_async(async {
        let mut ctx = chat_ctx();
        let (mut harness, _reply) = harness_with_tasks(&mut ctx);
        harness.app.set_no_color(true);
        harness.app.handle_key(alt(KeyCode::Char('t')));
        let frame = harness.draw();
        let open: Vec<&str> = frame.lines().collect();
        let (top, bottom, left) = tasks_box(&open);
        assert!(
            open[top + 1].contains("planner") && open[top + 1].contains("running"),
            "{frame}"
        );
        let top = u16::try_from(top).unwrap();
        let bottom = u16::try_from(bottom).unwrap();
        let buffer = harness.terminal.backend().buffer();
        for y in top..=bottom {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                assert_eq!(
                    (cell.fg, cell.bg),
                    (Color::Reset, Color::Reset),
                    "({x}, {y}):\n{frame}"
                );
            }
        }
        assert!(buffer[(left + 1, top)].modifier.contains(Modifier::BOLD));
        assert!(
            buffer[(left + 1, top + 1)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buffer[(left + 1, top + 2)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    });
}

/// `o` on an agent's row opens its thread in the pager over the
/// pop-up; closing the pager brings the pop-up back with that row still
/// focused, and the wheel moves the focus a row a notch. A pager opened
/// from the composer closes to nothing, and a question arriving closes
/// the pager and the pop-up it holds.
#[test]
#[serial]
fn closing_a_thread_opened_from_the_tasks_popup_returns_to_it() {
    run_async(async {
        let _guard = TestConfigDirGuard::new("tui-tasks-return");
        let mut ctx = chat_ctx();
        ctx.child_session_root = Some(Arc::new(ChildSessionRoot::Proc { pid: 1, start: 7 }));
        let (mut harness, _reply) = harness_with_tasks(&mut ctx);
        let focused = |harness: &Harness| harness.app.focused_task().map(|task| task.id);
        let wheel = |kind: MouseEventKind| {
            TermInput::Mouse(MouseEvent {
                kind,
                column: 4,
                row: 8,
                modifiers: KeyModifiers::NONE,
            })
        };

        harness.app.handle_key(alt(KeyCode::Char('t')));
        harness.draw();
        harness.press(KeyCode::Char('j'));
        assert_eq!(focused(&harness).as_deref(), Some("agent_reviewer_1a2b"));
        harness.press(KeyCode::Char('o'));
        assert!(harness.app.pager().is_some_and(|pager| !pager.shows_root()));
        assert!(harness.app.roster().is_none());
        harness.draw();
        harness.press(KeyCode::Char('q'));
        assert!(harness.app.pager().is_none());
        assert_eq!(focused(&harness).as_deref(), Some("agent_reviewer_1a2b"));
        let frame = harness.draw();
        let open: Vec<&str> = frame.lines().collect();
        let (_, bottom, _) = tasks_box(&open);
        assert!(open[bottom].contains("q/Esc = close"), "{frame}");

        harness.app.handle_input(wheel(MouseEventKind::ScrollUp));
        assert_eq!(focused(&harness).as_deref(), Some("agent_planner_0f1e"));
        harness.app.handle_input(wheel(MouseEventKind::ScrollDown));
        assert_eq!(focused(&harness).as_deref(), Some("agent_reviewer_1a2b"));

        harness.app.handle_key(ctrl(KeyCode::Char('t')));
        harness.press(KeyCode::Char('q'));
        assert_eq!(focused(&harness).as_deref(), Some("agent_reviewer_1a2b"));
        harness.press(KeyCode::Esc);
        harness.app.handle_key(ctrl(KeyCode::Char('t')));
        harness.press(KeyCode::Char('q'));
        assert!(harness.app.overlay.is_none());

        harness.app.handle_key(alt(KeyCode::Char('t')));
        harness.press(KeyCode::Char('o'));
        let (reply, _answer) = mpsc::channel();
        harness.app.enqueue_prompt(confirm_request(None), reply);
        assert!(harness.app.overlay.is_none());
    });
}

/// The tasks pop-up nests each agent's tasks under it through the child
/// supervisors, and its keys and clicks fold the tree: Left folds an open
/// task and steps up from a leaf, Right unfolds and then steps to the
/// first child, Space toggles, a click on an arrow folds and a click
/// elsewhere on a row selects it.
#[test]
#[serial]
fn the_tasks_popup_folds_its_nested_tasks_by_key_and_by_click() {
    run_async(async {
        let mut ctx = chat_ctx();
        let review_sup = supervisor();
        review_sup
            .write()
            .register(agent_named("agent_file_3c4d", "file-check", None))
            .unwrap();
        let lead_sup = supervisor();
        lead_sup
            .write()
            .register(crate::supervisor::AgentHandle {
                child_supervisor: Some(review_sup),
                ..agent_named("agent_review_2b3c", "review", None)
            })
            .unwrap();
        lead_sup.write().register(running_job("job-n4q")).unwrap();
        let tasks = supervisor();
        tasks
            .write()
            .register(crate::supervisor::AgentHandle {
                child_supervisor: Some(lead_sup),
                ..agent_named("agent_lead_1a2b", "lead", None)
            })
            .unwrap();
        ctx.supervisor = Some(tasks);
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        let focused = |harness: &Harness| harness.app.focused_task().map(|task| task.id);
        let shows = |harness: &mut Harness, name: &str| {
            let frame = harness.draw();
            let (top, bottom, _) = tasks_box(&frame.lines().collect::<Vec<_>>());
            frame
                .lines()
                .take(bottom)
                .skip(top)
                .any(|row| row.contains(name))
        };

        harness.app.handle_key(alt(KeyCode::Char('t')));
        assert!(shows(&mut harness, "file-check"));
        assert_eq!(focused(&harness).as_deref(), Some("agent_lead_1a2b"));
        harness.press(KeyCode::Left);
        assert!(!shows(&mut harness, "review"));
        harness.press(KeyCode::Right);
        assert!(shows(&mut harness, "file-check"));
        harness.press(KeyCode::Char('l'));
        assert_eq!(focused(&harness).as_deref(), Some("agent_review_2b3c"));
        harness.press(KeyCode::Char('l'));
        assert_eq!(focused(&harness).as_deref(), Some("agent_file_3c4d"));
        harness.press(KeyCode::Char('h'));
        assert_eq!(focused(&harness).as_deref(), Some("agent_review_2b3c"));
        harness.press(KeyCode::Char('h'));
        assert!(!shows(&mut harness, "file-check"));
        harness.press(KeyCode::Char(' '));
        assert!(shows(&mut harness, "file-check"));

        let frame = harness.draw();
        let rows: Vec<&str> = frame.lines().collect();
        let lead = rows.iter().position(|row| row.contains("lead")).unwrap();
        let arrow = rows[lead].chars().position(|c| c == '\u{25be}').unwrap() - 1;
        let job = rows.iter().position(|row| row.contains("job-n4q")).unwrap();
        let click = |harness: &mut Harness, column: usize, row: usize| {
            harness.app.handle_input(TermInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: u16::try_from(column).unwrap(),
                row: u16::try_from(row).unwrap(),
                modifiers: KeyModifiers::NONE,
            }));
        };
        click(&mut harness, arrow + 12, job);
        assert_eq!(focused(&harness).as_deref(), Some("job-n4q"));
        assert!(shows(&mut harness, "file-check"), "a click off the arrow");
        click(&mut harness, arrow, lead);
        assert_eq!(focused(&harness).as_deref(), Some("agent_lead_1a2b"));
        assert!(!shows(&mut harness, "review"), "a click on the arrow");
    });
}

/// While the tasks pop-up is up mid-turn the status row keeps the
/// turn's progress but not `Esc to interrupt`: Esc closes the pop-up
/// and leaves the turn running.
#[test]
fn esc_closes_the_tasks_popup_and_the_status_row_offers_no_interrupt_under_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("work", false);
    assert!(harness.draw().contains("Esc to interrupt"));
    harness.app.handle_key(alt(KeyCode::Char('t')));
    let frame = harness.draw();
    assert!(frame.contains("(no tasks and no questions)"), "{frame}");
    assert!(frame.contains("Working . 0s"), "{frame}");
    assert!(!frame.contains("Esc to interrupt"), "{frame}");
    assert_eq!(harness.press(KeyCode::Esc), None);
    assert!(harness.app.roster().is_none());
    assert!(harness.app.turn.is_some());
    assert!(harness.draw().contains("Esc to interrupt"));
}

/// An area pop-up or the sign-in pop-up opened over a running turn takes
/// Esc, so the status row keeps the turn but stops offering the interrupt
/// until the pop-up closes.
#[test]
fn a_popup_over_a_turn_hides_esc_to_interrupt_until_it_closes() {
    for id in [PopupId::Tools, PopupId::SignIn] {
        let mut harness = Harness::with_control(80, 24);
        harness.app.begin_turn("work", false);
        assert!(harness.draw().contains("Esc to interrupt"), "{id:?}");
        harness.app.open_popup(id, None);
        assert!(
            matches!(
                (&harness.app.overlay, id),
                (Some(Overlay::Popup(_)), PopupId::Tools)
                    | (Some(Overlay::SignIn(_)), PopupId::SignIn)
            ),
            "{id:?}"
        );
        let frame = harness.draw();
        assert!(frame.contains("Working . 0s"), "{id:?}: {frame}");
        assert!(!frame.contains("Esc to interrupt"), "{id:?}: {frame}");
        harness.app.close_popups();
        assert!(harness.app.overlay.is_none(), "{id:?}");
        assert!(harness.app.turn.is_some(), "{id:?}");
        assert!(harness.draw().contains("Esc to interrupt"), "{id:?}");
    }
}

/// `q` and Alt+Q close the tasks pop-up opened over a draft: the draft is
/// left as it was and the next q reaches the composer.
#[test]
fn q_closes_the_tasks_popup_and_the_composer_keeps_its_draft() {
    for close in [
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        alt(KeyCode::Char('q')),
    ] {
        let mut harness = Harness::standalone(80, 24);
        harness.type_text("half a prompt");
        harness.app.handle_key(alt(KeyCode::Char('t')));
        assert!(harness.app.roster().is_some(), "{close:?}");
        assert_eq!(harness.press_event(close), None, "{close:?}");
        assert!(harness.app.roster().is_none(), "{close:?}");
        assert!(harness.app.overlay.is_none(), "{close:?}");
        assert_eq!(harness.app.composer_text(), "half a prompt", "{close:?}");
        harness.type_text("q");
        assert_eq!(harness.app.composer_text(), "half a promptq", "{close:?}");
    }
}

/// With no pop-up open Alt+Q has nothing to close: the main screen
/// stays as it is, no overlay opens and the draft keeps no q.
#[test]
fn alt_q_on_the_main_screen_leaves_the_draft_and_opens_nothing() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("half a prompt");
    assert_eq!(harness.press_event(alt(KeyCode::Char('q'))), None);
    assert!(harness.app.overlay.is_none());
    assert!(harness.app.overlay_stack.is_empty());
    assert!(harness.app.roster().is_none());
    assert!(harness.app.help_mut().is_none());
    assert_eq!(harness.app.composer_text(), "half a prompt");
}

/// `.keys` opens the key help under the active prefix, between turns
/// and during one, and is never handed on as a line to run or hold.
#[test]
fn the_keys_command_opens_the_help_instead_of_reaching_the_repl() {
    for (prefix, line) in [
        (crate::config::CommandPrefix::Dot, ".keys"),
        (crate::config::CommandPrefix::Slash, "/keys"),
    ] {
        let config = Arc::new(AppConfig {
            command_prefix: prefix,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert!(harness.app.help_mut().is_some(), "{line}");
        assert_eq!(harness.app.composer_text(), "");
        harness.press(KeyCode::Char('q'));
        assert!(harness.app.help_mut().is_none());

        harness.app.begin_turn("work", false);
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert!(harness.app.help_mut().is_some(), "{line}");
        assert!(harness.app.queued.is_empty(), "{line}");
    }
}

/// A macro named `keys` shadows the key help command: `.keys` goes to
/// the REPL as a line, sent between turns and held during one, while
/// `?` still opens the help.
#[test]
fn a_keys_macro_takes_the_keys_command_from_the_help() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.macros = vec![(KEYS_COMMAND.to_string(), "my keys".to_string())];
    harness.type_text(".keys");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(".keys".to_string(), Vec::new()))
    );
    assert!(harness.app.help_mut().is_none());

    harness.press(KeyCode::Char('?'));
    assert!(harness.app.help_mut().is_some());
    harness.press(KeyCode::Char('q'));

    harness.app.begin_turn("work", false);
    harness.type_text(".keys");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert!(harness.app.help_mut().is_none());
    assert_eq!(
        harness
            .app
            .queued
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>(),
        [".keys"]
    );
}

/// `.threads` opens the threads pop-up over the main screen under the
/// active prefix, between turns and during one, and is never handed on
/// as a line to run or hold; the line goes to this session's history.
#[test]
fn the_threads_command_opens_the_picker_instead_of_reaching_the_repl() {
    for (prefix, line) in [
        (crate::config::CommandPrefix::Dot, ".threads"),
        (crate::config::CommandPrefix::Slash, "/threads"),
    ] {
        let config = Arc::new(AppConfig {
            command_prefix: prefix,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert_eq!(harness.app.composer_text(), "");
        let frame = harness.draw();
        assert!(
            frame.contains("Enter/o open  q/Esc back"),
            "{line}: {frame}"
        );
        assert!(frame.contains("No child sessions yet"), "{line}: {frame}");
        assert!(!frame.contains("Thread: root thread"), "{line}: {frame}");
        harness.press(KeyCode::Esc);
        assert!(harness.app.overlay.is_none(), "{line}");
        harness.press(KeyCode::Up);
        assert_eq!(harness.app.composer_text(), line, "not in the history");
        harness.press(KeyCode::Down);

        harness.app.begin_turn("work", false);
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert!(harness.app.queued.is_empty(), "{line}");
        assert!(
            harness.draw().contains("Enter/o open  q/Esc back"),
            "{line}"
        );
    }
}

/// Alt+S opens the threads pop-up straight from the main screen, with or
/// without a draft and while a turn runs; the draft stays where it was.
#[test]
fn alt_s_opens_the_threads_popup_from_the_main_screen() {
    let alt_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
    for (draft, running) in [("", false), ("half a prompt", false), ("", true)] {
        let mut harness = Harness::standalone(80, 24);
        if running {
            harness.app.begin_turn("work", false);
        }
        harness.type_text(draft);
        harness.app.handle_key(alt_s);
        let frame = harness.draw();
        assert!(
            frame.contains("Enter/o open  q/Esc back"),
            "{draft:?}: {frame}"
        );
        assert!(frame.contains("Threads"), "{draft:?}: {frame}");
        harness.press(KeyCode::Esc);
        assert!(harness.app.overlay.is_none(), "{draft:?}");
        assert_eq!(harness.app.composer_text(), draft);
    }
}

/// `q` and Alt+Q close the threads pop-up opened from the main screen
/// over a draft: the draft is left as it was and the next q reaches the
/// composer.
#[test]
fn q_closes_the_threads_popup_and_the_composer_keeps_its_draft() {
    for close in [
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        alt(KeyCode::Char('q')),
    ] {
        let mut harness = Harness::standalone(80, 24);
        harness.type_text("half a prompt");
        harness.app.handle_key(alt(KeyCode::Char('s')));
        assert!(
            harness.draw().contains("Enter/o open  q/Esc back"),
            "{close:?}"
        );
        assert_eq!(harness.press_event(close), None, "{close:?}");
        assert!(harness.app.overlay.is_none(), "{close:?}");
        assert!(
            !harness.draw().contains("Enter/o open  q/Esc back"),
            "{close:?}"
        );
        assert_eq!(harness.app.composer_text(), "half a prompt", "{close:?}");
        harness.type_text("q");
        assert_eq!(harness.app.composer_text(), "half a promptq", "{close:?}");
    }
}

/// The threads pop-up opened from the main screen sits over the
/// transcript's rows, with the transcript around it and the composer
/// with its draft under it.
#[test]
fn the_threads_popup_draws_over_the_main_screen() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.transcript.push(Cell::user("count the threads"));
    harness.app.transcript.push(Cell::assistant(
        "There is only the main thread so far.".to_string(),
        true,
    ));
    harness.type_text("half a prompt");
    harness.app.handle_key(alt(KeyCode::Char('s')));
    let frame = harness.draw();
    insta::assert_snapshot!("threads_popup_over_main_80x24", &frame);
    assert!(frame.contains("count the threads"), "{frame}");
    assert!(frame.contains("half a prompt"), "{frame}");
    assert!(!frame.contains("Thread: root thread"), "{frame}");
}

/// A macro named `threads` shadows the command: the line goes to the REPL
/// as typed and no picker opens.
#[test]
fn a_threads_macro_takes_the_threads_command() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.macros = vec![(THREADS_COMMAND.to_string(), "my threads".to_string())];
    harness.type_text(".threads");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(".threads".to_string(), Vec::new()))
    );
    assert!(harness.app.overlay.is_none());
}

/// Only a draft that is the command alone, under the active prefix,
/// opens the help; arguments, a second line or the other sigil send
/// the line on as typed.
#[test]
fn the_keys_command_is_the_whole_line_or_nothing() {
    for (prefix, line) in [
        (crate::config::CommandPrefix::Dot, ".keys foo"),
        (crate::config::CommandPrefix::Dot, ".keys\nmore"),
        (crate::config::CommandPrefix::Dot, "/keys"),
        (crate::config::CommandPrefix::Slash, ".keys"),
        (crate::config::CommandPrefix::Slash, "/keys foo"),
    ] {
        let config = Arc::new(AppConfig {
            command_prefix: prefix,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        harness.app.set_composer_text(line);
        assert_eq!(
            harness.press(KeyCode::Enter),
            Some(Command::Submit(line.to_string(), Vec::new())),
            "{line:?}"
        );
        assert!(harness.app.help_mut().is_none(), "{line:?}");
    }
}

/// A `.keys` draft that Alt+Up would put on the queue opens the help
/// instead, and the held line still comes back to edit.
#[test]
fn alt_up_over_a_keys_draft_opens_the_help_instead_of_holding_it() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.begin_turn("explain", false);
    harness.type_text("first");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("first".to_string(), Vec::new()))
    );
    harness.type_text(".keys");
    let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    assert_eq!(
        harness.app.handle_key(alt_up),
        Some(Command::Unqueue {
            held: Some(QueuedLine::prompt("first", Vec::new())),
            draft: None,
        })
    );
    assert!(harness.app.help_mut().is_some());
    assert!(harness.app.queued.is_empty());
    assert_eq!(harness.app.composer_text(), "first");
}

/// Opening the pager closes the key help, so closing the pager gives
/// back the transcript rather than a help left under it.
#[test]
fn opening_the_pager_closes_the_key_help() {
    let mut harness = Harness::standalone(80, 24);
    harness.press(KeyCode::Char('?'));
    assert!(harness.app.help_mut().is_some());
    harness.app.open_pager(Pager::root());
    assert!(harness.app.help_mut().is_none());
    let frame = harness.draw();
    assert!(frame.contains("Tab threads"), "{frame}");
    assert!(!frame.contains("Suspend to the shell"), "{frame}");
    harness.press(KeyCode::Char('q'));
    assert!(harness.app.pager().is_none());
    assert!(harness.draw().contains(&fitted(IDLE_STATUS_WITH_HELP, 80)));
}

/// A question arriving under the key help closes it, as it closes
/// the pager.
#[test]
fn a_question_closes_the_key_help() {
    let mut harness = Harness::standalone(80, 24);
    harness.press(KeyCode::Char('?'));
    assert!(harness.app.help_mut().is_some());
    let (reply, _answer) = mpsc::channel();
    harness.app.handle_msg(UiMsg::Prompt {
        req: Box::new(confirm_request(None)),
        reply,
    });
    assert!(harness.app.help_mut().is_none());
    assert!(harness.draw().contains("Proceed? tui-x7x"));
}

fn supervisor() -> Arc<parking_lot::RwLock<crate::supervisor::Supervisor>> {
    Arc::new(parking_lot::RwLock::new(
        crate::supervisor::Supervisor::new(4, 3).with_max_concurrent_jobs(4),
    ))
}

/// `.agent` swaps the supervisor and drops the escalation queue on
/// the context; the next return replaces what the roster and the
/// control context hold, and the queue the roster reads is the one
/// the context will hand its children.
#[test]
fn every_return_of_the_context_replaces_the_handles_the_roster_holds() {
    let mut ctx = chat_ctx();
    let first = supervisor();
    ctx.supervisor = Some(Arc::clone(&first));
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    let queue = ctx
        .escalation_queue
        .clone()
        .expect("the queue is made on the return");
    let held = &harness.app.roster_sources;
    assert!(Arc::ptr_eq(held.supervisor.as_ref().unwrap(), &first));
    assert!(Arc::ptr_eq(held.escalations.as_ref().unwrap(), &queue));
    let control = harness.app.control.clone().unwrap();
    assert!(Arc::ptr_eq(control.supervisor.as_ref().unwrap(), &first));
    assert!(Arc::ptr_eq(
        control.escalation_queue.as_ref().unwrap(),
        &queue
    ));
    assert!(!control.persists_session);

    let second = supervisor();
    ctx.supervisor = Some(Arc::clone(&second));
    ctx.escalation_queue = None;
    harness.app.sync_from_ctx(&mut ctx);
    let fresh = ctx.escalation_queue.clone().unwrap();
    assert!(!Arc::ptr_eq(&fresh, &queue));
    let held = &harness.app.roster_sources;
    assert!(Arc::ptr_eq(held.supervisor.as_ref().unwrap(), &second));
    assert!(Arc::ptr_eq(held.escalations.as_ref().unwrap(), &fresh));
    let control = harness.app.control.clone().unwrap();
    assert!(Arc::ptr_eq(control.supervisor.as_ref().unwrap(), &second));

    harness.app.begin_exit();
    assert!(harness.app.control.is_none());
    assert!(harness.app.roster_sources.supervisor.is_none());
}

fn running_job(id: &str) -> crate::supervisor::JobHandle {
    use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus};
    JobHandle {
        id: id.to_string(),
        tool: "execute_command".to_string(),
        started_at: Instant::now(),
        join_handle: tokio::spawn(std::future::pending::<Result<JobResult>>()),
        abort_signal: create_abort_signal(),
        state: Arc::new(parking_lot::Mutex::new(JobState {
            status: JobStatus::Running,
            pgid: None,
        })),
        output_buf: Arc::new(parking_lot::Mutex::new(
            crate::function::jobs::RingBuf::default(),
        )),
        no_change_checks: 0,
        last_check_state: None,
    }
}

fn finished_agent(id: &str) -> crate::supervisor::AgentHandle {
    use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};
    let result_id = id.to_string();
    AgentHandle {
        id: id.to_string(),
        agent_name: "reviewer".to_string(),
        depth: 1,
        inbox: Arc::new(crate::supervisor::mailbox::Inbox::new()),
        abort_signal: create_abort_signal(),
        join_handle: tokio::spawn(async move {
            Ok(AgentResult {
                id: result_id,
                agent_name: "reviewer".to_string(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        }),
        child_supervisor: None,
        session_id: None,
        child_session_root: None,
        succeeded: Default::default(),
        started_at: std::time::Instant::now(),
    }
}

fn running_agent(id: &str) -> crate::supervisor::AgentHandle {
    crate::supervisor::AgentHandle {
        join_handle: tokio::spawn(std::future::pending()),
        ..finished_agent(id)
    }
}

fn footer_counts(harness: &mut Harness) -> String {
    let frame = harness.draw();
    let footer = frame.lines().last().unwrap_or_default();
    let start = footer.find("agents").expect("the footer has its counts");
    footer[start..].trim_end_matches('"').trim().to_string()
}

/// The turn holds the context while it runs, so the footer counts
/// what the supervisor it last saw has now, not what it had then.
#[test]
fn the_footer_counts_tasks_registered_after_the_context_left() {
    run_async(async {
        let mut ctx = chat_ctx();
        let tasks = supervisor();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        assert_eq!(footer_counts(&mut harness), "agents 0 . jobs 0");

        tasks.write().register(running_agent("agent-f1a")).unwrap();
        assert_eq!(footer_counts(&mut harness), "agents 1 . jobs 0");
        tasks.write().register(running_job("job-f1a")).unwrap();
        assert_eq!(footer_counts(&mut harness), "agents 1 . jobs 1");

        tasks.write().take("agent-f1a");
        tasks.write().take_job("job-f1a");
        assert_eq!(footer_counts(&mut harness), "agents 0 . jobs 0");
    });
}

/// A child agent's own agents and jobs live in its supervisor, and
/// the footer counts them with the main session's.
#[test]
fn the_footer_counts_the_tasks_of_child_agents() {
    run_async(async {
        let mut ctx = chat_ctx();
        let tasks = supervisor();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);

        let child_tasks = supervisor();
        let mut child = running_agent("agent-c1b");
        child.child_supervisor = Some(Arc::clone(&child_tasks));
        tasks.write().register(child).unwrap();
        child_tasks
            .write()
            .register(running_agent("agent-g1b"))
            .unwrap();
        child_tasks
            .write()
            .register(running_job("job-g1b"))
            .unwrap();
        assert_eq!(footer_counts(&mut harness), "agents 2 . jobs 1");
    });
}

/// A plain chat has no agent to make a supervisor, yet `job__start`
/// is offered; the return of the context makes the one it will use,
/// so a job it starts mid-turn reaches the footer and the roster.
#[test]
fn a_job_started_without_a_supervisor_lands_where_the_footer_reads() {
    run_async(async {
        let mut ctx = chat_ctx();
        assert!(ctx.supervisor.is_none());
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);

        let tasks = ctx.ensure_supervisor();
        let held = harness.app.roster_sources.supervisor.as_ref();
        assert!(Arc::ptr_eq(held.expect("made on the return"), &tasks));
        tasks.write().register(running_job("job-l1c")).unwrap();
        assert_eq!(footer_counts(&mut harness), "agents 0 . jobs 1");
    });
}

/// An idle chat keeps ticking while a task runs, so the footer sees
/// it end, and stops once nothing runs.
#[test]
fn an_idle_chat_ticks_only_while_the_footer_counts_a_task() {
    run_async(async {
        let mut ctx = chat_ctx();
        let tasks = supervisor();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);
        assert!(harness.app.turn.is_none() && matches!(harness.app.view, View::Composer));

        harness.render();
        harness.app.frame_drawn();
        assert_eq!(harness.app.frames.due_at(), None);

        tasks.write().register(running_agent("agent-t1d")).unwrap();
        harness.render();
        harness.app.frame_drawn();
        assert!(harness.app.frames.due_at().is_some());

        harness.app.overlay = Some(Overlay::Pager(Box::new(Pager::root())));
        harness.render();
        harness.app.frame_drawn();
        assert_eq!(harness.app.frames.due_at(), None, "the pager has no footer");
    });
}

/// An agent reports finished before its join handle does; the footer
/// counts it until the handle finishes and drops it after.
#[test]
fn the_footer_drops_an_agent_once_its_join_handle_finishes() {
    use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};
    run_async(async {
        let mut ctx = chat_ctx();
        let tasks = supervisor();
        ctx.supervisor = Some(Arc::clone(&tasks));
        let mut harness = Harness::for_ctx(&ctx);
        harness.app.sync_from_ctx(&mut ctx);

        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let done = finished_agent("agent-j1e");
        let result = AgentResult {
            id: done.id.clone(),
            agent_name: done.agent_name.clone(),
            output: String::new(),
            exit_status: AgentExitStatus::Completed,
            session_id: None,
        };
        tasks
            .write()
            .register(AgentHandle {
                join_handle: tokio::spawn(async move {
                    let _ = finished.await;
                    Ok(result)
                }),
                ..done
            })
            .unwrap();
        assert_eq!(footer_counts(&mut harness), "agents 1 . jobs 0");

        finish.send(()).unwrap();
        while harness.app.roster_sources.running_counts() != (0, 0) {
            tokio::task::yield_now().await;
        }
        assert_eq!(footer_counts(&mut harness), "agents 0 . jobs 0");
    });
}

/// Runs what the roster or pager queued the way the loop does and
/// hands the app the one message that comes back.
async fn run_control_requests(harness: &mut Harness) {
    let (tx, mut rx) = unbounded_channel();
    let control = harness.app.control.clone().expect("a control context");
    let requests = harness.app.take_control_requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    for request in requests {
        spawn_control_request(
            request,
            Arc::clone(&control),
            tx.clone(),
            &mut harness.app.control_tasks,
        );
    }
    let msg = rx.recv().await.expect("the request reports back");
    harness.app.handle_msg(msg);
}

fn write_child(root: &ChildSessionRoot, session_id: &str, body: &str) -> PathBuf {
    let file = root.child_session_file(session_id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, body).unwrap();
    file
}

fn child_yaml(reply: &str) -> String {
    format!(
        "model: openai:test-model\nmessages:\n- role: user\n  content: review it\n\
         - role: assistant\n  content: {reply}\n"
    )
}

/// The sink forwards a child's flush and the turn's resolved root to
/// the loop.
#[test]
fn the_sink_forwards_a_childs_flush() {
    let (tx, mut rx) = unbounded_channel();
    let root = Arc::new(ChildSessionRoot::Proc { pid: 1, start: 2 });
    let sink = TuiSink::new(tx);
    sink.on_event(&Event::ChildTranscriptFlushed {
        session_id: "reviewer-x7x".to_string(),
    });
    sink.on_event(&Event::ChildSessionRootResolved {
        root: Arc::clone(&root),
    });
    match rx.try_recv() {
        Ok(UiMsg::ChildTranscriptFlushed { session_id }) => {
            assert_eq!(session_id, "reviewer-x7x");
        }
        other => panic!("{other:?}"),
    }
    match rx.try_recv() {
        Ok(UiMsg::ChildSessionRootResolved(sent)) => assert!(Arc::ptr_eq(&sent, &root)),
        other => panic!("{other:?}"),
    }
}

/// Comments in the UI's sources describe the code, not the process
/// that produced it: none carries the vocabulary of a plan or a
/// review. The needles are spelled in halves (or built from parts) so
/// this test's source does not match itself.
#[test]
fn ui_comments_carry_no_planning_vocabulary() {
    let needles = [
        concat!("acceptance ", "criteri"),
        concat!("usage-", "probe"),
        concat!("usage-pattern ", "probe"),
        concat!("spec-", "first"),
        concat!("quality ", "bar"),
        concat!("scope ", "extension"),
    ]
    .map(str::to_lowercase);
    // Word-bounded needles: the word itself, a letter after `R-`, or
    // the word followed by a digit, with no letter or digit touching
    // either side.
    let bounded = [
        concat!("rul", "ing"),
        concat!("rul", "ings"),
        concat!("the ", "plan"),
        concat!("reci", "pe"),
    ];
    let numbered_words = [
        concat!("rou", "nd "),
        concat!("pha", "se "),
        concat!("st", "ep "),
    ];
    let is_boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    let bounded_hit = |lower: &str, raw: &str| {
        let word = bounded.iter().any(|needle| {
            lower.match_indices(needle).any(|(at, _)| {
                is_boundary(lower[..at].chars().next_back())
                    && is_boundary(lower[at + needle.len()..].chars().next())
            })
        });
        let ruling_id = raw.match_indices(concat!("R", "-")).any(|(at, _)| {
            let after = raw[at + 2..].chars().next();
            is_boundary(raw[..at].chars().next_back())
                && after.is_some_and(|c| c.is_ascii_uppercase())
                && is_boundary(raw[at + 3..].chars().next())
        });
        let numbered = numbered_words.iter().any(|needle| {
            lower.match_indices(needle).any(|(at, _)| {
                is_boundary(lower[..at].chars().next_back())
                    && lower[at + needle.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit())
            })
        });
        word || ruling_id || numbered
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = rust_files(&root.join("src/tui"));
    files.extend(rust_files(&root.join("tests/common")));
    let mut suites: Vec<_> = rust_files(&root.join("tests"))
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("tui_"))
        })
        .collect();
    suites.sort();
    assert!(suites.len() >= 4, "{suites:?}");
    files.extend(suites);
    let mut offenders = Vec::new();
    for path in files {
        let file = path.strip_prefix(root).unwrap().display().to_string();
        let text = std::fs::read_to_string(&path).unwrap();
        for (index, line) in text.lines().enumerate() {
            if !line.trim_start().starts_with("//") {
                continue;
            }
            let lower = line.to_lowercase();
            if needles.iter().any(|needle| lower.contains(needle)) || bounded_hit(&lower, line) {
                offenders.push(format!("{file}:{}: {}", index + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "planning vocabulary in comments:\n{}",
        offenders.join("\n")
    );
}

fn escalate_as(
    queue: &crate::supervisor::escalation::EscalationQueue,
    id: &str,
    question: &str,
) -> tokio::sync::oneshot::Receiver<String> {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    queue.submit(crate::supervisor::escalation::EscalationRequest {
        id: id.to_string(),
        from_agent_id: format!("agent-{id}"),
        from_agent_name: "reviewer".to_string(),
        question: question.to_string(),
        options: None,
        reply_tx,
    });
    reply_rx
}

fn last_warning(harness: &Harness) -> Option<String> {
    harness
        .app
        .transcript
        .cells()
        .iter()
        .rev()
        .find_map(|cell| match cell {
            Cell::Notice {
                kind: NoticeKind::ToolWarning,
                text,
                ..
            } => Some(text.clone()),
            _ => None,
        })
}

/// The UI repaints every frame, so an asker that stops waiting while
/// its question is open in the modal is usually seen by a repaint
/// before the answer is given. The answer must still say the reply
/// was not delivered, not that it was already given.
#[test]
#[serial]
fn an_answer_after_a_repaint_saw_the_asker_go_says_not_delivered() {
    let mut ctx = chat_ctx();
    let queue = ctx.ensure_root_escalation_queue();
    let reply = escalate_as(&queue, "esc_p1d", "Which tag? p1d");
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.handle_key(alt(KeyCode::Char('t')));
    harness.draw();
    harness.press(KeyCode::Enter);
    harness.draw();
    drop(reply);
    harness.draw();
    harness.draw();
    harness.type_text("v1");
    harness.clock.advance(debug_timing::hotkey_idle());
    harness.press(KeyCode::Enter);
    harness.draw();
    let warning = last_warning(&harness);
    assert!(
        warning
            .as_deref()
            .is_some_and(|text| text.contains("not delivered")),
        "{warning:?}"
    );
}

/// Of two questions, the one whose asker is gone has no row; the
/// live one is listed and Enter answers that one.
#[test]
#[serial]
fn only_the_live_question_is_listed_and_answered() {
    let mut ctx = chat_ctx();
    let queue = ctx.ensure_root_escalation_queue();
    let dead = escalate_as(&queue, "esc_d2d", "Dead asks d2d");
    let mut live = escalate_as(&queue, "esc_l2l", "Live asks l2l");
    drop(dead);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.handle_key(alt(KeyCode::Char('t')));
    let frame = harness.draw();
    assert!(frame.contains("Live asks l2l"), "{frame}");
    assert!(!frame.contains("d2d"), "{frame}");
    harness.press(KeyCode::Enter);
    harness.type_text("ok");
    harness.clock.advance(debug_timing::hotkey_idle());
    harness.press(KeyCode::Enter);
    assert_eq!(live.try_recv().as_deref(), Ok("ok"));
    assert!(!queue.has_pending());
    assert!(queue.pending_summary().is_empty());
}

/// A focused question whose asker goes takes the focus with it: the
/// row the focus would slide onto by index is not acted on.
#[test]
#[serial]
fn a_focused_question_that_dies_clears_the_focus_not_slides_it() {
    let mut ctx = chat_ctx();
    let queue = ctx.ensure_root_escalation_queue();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    let first = escalate_as(&queue, "esc_a3a", "First asks a3a");
    harness.app.handle_key(alt(KeyCode::Char('t')));
    harness.draw();
    let mut second = escalate_as(&queue, "esc_b3b", "Second asks b3b");
    let frame = harness.draw();
    assert!(frame.contains("a3a") && frame.contains("b3b"), "{frame}");
    drop(first);
    let frame = harness.draw();
    assert!(!frame.contains("a3a"), "{frame}");
    harness.press(KeyCode::Enter);
    assert!(
        harness.app.prompts.is_empty(),
        "Enter acted on a row the user never picked"
    );
    assert!(second.try_recv().is_err());
}
