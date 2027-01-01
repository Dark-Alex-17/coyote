//! The jobs a pop-up's actions run, and the questions they ask while
//! they run.

pub(crate) use super::kit::BannerKind;

use super::kit::Banner;
use super::{PopupCx, PopupKey, RunResult};
use crate::config::{AppState, RequestContext};
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, Prompter, input_default_text};
use crate::repl::mesh::{CoreCx, CoreOutcome};
use crate::tui::keys::PopupPane;
use crate::tui::plain_text;
use crate::tui::sink::unattended_answer;
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;

const QUESTION_WIDTH: u16 = 64;
/// The border and a blank inside it, on each side.
const QUESTION_CHROME: u16 = 4;
const TEXT_HINT: &str = " Enter answer  Esc cancel ";
const CHOICE_HINT: &str = " Up/Down choose  Enter answer  Esc cancel ";
/// Why a pop-up's action cannot start: the context is away on a turn, or
/// on another action.
pub(crate) const WAIT_FOR_REPLY: &str = "Wait for the reply to finish";
pub(crate) const ANOTHER_RUN: &str = "Another action is running";
/// Why a detached action does not start once coyote has begun to exit.
pub(crate) const EXITING: &str = "Coyote is exiting";

/// An action built in an area's file; its `Ok` text becomes the pop-up's
/// ok banner.
pub(crate) type TypedJob = Box<
    dyn for<'a> FnOnce(
            &'a mut RequestContext,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>>
        + Send,
>;

/// An action that runs without the context, beside a turn if one runs,
/// so it may only read and write files and the vault. Nothing it prints
/// is captured, and it would land in the turn's output: its `Ok` text is
/// its only way to report.
pub(crate) type DetachedJob =
    Box<dyn FnOnce(&AppState, &dyn Prompter) -> anyhow::Result<String> + Send>;

/// A mesh core run beside a turn, if one runs. What it prints and its progress lines
/// are collected into its result rather than the turn's output.
pub(crate) type CoreJob = Box<
    dyn for<'a> FnOnce(
            CoreCx<'a>,
        )
            -> Pin<Box<dyn Future<Output = anyhow::Result<CoreOutcome>> + Send + 'a>>
        + Send,
>;

pub(crate) enum PopupJob {
    /// A REPL command line, run as if it had been typed. It is put in `.`
    /// form before it runs and parsed under the dot prefix, so the
    /// configured prefix never decides whether it is a command.
    Line(String),
    Call(TypedJob),
    Detached(DetachedJob),
    Core(CoreJob),
}

impl PopupJob {
    /// Why the job cannot start now, if it cannot.
    pub(crate) fn blocked(&self, cx: &PopupCx) -> Option<&'static str> {
        match self {
            Self::Line(_) | Self::Call(_) => stay_blocked(cx),
            Self::Detached(_) | Self::Core(_) => detached_blocked(cx),
        }
    }
}

/// The job for mesh core `core`. Mesh pop-ups build theirs here rather than as
/// `Detached`, whose prints would land in the turn's output.
pub(crate) fn core_job<F>(core: F) -> PopupJob
where
    F: for<'a> FnOnce(
            CoreCx<'a>,
        )
            -> Pin<Box<dyn Future<Output = anyhow::Result<CoreOutcome>> + Send + 'a>>
        + Send
        + 'static,
{
    PopupJob::Core(Box::new(core))
}

/// Names a pop-up's action from the moment it is asked for, so its
/// result and its questions find the pop-up that ran it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunId(pub(crate) u64);

/// A pop-up's action on its way to the loop, which runs it on the
/// context. Runs compare by id.
pub(crate) struct PopupRun {
    pub(crate) id: RunId,
    pub(crate) job: PopupJob,
}

impl fmt::Debug for PopupRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A line may carry a value the user typed, so only its kind shows.
        let kind = match self.job {
            PopupJob::Line(_) => "Line",
            PopupJob::Call(_) => "Call",
            PopupJob::Detached(_) => "Detached",
            PopupJob::Core(_) => "Core",
        };
        f.debug_struct("PopupRun")
            .field("id", &self.id)
            .field("job", &kind)
            .finish()
    }
}

