//! The jobs a pop-up's actions run, and the questions they ask while
//! they run.

pub(crate) use super::kit::BannerKind;

use super::kit::Banner;
use super::{PopupCx, PopupKey, RunResult};
use crate::config::{AppState, RequestContext};
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, Prompter, input_default_text};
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

pub(crate) enum PopupJob {
    /// A REPL command line, run as if it had been typed. It is put in `.`
    /// form before it runs and parsed under the dot prefix, so the
    /// configured prefix never decides whether it is a command.
    Line(String),
    Call(TypedJob),
    Detached(DetachedJob),
}

impl PopupJob {
    /// Why the job cannot start now, if it cannot.
    pub(crate) fn blocked(&self, cx: &PopupCx) -> Option<&'static str> {
        match self {
            Self::Line(_) | Self::Call(_) => stay_blocked(cx),
            Self::Detached(_) => detached_blocked(cx),
        }
    }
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
