//! How a turn reaches the screen: the work task talks to `TuiSink` through
//! the `UiSink` trait and the bus, and every call becomes a `UiMsg` in the
//! UI loop's inbox. A question for the human goes the same way and blocks
//! the asking thread on a std channel until the modal answers.

use super::pager::ChildEntry;
use super::popups::run::RunId;
use super::popups::{PopupData, PopupDetail, PopupId};
use super::run_now::CommandOutput;
use super::runs::RunsMsg;
use crate::client::SseEvent;
use crate::client::oauth::{SignInEvent, SignInUi};
use crate::config::child_sessions::ChildSessionRoot;
use crate::config::notices::NoticeSource;
use crate::config::todo::TodoList;
use crate::config::{AppConfig, RequestContext};
pub(crate) use crate::events::AgentOutcome;
use crate::events::{Event, EventSink, NoticeKind, Origin, OutputStream};
use crate::hooks::HookEvent;
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, Prompter, Reach};
use crate::runs::model::RunRecord;
use crate::turn::UiSink;
use crate::utils::AbortSignal;
use anyhow::Result;
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Everything the UI loop reacts to besides terminal input.
#[derive(Debug)]
pub(crate) enum UiMsg {
    TextDelta(String),
    StreamDone,
    AssistantText(String),
    Notice {
        kind: NoticeKind,
        text: String,
    },
    ToolNarration {
        call_id: String,
        /// The tool and its argument words the line is built from.
        name: String,
        args: Vec<String>,
        line: String,
    },
    ToolOutput {
        call_id: Option<String>,
        bytes: Vec<u8>,
    },
    Busy(Option<String>),
    TurnDivider,
    ThinkingStarted,
    ThinkingStopped,
    /// A completed thinking block's text, shown as the next reply's fold.
    ThinkingText(String),
    UsageUpdated(String),
    /// The tool a `tool.*` hook named, or `None` once it finished.
    ToolRunning(Option<String>),
    /// The root turn's `tool.started` hook: names the call the narration
    /// line opened and carries its arguments.
    ToolStarted {
        call_id: String,
        name: String,
        args: Option<Value>,
    },
    ToolFinished {
        call_id: String,
        ok: bool,
        error: Option<String>,
        duration_ms: Option<u64>,
    },
    /// A child agent's `tool.started` hook. `node` is the graph node the
    /// call runs inside, when the child is a graph agent.
    ChildToolStarted {
        agent_id: String,
        node: Option<String>,
        call_id: String,
        name: String,
        args: Option<Value>,
    },
    ChildToolFinished {
        agent_id: String,
        node: Option<String>,
        call_id: String,
        name: String,
        args: Option<Value>,
        ok: bool,
        error: Option<String>,
        duration_ms: Option<u64>,
    },
    ChildToolOutput {
        agent_id: String,
        node: Option<String>,
        call_id: String,
        chunk: Vec<u8>,
    },
    /// A graph node of a child agent started or ended.
    ChildNode {
        agent_id: String,
        node_id: String,
        node_type: String,
        state: ChildNodeState,
    },
    JobStarted {
        job_id: String,
        tool: String,
    },
    /// `root` is whether the root turn started the job.
    JobFinished {
        job_id: String,
        tool: String,
        ok: bool,
        error: Option<String>,
        root: bool,
    },
    JobCancelled {
        job_id: String,
    },
    /// The parent fields name the spawning agent and are `None` for a
    /// direct child of the root turn.
    AgentStarted {
        agent_id: String,
        name: String,
        session_id: Option<String>,
        parent_agent_id: Option<String>,
        parent_session_id: Option<String>,
    },
    AgentFinished {
        agent_id: String,
        outcome: AgentOutcome,
    },
    TodoUpdated(TodoList),
    /// A queued line the model has just been handed; the transcript
    /// records it where it was read, with the images pasted into it.
    QueuedInputSent(String, Vec<String>),
    Prompt {
        req: Box<PromptRequest>,
        reply: std::sync::mpsc::Sender<PromptAnswer>,
    },
    /// A question a pop-up's action `run` asked; the pop-up that ran it
    /// shows it, or the modal once that pop-up has closed.
    PopupPrompt {
        run: RunId,
        req: Box<PromptRequest>,
        reply: std::sync::mpsc::Sender<PromptAnswer>,
    },
    /// Work that needs the terminal in its normal modes (a shell
    /// passthrough, an editor on a file): the loop releases the screen,
    /// runs it, and takes the screen back.
    LendTerminal(LendJob),
    /// Text `.copy` puts on the clipboard. Fd 1 is a turn's capture pipe,
    /// so the loop copies it over the screen's descriptor as Alt+C does.
    Copy(String),
    /// An OAuth sign-in's step for its pop-up, or the link it asks to copy.
    SignIn(SignInMsg),
    /// What the paste key read off the clipboard, read and saved on a
    /// worker thread; its images are numbered when it lands.
    ClipboardPasted(crate::repl::PreparedPaste),
    /// A resumed session's history, which the REPL prints on `.session`
    /// and `.agent`; the transcript shows it as rows instead.
    History(Vec<ChildEntry>),
    /// A child agent wrote its session file.
    ChildTranscriptFlushed {
        session_id: String,
    },
    /// The running turn settled where its child sessions live.
    ChildSessionRootResolved(Arc<ChildSessionRoot>),
    /// What reading a child's session file for the pager gave.
    ChildLoaded {
        session_id: String,
        /// Which read this is; only the newest one asked for is shown.
        generation: u64,
        result: Result<Vec<super::pager::ChildEntry>, String>,
    },
    /// What loading pop-up `id`'s data gave.
    PopupLoaded {
        id: PopupId,
        /// Which load this is; only the newest one asked for is shown.
        generation: u64,
        result: Result<PopupData, String>,
    },
    /// What loading the detail of the row with `key` in pop-up `id` gave.
    PopupDetailLoaded {
        id: PopupId,
        key: String,
        generation: u64,
        result: Result<PopupDetail, String>,
    },
    /// What cancelling a task from the roster gave: the cancel tool's own
    /// result, or the error that kept it from running.
    TaskCancelled {
        id: String,
        result: Result<Value, String>,
    },
    /// What a command run during a turn on the turn's starting context
    /// left to show, or the error it failed with.
    CommandRan {
        line: String,
        result: Result<CommandOutput, String>,
    },
    /// A mesh notification, already rendered and cleaned, for the notice
    /// store; it leaves nothing in the transcript.
    MeshNotice {
        source: NoticeSource,
        who: String,
        summary: String,
        body: String,
        /// The command that answers it, kept in the dot form; the active
        /// prefix is applied when it is handed to the composer.
        next_step: Option<String>,
    },
    /// What the runs feed or a runs action reports, for the runs screen.
    Runs(RunsMsg),
    /// A step a background run took that may file a notice: the runs feed
    /// sends a queued step only for a run this process submitted.
    RunNotice {
        hook: HookEvent,
        run: Box<RunRecord>,
    },
}