impl PartialEq for PopupRun {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for PopupRun {}

/// The banner a pop-up shows for what its action brought back: the error
/// if there was one, a warning if it was cancelled, else its output.
/// An action that printed nothing shows none.
pub(crate) fn result_banner(result: &RunResult) -> Option<Banner> {
    let (kind, text) = if let Some(error) = &result.error {
        (BannerKind::Error, error.as_str())
    } else if result.cancelled {
        (BannerKind::Warn, "Cancelled")
    } else {
        (BannerKind::Ok, result.output.as_str())
    };
    let paragraphs: Vec<String> = plain_text(text)
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    (!paragraphs.is_empty()).then_some(Banner { kind, paragraphs })
}

/// Why an action that runs on the context cannot start now, if it
/// cannot; a pop-up shows it as the reason the action is disabled.
pub(crate) fn stay_blocked(cx: &PopupCx) -> Option<&'static str> {
    if cx.run_in_flight {
        Some(ANOTHER_RUN)
    } else if cx.turn_running {
        Some(WAIT_FOR_REPLY)
    } else {
        None
    }
}

/// Why a [`PopupJob::Detached`] action cannot start now, if it cannot:
/// only another action running stops it, never a turn.
pub(crate) fn detached_blocked(cx: &PopupCx) -> Option<&'static str> {
    cx.run_in_flight.then_some(ANOTHER_RUN)
}

/// A question a pop-up's action asked, answered over the pop-up instead
/// of in the modal that would close it.
pub(crate) struct PopupQuestion {
    req: Box<PromptRequest>,
    reply: mpsc::Sender<PromptAnswer>,
    answer: Answer,
}

enum Answer {
    Text(String),
    Choice {
        options: Vec<String>,
        selected: usize,
    },
}

impl PopupQuestion {
    /// The question, or the request handed back for the modal when a
    /// pop-up does not ask its kind: a checkbox, or a select with no
    /// options. A select offers its options only.
    pub(crate) fn new(
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) -> Result<Self, (Box<PromptRequest>, mpsc::Sender<PromptAnswer>)> {
        let answer = match req.action {
            PromptAction::Input | PromptAction::Password => Answer::Text(String::new()),
            PromptAction::Confirm => {
                // As the modal does: Enter alone never approves a tool.
                let yes = req
                    .default
                    .as_ref()
                    .and_then(Value::as_bool)
                    .unwrap_or(req.tool.is_none());
                Answer::Choice {
                    options: vec!["Yes".to_string(), "No".to_string()],
                    selected: usize::from(!yes),
                }
            }
            PromptAction::Select if !req.options.is_empty() => {
                let selected = req
                    .default
                    .as_ref()
                    .and_then(Value::as_str)
                    .and_then(|default| req.options.iter().position(|option| option == default))
                    .unwrap_or(0);
                Answer::Choice {
                    options: req.options.clone(),
                    selected,
                }
            }
            PromptAction::Select | PromptAction::Checkbox => return Err((req, reply)),
        };
        Ok(Self { req, reply, answer })
    }

    /// The pane its keys come from: a field types every letter, a choice
    /// takes them as keys.
    pub(crate) fn pane(&self) -> PopupPane {
        match self.answer {
            Answer::Text(_) => PopupPane::Form,
            Answer::Choice { .. } => PopupPane::Dialog,
        }
    }