/// The job behind [`UiMsg::LendTerminal`]; its result travels back to
/// the asker inside the closure.
pub(crate) struct LendJob(pub(crate) Box<dyn FnOnce(&super::TtyHandles) + Send>);

impl fmt::Debug for LendJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LendJob")
    }
}

/// Between an OAuth sign-in and the pop-up that draws it.
#[derive(Debug)]
pub(crate) enum SignInMsg {
    /// A step of the sign-in; an `Opened` step brings the way back to it.
    Show(SignInEvent, Option<SignInLink>),
    /// The sign-in link to put on the clipboard, copied over the screen's
    /// descriptor as `Copy` is.
    Copy(String),
}

/// How the sign-in pop-up reaches the flow it draws: where a submitted
/// paste goes, the abort that cancels the flow, and the loop's inbox.
pub(crate) struct SignInLink {
    pub(crate) pastes: UnboundedSender<String>,
    pub(crate) abort: Option<AbortSignal>,
    pub(crate) tx: UnboundedSender<UiMsg>,
}

impl fmt::Debug for SignInLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignInLink")
            .field("cancellable", &self.abort.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildNodeState {
    Started,
    Completed {
        duration_ms: Option<u64>,
        route: Option<String>,
    },
    Failed {
        error: String,
    },
}

/// The UI's sink: forwards every call to the UI loop's inbox. Also a bus
/// subscriber for the events that reach the UI only through the bus.
pub(crate) struct TuiSink {
    tx: UnboundedSender<UiMsg>,
}

impl TuiSink {
    pub(crate) fn new(tx: UnboundedSender<UiMsg>) -> Self {
        Self { tx }
    }

    fn send(&self, msg: UiMsg) {
        // The loop has gone away only during teardown, when nothing is
        // left to draw the message.
        let _ = self.tx.send(msg);
    }
}

impl UiSink for TuiSink {
    fn assistant_text(&self, _app: &AppConfig, text: &str) -> Result<()> {
        self.send(UiMsg::AssistantText(text.to_string()));
        Ok(())
    }

    fn stream<'a>(
        &'a self,
        _app: &'a AppConfig,
        mut rx: UnboundedReceiver<SseEvent>,
        abort: AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                if abort.aborted() {
                    break;
                }
                match rx.recv().await {
                    Some(SseEvent::Text(text)) => self.send(UiMsg::TextDelta(text)),
                    Some(SseEvent::Done) | None => break,
                }
            }
            self.send(UiMsg::StreamDone);
            Ok(())
        })
    }

    fn notice(&self, kind: NoticeKind, text: &str) {
        // Emitters paint notices for the line-oriented REPL (red error
        // text, a leading newline for spacing); the cell renders them as
        // plain styled lines.
        self.send(UiMsg::Notice {
            kind,
            text: super::render::plain_text(text)
                .trim_matches('\n')
                .to_string(),
        });
    }

    fn tool_narration(
        &self,
        call_id: &str,
        cmd_name: &str,
        cmd_args: &[String],
        json_data: &Value,
    ) {
        self.send(UiMsg::ToolNarration {
            call_id: call_id.to_string(),
            name: cmd_name.to_string(),
            args: cmd_args.to_vec(),
            line: crate::function::format_call_log(cmd_name, cmd_args, json_data),
        });
    }

    fn tool_output(
        &self,
        call_id: Option<&str>,
        _stream: OutputStream,
        depth: usize,
        chunk: &[u8],
    ) {
        // A child agent's tool output stays out of the root transcript, as
        // it stays off the REPL's terminal; its cell would otherwise split
        // the live reply.
        if depth > 0 {
            return;
        }
        self.send(UiMsg::ToolOutput {
            call_id: call_id.map(str::to_string),
            bytes: chunk.to_vec(),
        });
    }

    fn busy(&self, message: Option<&str>) {
        self.send(UiMsg::Busy(message.map(str::to_string)));
    }

    fn turn_divider(&self) {
        self.send(UiMsg::TurnDivider);
    }
}

/// A string from an engine event, made safe to draw: it lands on the status
/// row or a transcript row, and a tool's text is its own. It is cut to the
/// length a hook's environment value gets, so a long error stays a bounded
/// row.
fn plain(text: &str) -> String {
    super::render::plain_text(crate::hooks::truncate_env_value(text))
}

fn plain_opt(text: &Option<String>) -> Option<String> {
    text.as_deref().map(plain)
}

/// Only the root turn's own tools and thinking drive the status row; a
/// child agent's tool or reasoning starting or finishing says nothing
/// about what the root is doing. A detached origin (no agent, depth 0)
/// counts as root: it is what a publisher without a request context has.
fn is_root(origin: &Origin) -> bool {
    origin.agent_id.is_none() && origin.depth == 0
}

fn tool_args(args: &str) -> Option<Value> {
    serde_json::from_str(args).ok()
}

impl EventSink for TuiSink {
    fn on_event(&self, event: &Event) {
        match event {
            Event::ThinkingStarted { origin } if is_root(origin) => {
                self.send(UiMsg::ThinkingStarted)
            }
            Event::ThinkingStopped { origin } if is_root(origin) => {
                self.send(UiMsg::ThinkingStopped)
            }
            Event::ThinkingText { text, origin } if is_root(origin) => {
                self.send(UiMsg::ThinkingText(text.clone()))
            }
            Event::UsageUpdated { right_prompt, .. } => {
                self.send(UiMsg::UsageUpdated(right_prompt.clone()))
            }
            Event::ToolStarted {
                origin,
                name,
                call_id,
                args,
            } if is_root(origin) => {
                self.send(UiMsg::ToolRunning(Some(plain(name))));
                self.send(UiMsg::ToolStarted {
                    call_id: plain(call_id),
                    name: plain(name),
                    args: tool_args(args),
                });
            }
            Event::ToolStarted {
                origin:
                    Origin {
                        agent_id: Some(agent_id),
                        node,
                        ..
                    },
                name,
                call_id,
                args,
            } => self.send(UiMsg::ChildToolStarted {
                agent_id: agent_id.clone(),
                node: node.clone(),
                call_id: plain(call_id),
                name: plain(name),
                args: tool_args(args),
            }),
            Event::ToolFinished {
                origin,
                call_id,
                duration_ms,
                error,
                ..
            } if is_root(origin) => {
                self.send(UiMsg::ToolRunning(None));
                self.send(UiMsg::ToolFinished {
                    call_id: plain(call_id),
                    ok: error.is_none(),
                    error: plain_opt(error),
                    duration_ms: *duration_ms,
                });
            }
            Event::ToolFinished {
                origin:
                    Origin {
                        agent_id: Some(agent_id),
                        node,
                        ..
                    },
                name,
                call_id,
                args,
                duration_ms,
                error,
            } => self.send(UiMsg::ChildToolFinished {
                agent_id: agent_id.clone(),
                node: node.clone(),
                call_id: plain(call_id),
                name: plain(name),
                args: args.as_deref().and_then(tool_args),
                ok: error.is_none(),
                error: plain_opt(error),
                duration_ms: *duration_ms,
            }),
            // The root's own output reaches the transcript through
            // `tool_output`; only a child's is taken from the bus.
            Event::ToolOutputChunk {
                call_id,
                bytes,
                origin:
                    Origin {
                        agent_id: Some(agent_id),
                        node,
                        ..
                    },
                ..
            } => self.send(UiMsg::ChildToolOutput {
                agent_id: agent_id.clone(),
                node: node.clone(),
                call_id: call_id.clone(),
                chunk: bytes.clone(),
            }),
            Event::NodeStarted {
                origin:
                    Origin {
                        agent_id: Some(agent_id),
                        ..
                    },
                node_id,
                node_type,
            } => self.send(UiMsg::ChildNode {
                agent_id: agent_id.clone(),
                node_id: plain(node_id),
                node_type: plain(node_type),
                state: ChildNodeState::Started,
            }),
            Event::NodeFinished {
                origin:
                    Origin {
                        agent_id: Some(agent_id),
                        ..
                    },
                node_id,
                node_type,
                duration_ms,
                route,
                error,
            } => self.send(UiMsg::ChildNode {
                agent_id: agent_id.clone(),
                node_id: plain(node_id),
                node_type: plain(node_type),
                state: match error {
                    Some(error) => ChildNodeState::Failed {
                        error: plain(error),
                    },
                    None => ChildNodeState::Completed {
                        duration_ms: Some(*duration_ms),
                        route: plain_opt(route),
                    },
                },
            }),
            Event::JobStarted {
                origin,
                job_id,
                tool,
            } if is_root(origin) => self.send(UiMsg::JobStarted {
                job_id: plain(job_id),
                tool: plain(tool),
            }),
            // A job's end and cancel are matched by id from any origin: a
            // job a child started can still end on a row the root shows.
            Event::JobFinished {
                origin,
                job_id,
                tool,
                ok,
                error,
            } => self.send(UiMsg::JobFinished {
                job_id: plain(job_id),
                tool: plain(tool),
                ok: *ok,
                error: plain_opt(error),
                root: is_root(origin),
            }),
            Event::JobCancelled { job_id, .. } => self.send(UiMsg::JobCancelled {
                job_id: job_id.clone(),
            }),
            // `agent.started` is fired with the child's own context, so any
            // spawned agent arrives at depth one or more; depth zero is the
            // root turn's own agent, which the transcript does not list.
            Event::AgentStarted {
                origin,
                agent_id,
                name,
                session_id,
                parent_agent_id,
                parent_session_id,
            } if origin.depth >= 1 => self.send(UiMsg::AgentStarted {
                agent_id: plain(agent_id),
                name: plain_opt(name).unwrap_or_default(),
                session_id: plain_opt(session_id),
                parent_agent_id: plain_opt(parent_agent_id),
                parent_session_id: plain_opt(parent_session_id),
            }),
            Event::AgentFinished {
                agent_id, outcome, ..
            } => self.send(UiMsg::AgentFinished {
                agent_id: plain(agent_id),
                outcome: match outcome {
                    AgentOutcome::Failed(error) => AgentOutcome::Failed(plain(error)),
                    other => other.clone(),
                },
            }),
            Event::TodoUpdated { list } => self.send(UiMsg::TodoUpdated(list.clone())),
            Event::QueuedInputSent { text, images } => {
                self.send(UiMsg::QueuedInputSent(text.clone(), images.clone()))
            }
            Event::ChildTranscriptFlushed { session_id } => {
                self.send(UiMsg::ChildTranscriptFlushed {
                    session_id: session_id.clone(),
                })
            }
            Event::ChildSessionRootResolved { root } => {
                self.send(UiMsg::ChildSessionRootResolved(Arc::clone(root)))
            }
            _ => {}
        }
    }
}