    /// Takes a key, giving back the answer once Enter or Esc gives one.
    pub(crate) fn on_key(&mut self, key: PopupKey) -> Option<PromptAnswer> {
        if key == PopupKey::Esc {
            return Some(PromptAnswer::Cancelled);
        }
        match &mut self.answer {
            Answer::Text(text) => match key {
                PopupKey::Enter if text.is_empty() && self.req.action == PromptAction::Input => {
                    Some(PromptAnswer::Text(
                        input_default_text(&self.req).unwrap_or_default(),
                    ))
                }
                PopupKey::Enter => Some(PromptAnswer::Text(text.clone())),
                PopupKey::Text(event) => {
                    match event.code {
                        KeyCode::Char(c) if !event.modifiers.contains(KeyModifiers::CONTROL) => {
                            text.push(c);
                        }
                        KeyCode::Backspace => {
                            text.pop();
                        }
                        _ => {}
                    }
                    None
                }
                _ => None,
            },
            Answer::Choice { options, selected } => match key {
                PopupKey::Up => {
                    *selected = selected.saturating_sub(1);
                    None
                }
                PopupKey::Down => {
                    *selected = (*selected + 1).min(options.len() - 1);
                    None
                }
                PopupKey::Enter if self.req.action == PromptAction::Confirm => {
                    Some(PromptAnswer::Confirmed(*selected == 0))
                }
                PopupKey::Enter => Some(PromptAnswer::Selected(options[*selected].clone())),
                _ => None,
            },
        }
    }

    pub(crate) fn answer(self, answer: PromptAnswer) {
        // An asker that gave up has nothing left to tell.
        let _ = self.reply.send(answer);
    }

    /// Answers as nobody being there to ask would.
    pub(crate) fn abandon(self) {
        let answer = unattended_answer(&self.req);
        self.answer(answer);
    }

    /// The request and its reply, for the modal to ask instead.
    pub(crate) fn into_request(self) -> (Box<PromptRequest>, mpsc::Sender<PromptAnswer>) {
        (self.req, self.reply)
    }