/// What a question gets when nobody is left to answer it. Every yes/no
/// question is answered no, whatever default the asker supplied: a
/// tool's default is the tool's choice, not the human's, and even
/// coyote's own opt-in confirms must not be granted by an absence. The
/// save-on-exit question defaults to no anyway, so a teardown with a
/// dirty session still completes, the way the REPL's default signal
/// disposition would have dropped it. Every other kind is cancelled.
pub(crate) fn unattended_answer(req: &PromptRequest) -> PromptAnswer {
    match req.action {
        PromptAction::Confirm => PromptAnswer::Confirmed(false),
        _ => PromptAnswer::Cancelled,
    }
}

/// Asks the human through the UI loop and blocks until the modal answers.
/// Synchronous by contract: the asking code sits on a work task or inside
/// a blocking tool, never on the UI loop itself.
pub(crate) struct TuiPrompter {
    tx: UnboundedSender<UiMsg>,
    /// Set once the UI is going away without a human to ask: every prompt
    /// gets its [`unattended_answer`] at once.
    auto_cancel: Arc<AtomicBool>,
    /// What a sign-in's cancel trips: the abort the loop's turns and
    /// pop-up runs share.
    abort: Option<AbortSignal>,
    /// The pastes of the sign-in shown last, until its flow takes them.
    pastes: Mutex<Option<UnboundedReceiver<String>>>,
}

impl TuiPrompter {
    pub(crate) fn new(tx: UnboundedSender<UiMsg>, auto_cancel: Arc<AtomicBool>) -> Self {
        Self {
            tx,
            auto_cancel,
            abort: None,
            pastes: Mutex::new(None),
        }
    }

    pub(crate) fn with_abort(mut self, abort: AbortSignal) -> Self {
        self.abort = Some(abort);
        self
    }
}

impl fmt::Debug for TuiPrompter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TuiPrompter")
            .field("auto_cancel", &self.auto_cancel.load(Ordering::SeqCst))
            .finish()
    }
}

impl Prompter for TuiPrompter {
    fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
        if self.auto_cancel.load(Ordering::SeqCst) {
            return Ok(unattended_answer(&req));
        }
        let unattended = unattended_answer(&req);
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let msg = UiMsg::Prompt {
            req: Box::new(req),
            reply: reply_tx,
        };
        if self.tx.send(msg).is_err() {
            return Ok(unattended);
        }
        Ok(reply_rx.recv().unwrap_or(unattended))
    }

    fn sign_in_ui(&self) -> Option<&dyn SignInUi> {
        Some(self)
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SignInUi for TuiPrompter {
    fn show(&self, event: SignInEvent) {
        let link = matches!(event, SignInEvent::Opened { .. }).then(|| {
            let (pastes, received) = unbounded_channel();
            *self.pastes.lock().unwrap_or_else(PoisonError::into_inner) = Some(received);
            SignInLink {
                pastes,
                abort: self.abort.clone(),
                tx: self.tx.clone(),
            }
        });
        // The loop has gone away only during teardown, when nothing is
        // left to draw the sign-in.
        let _ = self.tx.send(UiMsg::SignIn(SignInMsg::Show(event, link)));
    }

    fn pastes(&self) -> UnboundedReceiver<String> {
        self.pastes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| unbounded_channel().1)
    }
}

/// Asks a pop-up action's questions in the pop-up that ran it, which
/// the modal would close. Everything else is the seated prompter's.
pub(crate) struct PopupPrompter {
    run: RunId,
    tx: UnboundedSender<UiMsg>,
    seated: Arc<dyn Prompter>,
}

impl PopupPrompter {
    /// A pop-up prompter for `run` that hands everything but its
    /// questions to `seated`.
    pub(crate) fn new(run: RunId, tx: UnboundedSender<UiMsg>, seated: Arc<dyn Prompter>) -> Self {
        Self { run, tx, seated }
    }

    /// Seats a pop-up prompter for `run` on `ctx` until the guard drops,
    /// which puts back the prompter it wrapped.
    pub(crate) fn seat(
        ctx: &mut RequestContext,
        run: RunId,
        tx: UnboundedSender<UiMsg>,
    ) -> SeatedPopupPrompter<'_> {
        let seated = Arc::clone(&ctx.prompter);
        ctx.prompter = Arc::new(Self::new(run, tx, Arc::clone(&seated)));
        SeatedPopupPrompter { ctx, seated }
    }
}

impl fmt::Debug for PopupPrompter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PopupPrompter")
            .field("run", &self.run)
            .field("seated", &self.seated)
            .finish()
    }
}

impl Prompter for PopupPrompter {
    fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
        let unattended = unattended_answer(&req);
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let msg = UiMsg::PopupPrompt {
            run: self.run,
            req: Box::new(req),
            reply: reply_tx,
        };
        if self.tx.send(msg).is_err() {
            return Ok(unattended);
        }
        Ok(reply_rx.recv().unwrap_or(unattended))
    }

    fn reach(&self) -> Reach {
        self.seated.reach()
    }

    fn sign_in_ui(&self) -> Option<&dyn SignInUi> {
        self.seated.sign_in_ui()
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The context with a [`PopupPrompter`] seated on it.
pub(crate) struct SeatedPopupPrompter<'a> {
    ctx: &'a mut RequestContext,
    seated: Arc<dyn Prompter>,
}

impl Deref for SeatedPopupPrompter<'_> {
    type Target = RequestContext;

    fn deref(&self) -> &RequestContext {
        self.ctx
    }
}

impl DerefMut for SeatedPopupPrompter<'_> {
    fn deref_mut(&mut self) -> &mut RequestContext {
        self.ctx
    }
}