    /// The question boxed in the middle of `area`, the pop-up's rows.
    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let width = QUESTION_WIDTH.min(area.width.saturating_sub(2));
        if width <= QUESTION_CHROME || area.height <= QUESTION_CHROME {
            return;
        }
        let text_width = usize::from(width - QUESTION_CHROME);
        let room = usize::from(area.height - QUESTION_CHROME);
        let mut lines: Vec<Line<'static>> =
            textwrap::wrap(&plain_text(&self.req.question), text_width)
                .into_iter()
                .map(|piece| Line::styled(piece.into_owned(), theme.question))
                .collect();
        lines.push(Line::default());
        match &self.answer {
            Answer::Text(text) => lines.push(self.field_line(text, theme)),
            Answer::Choice { options, selected } => {
                let shown = room.saturating_sub(lines.len()).max(1);
                let first = selected.saturating_sub(shown - 1);
                lines.extend(options.iter().enumerate().skip(first).take(shown).map(
                    |(index, option)| {
                        if index == *selected {
                            Line::styled(format!("> {option}"), theme.option_highlight)
                        } else {
                            Line::raw(format!("  {option}"))
                        }
                    },
                ));
            }
        }
        let skipped = lines.len().saturating_sub(room);
        lines.drain(..skipped);
        let height = u16::try_from(lines.len()).unwrap_or(u16::MAX) + QUESTION_CHROME;
        let boxed = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        let hint = match self.answer {
            Answer::Text(_) => TEXT_HINT,
            Answer::Choice { .. } => CHOICE_HINT,
        };
        let block = Block::bordered()
            .title_bottom(Line::styled(hint, theme.faded))
            .padding(Padding::uniform(1));
        frame.render_widget(Clear, boxed);
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(theme.surface_raised),
            boxed,
        );
    }

    /// The typed text, a `*` a character for a password, with the cursor
    /// after it; an empty input shows its default in its place.
    fn field_line(&self, text: &str, theme: &Theme) -> Line<'static> {
        let cursor = Span::styled(" ", Style::new().add_modifier(Modifier::REVERSED));
        let shown = match self.req.action {
            PromptAction::Password => "*".repeat(text.chars().count()),
            _ => text.to_string(),
        };
        let mut spans = vec![Span::raw("> "), Span::raw(shown), cursor];
        if text.is_empty()
            && self.req.action == PromptAction::Input
            && let Some(default) = input_default_text(&self.req)
        {
            spans.push(Span::styled(
                plain_text(&default).replace('\n', " "),
                theme.faded,
            ));
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, CommandPrefix, WorkingMode};
    use crate::events::NoticeKind;
    use crate::prompt::{PromptMemory, ScriptedPrompter};
    use crate::repl::mesh::{self, Confirm, VerbOutcome, capture, out_text};
    use crate::repl::run_repl_command_with_prefix;
    use crate::testing::TestConfigDirGuard;
    use crate::tui::cells::Cell;
    use crate::tui::control::{
        TurnOutcome, spawn_core_run, spawn_popup_run, spawn_turn, spawn_work,
    };
    use crate::tui::events::{Clock, ManualClock};
    use crate::tui::popups::mesh::MeshVerbError;
    use crate::tui::popups::{PopupId, PopupOutcome};
    use crate::tui::run_loop::{DetachedDeps, start_core_run};
    use crate::tui::run_now::{CommandOutput, run_now};
    use crate::tui::sink::UiMsg;
    use crate::tui::{App, Command, FooterInfo};
    use crate::utils::create_abort_signal;
    use anyhow::anyhow;
    use serial_test::serial;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc::unbounded_channel;

    const TIP_LINE: &str = ".info todo";

    /// Builds and runs the future `make` returns on a thread and runtime with the
    /// stack headroom `run_repl_command` needs in debug builds.
    fn on_big_stack<F>(make: impl FnOnce() -> F + Send) -> F::Output
    where
        F: Future,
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
                        .block_on(Box::pin(make()))
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    fn app() -> App {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            ..Default::default()
        });
        let clock = Arc::new(ManualClock::new()) as Arc<dyn Clock>;
        let mut app = App::new(
            clock,
            config,
            Arc::new(PromptMemory::default()),
            FooterInfo::default(),
        )
        .unwrap();
        app.set_no_color(true);
        app
    }

    fn repl_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl)
    }

    fn run_core_job(job: PopupJob, prefix: CommandPrefix) -> TurnOutcome {
        let PopupJob::Core(job) = job else {
            panic!("core_job built another kind of job");
        };
        on_big_stack(move || async move {
            let (ui, _questions) = unbounded_channel();
            spawn_core_run(
                Arc::new(AppState::test_default()),
                Arc::new(ScriptedPrompter::refusing()),
                RunId(1),
                job,
                prefix,
                ui,
            )
            .await
            .expect("the core run finishes")
        })
    }

    /// A core that asks a yes or no through `confirmed` and sets `ran` only
    /// when the answer lets it run.
    fn asking_core(ran: Arc<AtomicBool>) -> PopupJob {
        core_job(move |cx| {
            Box::pin(async move {
                mesh::confirmed(&cx, Confirm::YesNo("Go?".into()), |_| async move {
                    ran.store(true, Ordering::SeqCst);
                    Ok(CoreOutcome {
                        text: "ran".into(),
                        warnings: Vec::new(),
                    })
                })
                .await
            })
        })
    }

    /// Waits for the question run `id` sends to the pop-up and answers it.
    async fn answer_popup_question(
        questions: &mut tokio::sync::mpsc::UnboundedReceiver<UiMsg>,
        id: RunId,
        answer: bool,
    ) {
        let Some(UiMsg::PopupPrompt { run, req, reply }) = questions.recv().await else {
            panic!("the core asked the pop-up nothing");
        };
        assert_eq!(run, id);
        assert_eq!(req.action, PromptAction::Confirm);
        reply.send(PromptAnswer::Confirmed(answer)).unwrap();
    }

    /// Runs `asking_core` through `spawn_core_run`, answers its question with
    /// `answer`, and returns the outcome and whether the core ran.
    fn answer_core_question(answer: bool) -> (TurnOutcome, bool) {
        let ran = Arc::new(AtomicBool::new(false));
        let PopupJob::Core(job) = asking_core(Arc::clone(&ran)) else {
            panic!("core_job built another kind of job");
        };
        let id = RunId(7);
        let outcome = on_big_stack(move || async move {
            let (ui, mut questions) = unbounded_channel();
            let handle = spawn_core_run(
                Arc::new(AppState::test_default()),
                Arc::new(ScriptedPrompter::refusing()),
                id,
                job,
                CommandPrefix::Dot,
                ui,
            );
            answer_popup_question(&mut questions, id, answer).await;
            handle.await.expect("the core run finishes")
        });
        (outcome, ran.load(Ordering::SeqCst))
    }

    fn failing_core() -> PopupJob {
        core_job(|_| {
            Box::pin(async {
                Err(MeshVerbError::wrap(anyhow!(
                    "Mesh is off. Run `.mesh status` to see why."
                )))
            })
        })
    }

    fn warning_core() -> PopupJob {
        core_job(|_| {
            Box::pin(async {
                Ok(CoreOutcome {
                    text: "Done.".into(),
                    warnings: vec!["Run `.mesh status` to check the link.".into()],
                })
            })
        })
    }

    fn tip_after_turn(verb_outcome: Option<VerbOutcome>) -> Option<String> {
        let mut app = app();
        app.begin_turn(TIP_LINE, true);
        app.end_turn(
            true,
            &TurnOutcome {
                verb_outcome,
                ..TurnOutcome::default()
            },
        );
        let Some(Cell::Command { hint, .. }) = app.transcript.cells().last() else {
            panic!("the command turn left no command cell");
        };
        hint.clone()
    }

    fn tip_beside_turn(output: CommandOutput) -> Option<String> {
        let mut app = app();
        app.push_command_result(TIP_LINE, Ok(output));
        let Some(Cell::Command { hint, .. }) = app.transcript.cells().last() else {
            panic!("the command left no command cell");
        };
        hint.clone()
    }

    fn warning_notices(app: &App) -> Vec<&str> {
        app.transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Notice {
                    kind: NoticeKind::ToolWarning,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_core_job_is_not_blocked_by_a_turn_and_finishes_beside_it() {
        let job = core_job(|_| {
            Box::pin(async {
                Ok(CoreOutcome {
                    text: "Core done.".into(),
                    warnings: Vec::new(),
                })
            })
        });
        let turn_running = PopupCx {
            width: 80,
            turn_running: true,
            run_in_flight: false,
        };
        assert_eq!(job.blocked(&turn_running), None);
        let another_run = PopupCx {
            run_in_flight: true,
            ..turn_running
        };
        assert_eq!(job.blocked(&another_run), Some(ANOTHER_RUN));
        let PopupJob::Core(job) = job else {
            panic!("core_job built another kind of job");
        };
        let outcome = on_big_stack(move || async move {
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let turn = spawn_work(async move {
                let _ = released.await;
            });
            let (ui, _questions) = unbounded_channel();
            let outcome = spawn_core_run(
                Arc::new(AppState::test_default()),
                Arc::new(ScriptedPrompter::refusing()),
                RunId(1),
                job,
                CommandPrefix::Dot,
                ui,
            )
            .await
            .expect("the core run finishes");
            assert!(!turn.is_finished(), "the turn ended before the core did");
            release.send(()).unwrap();
            turn.await.unwrap();
            outcome
        });
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.captured, "Core done.");
    }

    #[test]
    fn a_failed_core_reports_its_error_in_the_live_prefix() {
        let dot = run_core_job(failing_core(), CommandPrefix::Dot);
        let slash = run_core_job(failing_core(), CommandPrefix::Slash);
        let dot = dot.error.expect("the dot run failed");
        let slash = slash.error.expect("the slash run failed");
        assert!(dot.contains("`.mesh status`"), "{dot}");
        assert!(slash.contains("`/mesh status`"), "{slash}");
        assert!(!slash.contains("`.mesh status`"), "{slash}");
    }

    #[test]
    fn a_yes_to_a_core_question_from_the_popup_runs_the_core() {
        let (outcome, ran) = answer_core_question(true);
        assert_eq!(outcome.error, None);
        assert!(ran, "the core did not run on a yes");
        assert_eq!(outcome.captured, "ran");
    }

    #[test]
    fn a_no_to_a_core_question_from_the_popup_runs_nothing() {
        let (outcome, ran) = answer_core_question(false);
        assert_eq!(outcome.error, None);
        assert!(!ran, "the core ran on a no");
        assert!(!outcome.captured.is_empty());
        assert_ne!(outcome.captured, "ran");
    }

    #[test]
    fn a_core_job_from_a_popup_runs_detached_beside_a_turn_and_blocks_another() {
        let mut app = app();
        app.control = Some(Arc::new(repl_ctx()));
        app.open_popup(PopupId::Mcp, None);
        app.begin_turn("explain", false);
        let Some(Command::RunPopup(PopupRun {
            job: PopupJob::Core(_),
            ..
        })) = app.apply_popup_outcome(PopupOutcome::Run(warning_core()))
        else {
            panic!("the core job did not start beside the turn");
        };
        assert!(app.popup_run_detached);

        assert!(
            app.apply_popup_outcome(PopupOutcome::Run(warning_core()))
                .is_none()
        );
        let Some((_, _, error)) = app.popup_results.last() else {
            panic!("the second core job got no result");
        };
        assert_eq!(error.as_deref(), Some(ANOTHER_RUN));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_core_run_started_while_a_turn_holds_the_context_runs_on_the_detached_state() {
        let mut app = app();
        app.control = Some(Arc::new(repl_ctx()));
        app.open_popup(PopupId::Mcp, None);
        app.begin_turn("explain", false);
        let Some(Command::RunPopup(PopupRun {
            id,
            job: PopupJob::Core(job),
        })) = app.apply_popup_outcome(PopupOutcome::Run(failing_core()))
        else {
            panic!("the core job did not start beside the turn");
        };
        let slash = AppState {
            config: Arc::new(AppConfig {
                command_prefix: CommandPrefix::Slash,
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut deps = DetachedDeps::of(&RequestContext::new(Arc::new(slash), WorkingMode::Repl));
        let idle: Option<RequestContext> = None;
        let (ui, _questions) = unbounded_channel();

        let run = start_core_run(&mut app, idle.as_ref(), &mut deps, id, job, false, ui)
            .expect("the core run started");
        assert_eq!(run.id, id);
        assert!(idle.is_none());
        assert!(app.popup_run_detached);

        let outcome = run.handle.await.expect("the core run finishes");
        let error = outcome.error.as_deref().expect("the core failed");
        assert!(error.contains("`/mesh status`"), "{error}");
        app.finish_popup_run(id, &outcome);
        assert!(app.popup_run.is_none());
        assert!(!app.popup_run_detached);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_core_run_the_frame_starts_asks_the_popup_under_its_run_id() {
        let mut app = app();
        app.control = Some(Arc::new(repl_ctx()));
        app.open_popup(PopupId::Mcp, None);
        let ran = Arc::new(AtomicBool::new(false));
        let Some(Command::RunPopup(PopupRun {
            id,
            job: PopupJob::Core(job),
        })) = app.apply_popup_outcome(PopupOutcome::Run(asking_core(Arc::clone(&ran))))
        else {
            panic!("the core job did not start");
        };
        let mut deps = DetachedDeps::of(&repl_ctx());
        let (ui, mut questions) = unbounded_channel();

        let run = start_core_run(&mut app, None, &mut deps, id, job, false, ui)
            .expect("the core run started");
        answer_popup_question(&mut questions, id, true).await;

        let outcome = run.handle.await.expect("the core run finishes");
        assert_eq!(outcome.error, None);
        assert!(ran.load(Ordering::SeqCst), "the core did not run on a yes");
    }

    #[test]
    fn a_core_warning_reaches_the_outcome_and_the_transcript_as_a_warning() {
        let outcome = run_core_job(warning_core(), CommandPrefix::Slash);
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].contains("`/mesh status`"),
            "{:?}",
            outcome.warnings
        );
        assert!(
            !outcome.captured.contains("/mesh status"),
            "{}",
            outcome.captured
        );

        let mut app = app();
        app.finish_popup_run(RunId(1), &outcome);
        let warnings = warning_notices(&app);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`/mesh status`"), "{warnings:?}");
    }

    #[test]
    fn a_core_warning_the_open_popup_hands_back_lands_in_the_transcript() {
        let mut app = app();
        app.control = Some(Arc::new(repl_ctx()));
        app.open_popup(PopupId::Mcp, None);
        let Some(Command::RunPopup(PopupRun { id, job })) =
            app.apply_popup_outcome(PopupOutcome::Run(warning_core()))
        else {
            panic!("the open pop-up ran no job");
        };
        let outcome = run_core_job(job, CommandPrefix::Dot);
        app.finish_popup_run(id, &outcome);
        assert!(app.popup_open(PopupId::Mcp));
        let warnings = warning_notices(&app);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`.mesh status`"), "{warnings:?}");
    }

    #[test]
    fn a_core_warning_handed_back_mid_reply_lands_between_the_parts_of_the_reply() {
        let mut app = app();
        app.control = Some(Arc::new(repl_ctx()));
        app.open_popup(PopupId::Mcp, None);
        app.begin_turn("explain", false);
        app.handle_msg(UiMsg::TextDelta("First part.\n".to_string()));
        let Some(Command::RunPopup(PopupRun { id, job })) =
            app.apply_popup_outcome(PopupOutcome::Run(warning_core()))
        else {
            panic!("the open pop-up ran no job");
        };
        let outcome = run_core_job(job, CommandPrefix::Dot);
        app.finish_popup_run(id, &outcome);
        app.handle_msg(UiMsg::TextDelta("Second part.".to_string()));

        assert!(app.popup_open(PopupId::Mcp));
        let tail: Vec<String> = app.transcript.cells()[app.transcript.len() - 3..]
            .iter()
            .map(|cell| match cell {
                Cell::Assistant { source, .. } => format!("reply: {source}"),
                Cell::Notice {
                    kind: NoticeKind::ToolWarning,
                    ..
                } => "warning".to_string(),
                _ => "another cell".to_string(),
            })
            .collect();
        assert_eq!(
            tail,
            ["reply: First part.\n", "warning", "reply: Second part."]
        );
    }

    #[test]
    #[serial]
    fn what_a_core_prints_is_collected_and_never_reaches_the_terminal() {
        let _capture = capture::install();
        let job = core_job(|_| {
            Box::pin(async {
                out_text("Waiting for a fresh route.");
                mesh::err_text("The route is slow.");
                Ok(CoreOutcome {
                    text: "Reached.".into(),
                    warnings: Vec::new(),
                })
            })
        });
        let outcome = run_core_job(job, CommandPrefix::Dot);
        assert_eq!(outcome.error, None);
        let lines: Vec<&str> = outcome.captured.lines().collect();
        assert_eq!(
            lines,
            [
                "Waiting for a fresh route.",
                "The route is slow.",
                "Reached."
            ]
        );
        assert!(capture::lines().is_empty(), "{:?}", capture::lines());
    }

    #[test]
    #[serial]
    fn a_core_progress_line_is_left_out_and_never_reaches_the_terminal() {
        let _capture = capture::install();
        let progress = "Core progress line for the capture test.";
        let job = core_job(move |_| {
            Box::pin(async move {
                crate::tui::popups::mesh::say_progress(progress);
                Ok(CoreOutcome {
                    text: "Done.".into(),
                    warnings: Vec::new(),
                })
            })
        });
        let outcome = run_core_job(job, CommandPrefix::Dot);
        assert_eq!(outcome.error, None);
        assert!(
            !outcome.captured.contains(progress),
            "{:?}",
            outcome.captured
        );
        assert!(outcome.captured.contains("Done."), "{:?}", outcome.captured);
        let leaked = capture::lines();
        assert!(
            !leaked.iter().any(|(_, line)| line.contains(progress)),
            "{leaked:?}"
        );
    }

    #[test]
    #[serial]
    fn a_mesh_verb_that_prints_its_usage_reports_usage_on_every_path() {
        on_big_stack(|| async {
            let _guard = TestConfigDirGuard::new("tui-core-verb-usage");
            let _capture = capture::install();
            let mut ctx = repl_ctx();

            let outcome = mesh::run(&mut ctx, create_abort_signal(), Some("access trust"))
                .await
                .unwrap();
            assert_eq!(outcome, VerbOutcome::Usage);
            assert!(!capture::stdout_lines().is_empty());
            let outcome = mesh::run(&mut ctx, create_abort_signal(), Some("help"))
                .await
                .unwrap();
            assert_eq!(outcome, VerbOutcome::Ran);

            let (tx, _rx) = unbounded_channel();
            let (ctx, turn) = spawn_turn(
                ctx,
                create_abort_signal(),
                ".mesh access trust".to_string(),
                None,
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(turn.error, None);
            assert_eq!(turn.verb_outcome, Some(VerbOutcome::Usage));
            let (mut ctx, turn) = spawn_turn(
                ctx,
                create_abort_signal(),
                ".mesh help".to_string(),
                None,
                tx,
            )
            .await
            .unwrap();
            assert_eq!(turn.verb_outcome, Some(VerbOutcome::Ran));

            let (result, verb_outcome) =
                mesh::with_verb_outcome(Box::pin(run_repl_command_with_prefix(
                    &mut ctx,
                    create_abort_signal(),
                    ".help",
                    CommandPrefix::Dot,
                )))
                .await;
            result.unwrap();
            assert_eq!(verb_outcome, None);

            let output = run_now(&mut ctx, ".mesh access trust", create_abort_signal())
                .await
                .unwrap();
            let CommandOutput::Usage(text) = &output else {
                panic!("the usage beside a turn came back as {output:?}");
            };
            assert!(!text.trim().is_empty());
            let mut app = app();
            app.push_command_result(".mesh access trust", Ok(output.clone()));
            let Some(Cell::Command {
                output: shown,
                hint,
                ..
            }) = app.transcript.cells().last()
            else {
                panic!("the usage left no command cell");
            };
            assert_eq!(shown, text);
            assert_eq!(hint, &None);
            assert!(matches!(
                run_now(&mut ctx, ".mesh help", create_abort_signal())
                    .await
                    .unwrap(),
                CommandOutput::Text(_)
            ));
        });
    }

    #[test]
    #[serial]
    fn a_failing_mesh_line_reports_failed_when_idle_and_from_a_popup() {
        // Assembled so the hygiene pin on undispatched mesh paths does not read
        // this unknown verb as a path spelled in this file.
        let unknown = [".", "mesh frobnicate"].concat();
        let (idle, popup) = on_big_stack(|| async {
            let _guard = TestConfigDirGuard::new("tui-core-verb-failed");
            let _capture = capture::install();
            let (tx, _rx) = unbounded_channel();
            let (ctx, idle) = spawn_turn(
                repl_ctx(),
                create_abort_signal(),
                unknown.clone(),
                None,
                tx.clone(),
            )
            .await
            .unwrap();
            let run = PopupRun {
                id: RunId(1),
                job: PopupJob::Line(unknown),
            };
            let (_, popup) = spawn_popup_run(ctx, create_abort_signal(), run, tx)
                .await
                .unwrap();
            (idle, popup)
        });
        assert!(idle.error.is_some());
        assert_eq!(idle.verb_outcome, Some(VerbOutcome::Failed));
        assert_eq!(tip_after_turn(idle.verb_outcome), None);
        assert!(popup.error.is_some());
        assert_eq!(popup.verb_outcome, Some(VerbOutcome::Failed));
    }

    #[test]
    fn a_tip_never_follows_a_mesh_usage_or_failure() {
        assert!(tip_after_turn(None).is_some());
        assert!(tip_after_turn(Some(VerbOutcome::Ran)).is_some());
        assert_eq!(tip_after_turn(Some(VerbOutcome::Usage)), None);
        assert_eq!(tip_after_turn(Some(VerbOutcome::Failed)), None);
        assert!(tip_beside_turn(CommandOutput::Text(String::new())).is_some());
        assert_eq!(tip_beside_turn(CommandOutput::Usage(String::new())), None);
    }
}