impl Drop for SeatedPopupPrompter<'_> {
    fn drop(&mut self) {
        self.ctx.prompter = Arc::clone(&self.seated);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::todo::TodoItem;
    use tokio::sync::mpsc::unbounded_channel;

    fn tool_started(name: &str, call_id: &str, args: &str, origin: Origin) -> Event {
        Event::ToolStarted {
            origin,
            name: name.to_string(),
            call_id: call_id.to_string(),
            args: args.to_string(),
        }
    }

    fn tool_finished(
        call_id: &str,
        duration_ms: Option<u64>,
        error: Option<&str>,
        origin: Origin,
    ) -> Event {
        Event::ToolFinished {
            origin,
            name: String::new(),
            call_id: call_id.to_string(),
            args: None,
            duration_ms,
            error: error.map(str::to_string),
        }
    }

    fn node_finished(
        node_id: &str,
        node_type: &str,
        duration_ms: u64,
        route: Option<&str>,
        error: Option<&str>,
    ) -> Event {
        Event::NodeFinished {
            origin: graph_child(Some(node_id)),
            node_id: node_id.to_string(),
            node_type: node_type.to_string(),
            duration_ms,
            route: route.map(str::to_string),
            error: error.map(str::to_string),
        }
    }

    fn job_finished(job_id: &str, error: Option<&str>, origin: Origin) -> Event {
        Event::JobFinished {
            origin,
            job_id: job_id.to_string(),
            tool: "execute_command".to_string(),
            ok: error.is_none(),
            error: error.map(str::to_string),
        }
    }

    fn agent_finished(agent_id: &str, outcome: AgentOutcome, origin: Origin) -> Event {
        Event::AgentFinished {
            origin,
            agent_id: agent_id.to_string(),
            name: None,
            session_id: None,
            outcome,
        }
    }

    fn sink() -> (TuiSink, UnboundedReceiver<UiMsg>) {
        let (tx, rx) = unbounded_channel();
        (TuiSink::new(tx), rx)
    }

    fn drain(rx: &mut UnboundedReceiver<UiMsg>) -> Vec<UiMsg> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            out.push(msg);
        }
        out
    }

    /// The root's tool hooks reach the transcript as a start carrying the
    /// call id and parsed arguments, and an end carrying the outcome;
    /// the status row's message comes first, as before.
    #[test]
    fn root_tool_hooks_become_tool_started_and_finished() {
        let (sink, mut rx) = sink();
        sink.on_event(&tool_started(
            "job__check",
            "call-7",
            r#"{"id":"job_1a2b"}"#,
            Origin::detached(),
        ));
        let msgs = drain(&mut rx);
        assert!(matches!(&msgs[0], UiMsg::ToolRunning(Some(name)) if name == "job__check"));
        assert!(matches!(
            &msgs[1],
            UiMsg::ToolStarted { call_id, name, args: Some(args) }
                if call_id == "call-7" && name == "job__check" && args["id"] == "job_1a2b"
        ));
        assert_eq!(msgs.len(), 2);

        sink.on_event(&tool_finished(
            "call-7",
            Some(1200),
            None,
            Origin::detached(),
        ));
        sink.on_event(&tool_finished(
            "call-8",
            None,
            Some("exit 2"),
            Origin::detached(),
        ));
        let msgs = drain(&mut rx);
        assert!(matches!(&msgs[0], UiMsg::ToolRunning(None)));
        assert!(matches!(
            &msgs[1],
            UiMsg::ToolFinished { call_id, ok: true, error: None, duration_ms: Some(1200) }
                if call_id == "call-7"
        ));
        assert!(matches!(&msgs[2], UiMsg::ToolRunning(None)));
        assert!(matches!(
            &msgs[3],
            UiMsg::ToolFinished { call_id, ok: false, error: Some(error), duration_ms: None }
                if call_id == "call-8" && error == "exit 2"
        ));
        assert_eq!(msgs.len(), 4);

        // A child's tool hooks stay off the root transcript and the
        // status row; they reach the child's own thread instead.
        sink.on_event(&tool_started(
            "fs_read",
            "",
            "{}",
            Origin {
                agent_id: Some("agent_1".to_string()),
                depth: 1,
                node: None,
            },
        ));
        let msgs = drain(&mut rx);
        assert!(
            matches!(&msgs[..], [UiMsg::ChildToolStarted { .. }]),
            "{msgs:?}"
        );
    }

    fn graph_child(node: Option<&str>) -> Origin {
        Origin {
            agent_id: Some("agent_graph_9f8e".to_string()),
            depth: 1,
            node: node.map(str::to_string),
        }
    }

    /// A child's tool hooks become the child's own start and end, naming
    /// the agent and the graph node, and never touch the status row.
    #[test]
    fn child_tool_hooks_become_child_tool_messages() {
        let (sink, mut rx) = sink();
        sink.on_event(&tool_started(
            "fs_read",
            "call-c1",
            r#"{"path":"a.rs"}"#,
            graph_child(Some("plan")),
        ));
        sink.on_event(&tool_finished(
            "call-c1",
            Some(40),
            Some("missing"),
            graph_child(Some("plan")),
        ));
        sink.on_event(&tool_finished("call-c2", None, None, graph_child(None)));
        let msgs = drain(&mut rx);
        assert!(
            !msgs.iter().any(|msg| matches!(msg, UiMsg::ToolRunning(_))),
            "{msgs:?}"
        );
        assert!(matches!(
            &msgs[0],
            UiMsg::ChildToolStarted { agent_id, node: Some(node), call_id, name, args: Some(args) }
                if agent_id == "agent_graph_9f8e" && node == "plan" && call_id == "call-c1"
                    && name == "fs_read" && args["path"] == "a.rs"
        ));
        assert!(matches!(
            &msgs[1],
            UiMsg::ChildToolFinished {
                agent_id, node: Some(node), call_id, ok: false, error: Some(error), duration_ms: Some(40), ..
            } if agent_id == "agent_graph_9f8e" && node == "plan" && call_id == "call-c1" && error == "missing"
        ));
        assert!(matches!(
            &msgs[2],
            UiMsg::ChildToolFinished { node: None, call_id, ok: true, error: None, .. }
                if call_id == "call-c2"
        ));
        assert_eq!(msgs.len(), 3);
    }

    /// A child's graph node hooks carry its state; the root's own graph
    /// nodes have no child thread to go to.
    #[test]
    fn child_node_hooks_become_child_node_messages() {
        let (sink, mut rx) = sink();
        sink.on_event(&Event::NodeStarted {
            origin: graph_child(Some("plan")),
            node_id: "plan".to_string(),
            node_type: "llm".to_string(),
        });
        sink.on_event(&node_finished("plan", "llm", 1500, Some("build"), None));
        sink.on_event(&node_finished("build", "script", 20, None, Some("exit 3")));
        sink.on_event(&Event::NodeStarted {
            origin: Origin {
                node: Some("root-node".to_string()),
                ..Origin::detached()
            },
            node_id: "root-node".to_string(),
            node_type: "llm".to_string(),
        });
        let msgs = drain(&mut rx);
        assert!(matches!(
            &msgs[0],
            UiMsg::ChildNode { agent_id, node_id, node_type, state: ChildNodeState::Started }
                if agent_id == "agent_graph_9f8e" && node_id == "plan" && node_type == "llm"
        ));
        assert!(matches!(
            &msgs[1],
            UiMsg::ChildNode {
                node_id,
                state: ChildNodeState::Completed { duration_ms: Some(1500), route: Some(route) },
                ..
            } if node_id == "plan" && route == "build"
        ));
        assert!(matches!(
            &msgs[2],
            UiMsg::ChildNode { node_id, state: ChildNodeState::Failed { error }, .. }
                if node_id == "build" && error == "exit 3"
        ));
        assert_eq!(msgs.len(), 3);
    }

    /// A child's tool output reaches its thread from the bus; the root's
    /// arrives through `tool_output` alone, so the bus copy is dropped.
    #[test]
    fn only_a_childs_output_chunk_is_forwarded_from_the_bus() {
        let (sink, mut rx) = sink();
        let chunk = |origin: Origin| Event::ToolOutputChunk {
            call_id: "call-o1".to_string(),
            stream: OutputStream::Stdout,
            bytes: b"line\n".to_vec(),
            origin,
        };
        sink.on_event(&chunk(Origin::detached()));
        assert!(drain(&mut rx).is_empty());
        sink.on_event(&chunk(graph_child(Some("plan"))));
        let msgs = drain(&mut rx);
        assert!(matches!(
            &msgs[..],
            [UiMsg::ChildToolOutput { agent_id, node, call_id, chunk }]
                if agent_id == "agent_graph_9f8e"
                    && node.as_deref() == Some("plan")
                    && call_id == "call-o1"
                    && chunk == b"line\n"
        ));
    }

    /// A job's start reaches the transcript only from the root; its end
    /// and a cancel reach it whatever their origin.
    #[test]
    fn job_hooks_and_cancellation_reach_the_transcript() {
        let (sink, mut rx) = sink();
        let child = Origin {
            agent_id: Some("agent_1".to_string()),
            depth: 1,
            node: None,
        };
        sink.on_event(&Event::JobStarted {
            origin: Origin::detached(),
            job_id: "job_1a2b".to_string(),
            tool: "execute_command".to_string(),
        });
        sink.on_event(&Event::JobStarted {
            origin: child.clone(),
            job_id: "job_child".to_string(),
            tool: String::new(),
        });
        sink.on_event(&job_finished(
            "job_1a2b",
            Some("exit 1"),
            Origin::detached(),
        ));
        sink.on_event(&job_finished("job_3c4d", None, child.clone()));
        sink.on_event(&Event::JobCancelled {
            job_id: "job_5e6f".to_string(),
            origin: child,
        });
        let msgs = drain(&mut rx);
        assert!(matches!(
            &msgs[0],
            UiMsg::JobStarted { job_id, tool } if job_id == "job_1a2b" && tool == "execute_command"
        ));
        assert!(matches!(
            &msgs[1],
            UiMsg::JobFinished { job_id, tool, ok: false, error: Some(error), root: true }
                if job_id == "job_1a2b" && tool == "execute_command" && error == "exit 1"
        ));
        assert!(matches!(
            &msgs[2],
            UiMsg::JobFinished { job_id, ok: true, error: None, root: false, .. } if job_id == "job_3c4d"
        ));
        assert!(matches!(&msgs[3], UiMsg::JobCancelled { job_id } if job_id == "job_5e6f"));
        assert_eq!(msgs.len(), 4);
    }

    #[test]
    fn a_long_tool_or_job_error_reaches_the_transcript_cut_to_the_hook_value_length() {
        let (sink, mut rx) = sink();
        let long = "e".repeat(3000);
        let cut = crate::hooks::truncate_env_value(&long);
        assert!(cut.len() < long.len());

        sink.on_event(&tool_finished(
            "call-long",
            None,
            Some(&long),
            Origin::detached(),
        ));
        sink.on_event(&job_finished("job_long", Some(&long), Origin::detached()));
        let errors: Vec<String> = drain(&mut rx)
            .into_iter()
            .filter_map(|msg| match msg {
                UiMsg::ToolFinished { error, .. } | UiMsg::JobFinished { error, .. } => error,
                _ => None,
            })
            .collect();
        assert_eq!(errors, vec![cut.to_string(), cut.to_string()]);
    }

    /// `agent.started` fires with the child's context, so every spawned
    /// agent arrives at depth one or more with its spawner named; the root
    /// turn's own agent at depth zero is dropped. An agent's end is
    /// matched by id whatever its depth.
    #[test]
    fn agent_hooks_reach_the_transcript_at_any_spawn_depth() {
        let (sink, mut rx) = sink();
        let child = |depth: usize| Origin {
            agent_id: Some("agent_coder_1a2b".to_string()),
            depth,
            node: None,
        };
        let started = |origin: Origin, agent_id: &str, parent: Option<&str>| Event::AgentStarted {
            origin,
            agent_id: agent_id.to_string(),
            name: Some("coder".to_string()),
            session_id: Some(format!("sess_{agent_id}")),
            parent_agent_id: parent.map(str::to_string),
            parent_session_id: parent.map(|parent| format!("sess_{parent}")),
        };
        sink.on_event(&started(child(0), "top_coder", None));
        sink.on_event(&started(Origin::detached(), "agent_coder_1a2b", None));
        assert!(drain(&mut rx).is_empty());
        sink.on_event(&started(child(1), "agent_coder_1a2b", None));
        sink.on_event(&started(child(2), "agent_grand", Some("agent_coder_1a2b")));
        sink.on_event(&started(child(3), "agent_great", Some("agent_grand")));
        sink.on_event(&agent_finished(
            "agent_coder_1a2b",
            AgentOutcome::Failed("boom".to_string()),
            child(1),
        ));
        sink.on_event(&agent_finished(
            "agent_b",
            AgentOutcome::Interrupted,
            child(2),
        ));
        sink.on_event(&agent_finished(
            "agent_c",
            AgentOutcome::Completed,
            Origin::detached(),
        ));
        let msgs = drain(&mut rx);
        assert!(matches!(
            &msgs[0],
            UiMsg::AgentStarted {
                agent_id,
                name,
                session_id: Some(session_id),
                parent_agent_id: None,
                parent_session_id: None,
            } if agent_id == "agent_coder_1a2b" && name == "coder" && session_id == "sess_agent_coder_1a2b"
        ));
        assert!(matches!(
            &msgs[1],
            UiMsg::AgentStarted {
                agent_id,
                parent_agent_id: Some(parent),
                parent_session_id: Some(parent_session),
                ..
            } if agent_id == "agent_grand"
                && parent == "agent_coder_1a2b"
                && parent_session == "sess_agent_coder_1a2b"
        ));
        assert!(matches!(
            &msgs[2],
            UiMsg::AgentStarted {
                agent_id,
                parent_agent_id: Some(parent),
                parent_session_id: Some(parent_session),
                ..
            } if agent_id == "agent_great" && parent == "agent_grand" && parent_session == "sess_agent_grand"
        ));
        assert!(matches!(
            &msgs[3],
            UiMsg::AgentFinished { agent_id, outcome: AgentOutcome::Failed(error) }
                if agent_id == "agent_coder_1a2b" && error == "boom"
        ));
        assert!(matches!(
            &msgs[4],
            UiMsg::AgentFinished { agent_id, outcome: AgentOutcome::Interrupted } if agent_id == "agent_b"
        ));
        assert!(matches!(
            &msgs[5],
            UiMsg::AgentFinished { agent_id, outcome: AgentOutcome::Completed } if agent_id == "agent_c"
        ));
        assert_eq!(msgs.len(), 6);
    }

    #[test]
    fn todo_updates_reach_the_panel() {
        let (sink, mut rx) = sink();
        let list = TodoList {
            goal: "ship it".to_string(),
            todos: vec![TodoItem {
                id: 1,
                desc: "write the test".to_string(),
                ..Default::default()
            }],
        };
        sink.on_event(&Event::TodoUpdated { list: list.clone() });
        assert!(matches!(rx.try_recv(), Ok(UiMsg::TodoUpdated(got)) if got == list));
    }

    /// Queueing a line is the composer's own doing and already on screen;
    /// only the line's hand-over to the model is forwarded.
    #[test]
    fn a_sent_queued_line_reaches_the_transcript_but_a_queued_one_does_not() {
        let (sink, mut rx) = sink();
        sink.on_event(&Event::QueuedInput {
            text: "later".to_string(),
        });
        sink.on_event(&Event::QueuedInputSent {
            text: "later".to_string(),
            images: vec!["/tmp/a.png".to_string()],
        });
        assert!(
            matches!(rx.try_recv(), Ok(UiMsg::QueuedInputSent(text, images)) if text == "later" && images == ["/tmp/a.png"])
        );
        assert!(rx.try_recv().is_err());
    }

    fn popup_ctx() -> RequestContext {
        RequestContext::new(
            Arc::new(crate::config::AppState::test_default()),
            crate::config::WorkingMode::Repl,
        )
    }

    fn popup_confirm() -> PromptRequest {
        PromptRequest::new(PromptAction::Confirm, "Remove 'docs'?", Origin::detached())
    }

    /// While seated, a question goes to the loop as the run's own
    /// question and gets the answer the pop-up sends back; dropping the
    /// guard puts the wrapped prompter back.
    #[test]
    fn a_seated_popup_prompter_asks_for_its_run_and_restores_the_prompter() {
        let mut ctx = popup_ctx();
        let (seated_tx, _seated_rx) = unbounded_channel();
        let original: Arc<dyn Prompter> = Arc::new(TuiPrompter::new(
            seated_tx,
            Arc::new(AtomicBool::new(false)),
        ));
        ctx.prompter = Arc::clone(&original);
        let (tx, mut rx) = unbounded_channel();
        {
            let seated = PopupPrompter::seat(&mut ctx, RunId(7), tx);
            assert!(seated.prompter.as_any().is::<PopupPrompter>());
            let prompter = Arc::clone(&seated.prompter);
            let asker = std::thread::spawn(move || prompter.prompt(popup_confirm()));
            let Some(UiMsg::PopupPrompt { run, req, reply }) = rx.blocking_recv() else {
                panic!("the question did not reach the loop as the run's own");
            };
            assert_eq!(run, RunId(7));
            assert_eq!(req.question, "Remove 'docs'?");
            reply.send(PromptAnswer::Confirmed(true)).unwrap();
            assert_eq!(
                asker.join().unwrap().unwrap(),
                PromptAnswer::Confirmed(true)
            );
        }
        assert!(Arc::ptr_eq(&ctx.prompter, &original));
    }

    /// With the loop gone, a question gets its unattended answer at once.
    #[test]
    fn a_popup_prompter_with_no_loop_answers_unattended() {
        let mut ctx = popup_ctx();
        let (tx, rx) = unbounded_channel();
        drop(rx);
        let seated = PopupPrompter::seat(&mut ctx, RunId(1), tx);
        assert_eq!(
            seated.prompter.prompt(popup_confirm()).unwrap(),
            PromptAnswer::Confirmed(false)
        );
    }

    #[derive(Debug)]
    struct HeadlessSignIn;

    impl SignInUi for HeadlessSignIn {
        fn show(&self, _event: crate::client::oauth::SignInEvent) {}

        fn pastes(&self) -> UnboundedReceiver<String> {
            unbounded_channel().1
        }
    }

    impl Prompter for HeadlessSignIn {
        fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
            Ok(unattended_answer(&req))
        }

        fn reach(&self) -> Reach {
            Reach::Headless
        }

        fn sign_in_ui(&self) -> Option<&dyn SignInUi> {
            Some(self)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Reach and the sign-in front end are the wrapped prompter's.
    #[test]
    fn a_popup_prompter_passes_reach_and_sign_in_through() {
        let mut ctx = popup_ctx();
        ctx.prompter = Arc::new(HeadlessSignIn);
        let (tx, _rx) = unbounded_channel();
        let seated = PopupPrompter::seat(&mut ctx, RunId(2), tx);
        assert_eq!(seated.prompter.reach(), Reach::Headless);
        assert!(seated.prompter.sign_in_ui().is_some());
    }
}
