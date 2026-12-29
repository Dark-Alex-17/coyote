use super::cells::{Cell, LineCache, ToolStatus};
use super::command_hints::command_hint;
use super::mesh_host::MeshHost;
use super::pager::Pager;
use super::popups::run::{CoreJob, DetachedJob, EXITING, PopupJob, PopupRun, RunId};
use super::popups::{self, PopupData, PopupDetail, PopupId};
use super::redirect::FdRedirect;
use super::rewind::{is_undo, rewind_barrier, undo_opener};
use super::roster::{RosterRow, RosterSources};
use super::run_now::{CommandOutput, run_now};
use super::sink::{PopupPrompter, UiMsg};
use super::thread_tree::{ThreadNode, ThreadTree};
use super::threads::Threads;
use super::{
    App, CONTROL_TASK_WAIT, Overlay, TOOL_OUTPUT_TAIL, TurnStatus, cells, pager, printed_lines,
    render,
};
use crate::config::child_sessions::{ChildMeta, ChildSessionRoot, ChildStatus};
use crate::config::{AppState, CommandPrefix, RequestContext, SteerTurn, publish_mesh_snapshot};
use crate::events::NoticeKind;
use crate::mesh::snapshot::TurnState;
use crate::prompt::Prompter;
use crate::repl::mesh::{CoreCx, VerbOutcome, capture_core, with_verb_outcome};
use crate::repl::{EXIT_CANCEL_WAIT, ask, is_shell_line, run_repl_command_with_prefix};
use crate::supervisor::{Supervisor, TaskKind, TaskRow, TaskRowStatus};
use crate::utils::process::ProcessStamp;
use crate::utils::{AbortSignal, wait_abort_signal};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::{JoinHandle, JoinSet};

/// Test-only harness hook: when set to `1`, a turn's work task sleeps
/// past `EXIT_CANCEL_WAIT` after the turn is done, ignoring the abort,
/// so a pty test can check the bounded exit path that leaves a turn
/// behind. Debug builds only; a release binary ignores it.
#[cfg(debug_assertions)]
const STUBBORN_TURN_ENV: &str = "COYOTE_TUI_STUBBORN_TURN";

/// Test-only harness hook: when set to `1`, the exit work panics once its
/// output is captured, so a pty test can check the panic's message
/// reaches the restored terminal. Debug builds only; a release binary
/// ignores it.
#[cfg(debug_assertions)]
const PANIC_AT_EXIT_ENV: &str = "COYOTE_TUI_PANIC_AT_EXIT";

/// What one line produced on the work task.
#[derive(Debug, Default)]
pub(crate) struct TurnOutcome {
    /// `run_repl_command` asked to leave (`.exit`).
    pub(crate) exit: bool,
    pub(crate) error: Option<String>,
    /// Everything the turn printed to fds 1 and 2.
    pub(crate) captured: String,
    /// What the `.mesh` line it ran came to; `None` for any other line.
    pub(crate) verb_outcome: Option<VerbOutcome>,
    /// A mesh core's warnings, rendered, shown apart from its output.
    pub(crate) warnings: Vec<String>,
}

pub(super) fn late_output(tx: UnboundedSender<UiMsg>) -> impl Fn(String) + Send + 'static {
    move |text| {
        let _ = tx.send(UiMsg::Notice {
            kind: NoticeKind::Routing,
            text: render::plain_text(&text),
        });
    }
}

/// Drives a work-task future to completion on a blocking-pool thread.
/// The returned handle joins like a `tokio::spawn` one, but the future
/// may block its thread freely; see [`spawn_turn`] for why it must.
pub(super) fn spawn_work<F>(future: F) -> JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || handle.block_on(future))
}

enum TurnWork {
    Line {
        line: String,
        prefix: Option<CommandPrefix>,
    },
    /// Sent to the model as the steer's opening, never read as a command line.
    Steer(SteerTurn),
}

/// Runs one line the way the REPL would, on its own task, with fds 1 and 2
/// captured. The context comes back with the outcome. `prefix` overrides
/// the configured command prefix the line is parsed under.
///
/// Runtime rule: the work task must never sit on a runtime worker. The
/// turn blocks its thread for the whole of a tool call and of a sync
/// prompt, and on the multi-thread runtime the time driver is serviced
/// by parked workers, never by the UI loop's `block_on` thread. A worker
/// blocked in the turn can hold the driver up with it, and every
/// timer-driven frame then waits for the turn to end. So the body runs on
/// the blocking pool under a nested `block_on` ([`spawn_work`]).
pub(crate) fn spawn_turn(
    ctx: RequestContext,
    abort: AbortSignal,
    line: String,
    prefix: Option<CommandPrefix>,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<(RequestContext, TurnOutcome)> {
    spawn_turn_work(ctx, abort, TurnWork::Line { line, prefix }, ui)
}

/// Runs an autonomous steer turn the way [`spawn_turn`] runs a line. The
/// turn driver hands the steer over once the runner accepts its opening.
pub(crate) fn spawn_steer_turn(
    ctx: RequestContext,
    abort: AbortSignal,
    turn: SteerTurn,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<(RequestContext, TurnOutcome)> {
    spawn_turn_work(ctx, abort, TurnWork::Steer(turn), ui)
}

fn spawn_turn_work(
    mut ctx: RequestContext,
    abort: AbortSignal,
    work: TurnWork,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<(RequestContext, TurnOutcome)> {
    spawn_work(async move {
        let guard = match FdRedirect::begin(late_output(ui.clone())) {
            Ok(guard) => Some(guard),
            Err(err) => {
                let _ = ui.send(UiMsg::Notice {
                    kind: NoticeKind::ToolWarning,
                    text: format!("Running the turn without output capture: {err}"),
                });
                None
            }
        };
        publish_mesh_snapshot(&ctx, TurnState::working_now());
        let (result, verb_outcome) = match work {
            TurnWork::Line { line, prefix } => {
                let prefix = prefix.unwrap_or_else(|| ctx.command_prefix());
                let run = run_repl_command_with_prefix(&mut ctx, abort, &line, prefix);
                let result = with_verb_outcome(Box::pin(run)).await;
                publish_mesh_snapshot(&ctx, TurnState::idle_now());
                result
            }
            TurnWork::Steer(turn) => {
                let result = match turn.into_input(&ctx) {
                    // No query the user typed to retrieve RAG context against.
                    Ok(input) => Box::pin(ask(&mut ctx, abort, input, false))
                        .await
                        .map(|()| false),
                    Err(err) => Err(err),
                };
                publish_mesh_snapshot(&ctx, TurnState::idle_now());
                // A steer turn runs no `.mesh` line.
                (result, None)
            }
        };
        let captured = guard.map(FdRedirect::finish).unwrap_or_default();
        #[cfg(debug_assertions)]
        if std::env::var(STUBBORN_TURN_ENV).as_deref() == Ok("1") {
            std::thread::sleep(2 * EXIT_CANCEL_WAIT);
        }
        let outcome = match result {
            Ok(exit) => TurnOutcome {
                exit,
                error: None,
                captured,
                verb_outcome,
                ..TurnOutcome::default()
            },
            Err(err) => TurnOutcome {
                exit: false,
                // The REPL's shape: message, then its causes.
                error: Some(crate::utils::pretty_error(&err)),
                captured,
                verb_outcome,
                ..TurnOutcome::default()
            },
        };
        (ctx, outcome)
    })
}

/// Runs a pop-up's action on its own task the way [`spawn_turn`] runs a
/// line, with a [`PopupPrompter`] seated for its questions. A typed
/// job's text is added to what it printed. A core job runs here as it
/// does beside a turn, on the seated context's state.
pub(crate) fn spawn_popup_run(
    mut ctx: RequestContext,
    abort: AbortSignal,
    run: PopupRun,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<(RequestContext, TurnOutcome)> {
    spawn_work(async move {
        let guard = match FdRedirect::begin(late_output(ui.clone())) {
            Ok(guard) => Some(guard),
            Err(err) => {
                let _ = ui.send(UiMsg::Notice {
                    kind: NoticeKind::ToolWarning,
                    text: format!("Running the action without output capture: {err}"),
                });
                None
            }
        };
        let PopupRun { id, job } = run;
        let mut seated = PopupPrompter::seat(&mut ctx, id, ui);
        publish_mesh_snapshot(&seated, TurnState::working_now());
        let (mut outcome, verb_outcome) = with_verb_outcome(async {
            match job {
                PopupJob::Detached(job) => typed_outcome(
                    job(&seated.app, seated.prompter.as_ref()).map(|text| (false, text)),
                ),
                PopupJob::Call(call) => {
                    typed_outcome(call(&mut seated).await.map(|text| (false, text)))
                }
                PopupJob::Core(job) => {
                    let prefix = seated.command_prefix();
                    run_core(&seated.app, &abort, seated.prompter.as_ref(), job, prefix).await
                }
                PopupJob::Line(line) => {
                    let run =
                        run_repl_command_with_prefix(&mut seated, abort, &line, CommandPrefix::Dot);
                    typed_outcome(Box::pin(run).await.map(|exit| (exit, String::new())))
                }
            }
        })
        .await;
        publish_mesh_snapshot(&seated, TurnState::idle_now());
        outcome.verb_outcome = verb_outcome;
        drop(seated);
        let printed = guard.map(FdRedirect::finish).unwrap_or_default();
        outcome.captured.insert_str(0, &printed);
        (ctx, outcome)
    })
}

/// What a job that returns its exit request and text brought back; on an error
/// it brought back no text.
fn typed_outcome(result: Result<(bool, String)>) -> TurnOutcome {
    match result {
        Ok((exit, captured)) => TurnOutcome {
            exit,
            captured,
            ..TurnOutcome::default()
        },
        Err(err) => TurnOutcome {
            error: Some(crate::utils::pretty_error(&err)),
            ..TurnOutcome::default()
        },
    }
}

/// Whether a command's tip may show: never under a `.mesh` line that printed its
/// usage or failed, whose output already says what to type next.
fn tip_allowed(verb_outcome: Option<VerbOutcome>) -> bool {
    !matches!(verb_outcome, Some(VerbOutcome::Usage | VerbOutcome::Failed))
}

/// Runs mesh core `job` with what it prints collected, so nothing reaches fds 1 and
/// 2. Its error, text and warnings are spelled in `prefix`; what it printed comes
/// first in the output, even when it failed.
async fn run_core(
    app: &AppState,
    abort: &AbortSignal,
    prompter: &dyn Prompter,
    job: CoreJob,
    prefix: CommandPrefix,
) -> TurnOutcome {
    let (mut captured, result) = capture_core(job(CoreCx {
        app,
        abort,
        prompter,
    }))
    .await;
    match result {
        Ok(outcome) => {
            captured.push_str(&outcome.text.render(prefix));
            TurnOutcome {
                captured,
                warnings: outcome
                    .warnings
                    .iter()
                    .map(|warning| warning.render(prefix))
                    .collect(),
                ..TurnOutcome::default()
            }
        }
        Err(err) => TurnOutcome {
            captured,
            error: Some(crate::mesh::notify::command_error_text(&err, prefix)),
            ..TurnOutcome::default()
        },
    }
}

/// Runs a pop-up's action that needs no context on its own task, beside
/// a turn if one runs, under the same runtime rule as [`spawn_turn`].
/// Its questions go to the pop-up through a [`PopupPrompter`]. Nothing is
/// captured: the turn's capture holds fds 1 and 2.
pub(crate) fn spawn_detached_run(
    app: Arc<AppState>,
    prompter: Arc<dyn Prompter>,
    id: RunId,
    job: DetachedJob,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<TurnOutcome> {
    spawn_work(async move {
        let prompter = PopupPrompter::new(id, ui, prompter);
        match job(&app, &prompter) {
            Ok(captured) => TurnOutcome {
                captured,
                ..TurnOutcome::default()
            },
            Err(err) => TurnOutcome {
                error: Some(crate::utils::pretty_error(&err)),
                ..TurnOutcome::default()
            },
        }
    })
}

/// Runs mesh core `job` on its own task, beside a turn if one runs, under the
/// same runtime rule as [`spawn_turn`], with an abort of its own. Its
/// questions go to the pop-up through a [`PopupPrompter`].
pub(crate) fn spawn_core_run(
    app: Arc<AppState>,
    prompter: Arc<dyn Prompter>,
    id: RunId,
    job: CoreJob,
    prefix: CommandPrefix,
    ui: UnboundedSender<UiMsg>,
) -> JoinHandle<TurnOutcome> {
    spawn_work(async move {
        let abort = crate::utils::create_abort_signal();
        let prompter = PopupPrompter::new(id, ui, prompter);
        run_core(&app, &abort, &prompter, job, prefix).await
    })
}

/// Runs a command beside the turn on the snapshot the turn started with,
/// under the same runtime rule as [`spawn_turn`]. Off the loop thread for
/// another reason too: `.edit` borrows the terminal, and a lend asked for
/// on the loop thread would wait on itself. The snapshot comes back with
/// what the command left to show or the error it failed with.
/// A wait on an MCP server or the network ends once `abort` trips; a
/// blocking call such as an editor runs to its end, and the loop drops
/// what it returns.
pub(super) fn spawn_run_now(
    mut snapshot: RequestContext,
    line: String,
    abort: AbortSignal,
) -> JoinHandle<(RequestContext, Result<CommandOutput, String>)> {
    spawn_work(async move {
        // Cancelling relies on this select: `JoinHandle::abort` does
        // nothing to a task that already started on a blocking thread.
        let result = tokio::select! {
            result = run_now(&mut snapshot, &line, abort.clone()) => {
                result.map_err(|err| crate::utils::pretty_error(&err))
            }
            () = wait_abort_signal(&abort) => Err("Cancelled".to_string()),
        };
        (snapshot, result)
    })
}

/// The REPL's teardown on the work task, under the same runtime rule as
/// [`spawn_turn`]: stops the mesh, settles background agents, exits the
/// session (which may ask to save it) and closes the agent bracket.
pub(super) fn spawn_exit(
    mut ctx: RequestContext,
    controls: JoinSet<()>,
    abort: AbortSignal,
    ui: UnboundedSender<UiMsg>,
    mesh: Arc<MeshHost>,
) -> JoinHandle<(RequestContext, Result<()>, String)> {
    spawn_work(async move {
        settle_control_tasks(controls, CONTROL_TASK_WAIT).await;
        // Late output (a panic's message among it) reaches the UI the way
        // a turn's does instead of dying in a discarded pipe.
        let guard = match FdRedirect::begin(late_output(ui.clone())) {
            Ok(guard) => Some(guard),
            Err(err) => {
                let _ = ui.send(UiMsg::Notice {
                    kind: NoticeKind::ToolWarning,
                    text: format!("Leaving without output capture: {err}"),
                });
                None
            }
        };
        #[cfg(debug_assertions)]
        if std::env::var(PANIC_AT_EXIT_ENV).as_deref() == Ok("1") {
            panic!("{PANIC_AT_EXIT_ENV} requested a panic inside the exit work");
        }
        mesh.shutdown(&ctx).await;
        ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
        let result = ctx.exit_session();
        ctx.top_level_agent_finished(result.as_ref().err(), Some(&abort));
        let captured = guard.map(FdRedirect::finish).unwrap_or_default();
        (ctx, result, captured)
    })
}

/// Waits up to `wait` for every task in `controls` to end, then aborts
/// the ones still running, so no cancel or child read acts on a fork of
/// the context once the exit work owns it. Aborted tasks are not joined:
/// a child read that already started on a blocking thread cannot be
/// stopped, and joining it would hold the exit past its bound.
pub(super) async fn settle_control_tasks(mut controls: JoinSet<()>, wait: Duration) {
    let drained = async { while controls.join_next().await.is_some() {} };
    if tokio::time::timeout(wait, drained).await.is_err() {
        controls.abort_all();
        controls.detach_all();
    }
}

/// Work the roster or the pager asks of the control context. The loop
/// runs it on a task of its own and the result comes back as a `UiMsg`:
/// an agent's cancel waits seconds for the agent to stop, and a child's
/// session file is parsed whole.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ControlRequest {
    Cancel {
        id: String,
        kind: TaskKind,
        /// The child session root the UI holds, which a turn that spawned
        /// its first child resolved after the control context was taken.
        child_root: Option<Arc<ChildSessionRoot>>,
    },
    LoadChild {
        session_id: String,
        file: PathBuf,
        generation: u64,
    },
    LoadPopup {
        id: PopupId,
        /// What the open pop-up's `load_filter` gave.
        filter: Option<String>,
        generation: u64,
    },
    LoadDetail {
        id: PopupId,
        key: String,
        generation: u64,
    },
}

/// The generation of the newest load asked for each pop-up. A pop-up
/// opened over another keeps its opener's load current, so a load is
/// stale only once a newer one was asked for the same pop-up.
#[derive(Debug, Default)]
pub(super) struct PopupLoads(Vec<(PopupId, u64)>);

impl PopupLoads {
    fn stamp(&mut self, id: PopupId, generation: u64) {
        match self.0.iter_mut().find(|(loaded, _)| *loaded == id) {
            Some(entry) => entry.1 = generation,
            None => self.0.push((id, generation)),
        }
    }

    fn is_newest(&self, id: PopupId, generation: u64) -> bool {
        self.0.contains(&(id, generation))
    }

    fn forget(&mut self, id: PopupId) {
        self.0.retain(|(loaded, _)| *loaded != id);
    }
}

/// What pop-up `id` shows, as named in a message about it.
fn popup_noun(id: PopupId) -> &'static str {
    match id {
        PopupId::Mcp => "MCP servers",
        PopupId::Tools => "tools",
        PopupId::Skills => "skills",
        PopupId::Vault => "vault",
        PopupId::Clients => "clients",
        PopupId::Models => "models",
        PopupId::Roles => "roles",
        PopupId::Rags => "RAGs",
        PopupId::Sessions => "sessions",
        PopupId::Agents => "agents",
        PopupId::Mesh => "mesh",
        PopupId::SignIn => "sign-in",
        PopupId::McpAdd => "new MCP server form",
        PopupId::ClientAdd => "new client form",
        PopupId::AgentVars => "agent variables",
    }
}

/// The fork of the control context a roster cancel runs on: it carries
/// the child session root the UI holds, so cancelling a child the running
/// turn spawned finishes that child's record under the right root, and
/// the supervisor that holds task `id`, which for a task a spawned agent
/// started is that agent's child supervisor rather than the root one.
/// `agent__cancel` and `job__cancel` only look in the supervisor they
/// are handed; a model's call is kept to its own children.
pub(super) fn cancel_context(
    control: &RequestContext,
    id: &str,
    child_root: Option<Arc<ChildSessionRoot>>,
) -> RequestContext {
    let mut ctx = control.fork_for_branch();
    if child_root.is_some() {
        ctx.child_session_root = child_root;
    }
    if let Some(owner) = ctx
        .supervisor
        .as_ref()
        .and_then(|root| Supervisor::owner_of(root, id))
    {
        ctx.supervisor = Some(owner);
    }
    ctx
}

/// Runs `request` off the loop on a fork of the control context.
pub(super) fn spawn_control_request(
    request: ControlRequest,
    control: Arc<RequestContext>,
    tx: UnboundedSender<UiMsg>,
    tasks: &mut JoinSet<()>,
) {
    while tasks.try_join_next().is_some() {}
    match request {
        ControlRequest::Cancel {
            id,
            kind,
            child_root,
        } => {
            let mut ctx = cancel_context(&control, &id, child_root);
            tasks.spawn(async move {
                let args = serde_json::json!({ "id": id });
                let result = catch_cancel(async {
                    match kind {
                        TaskKind::Job => {
                            crate::function::jobs::handle_job_tool(&mut ctx, "job__cancel", &args)
                                .await
                        }
                        TaskKind::Agent => {
                            crate::function::agents::handle_agent_tool(
                                &mut ctx,
                                "agent__cancel",
                                &args,
                            )
                            .await
                        }
                    }
                })
                .await;
                // A closed inbox means the UI is gone; nobody is left to
                // tell.
                let _ = tx.send(UiMsg::TaskCancelled { id, result });
            });
        }
        ControlRequest::LoadChild {
            session_id,
            file,
            generation,
        } => {
            tasks.spawn_blocking(move || {
                let result = catch_child_load(|| pager::load_child(&file, &control));
                let _ = tx.send(UiMsg::ChildLoaded {
                    session_id,
                    generation,
                    result,
                });
            });
        }
        ControlRequest::LoadPopup {
            id,
            filter,
            generation,
        } => {
            tasks.spawn(async move {
                let result = catch_popup_load(popups::load(id, &control, filter.as_deref())).await;
                let _ = tx.send(UiMsg::PopupLoaded {
                    id,
                    generation,
                    result,
                });
            });
        }
        ControlRequest::LoadDetail {
            id,
            key,
            generation,
        } => {
            tasks.spawn(async move {
                let result = catch_popup_load(popups::load_detail(id, &control, &key)).await;
                let _ = tx.send(UiMsg::PopupDetailLoaded {
                    id,
                    key,
                    generation,
                    result,
                });
            });
        }
    }
}

/// Runs a child load, a panic inside it reported as the error the pager
/// shows rather than lost with the task.
pub(super) fn catch_child_load(
    load: impl FnOnce() -> Result<Vec<pager::ChildEntry>>,
) -> Result<Vec<pager::ChildEntry>, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)) {
        Ok(result) => result.map_err(|err| format!("{err:#}")),
        Err(_) => Err("child load panicked".to_string()),
    }
}

/// Runs a roster cancel, a panic inside it reported as the error the UI
/// shows rather than lost with the task.
pub(super) async fn catch_cancel(
    cancel: impl Future<Output = Result<Value>>,
) -> Result<Value, String> {
    use futures_util::FutureExt;
    match std::panic::AssertUnwindSafe(cancel).catch_unwind().await {
        Ok(result) => result.map_err(|err| format!("{err:#}")),
        Err(payload) => Err(format!("cancel task panicked: {}", panic_reason(&*payload))),
    }
}

/// Runs a pop-up load, a panic inside it reported as the error the
/// pop-up shows rather than leaving it loading for good.
pub(super) async fn catch_popup_load<T>(
    load: impl Future<Output = Result<T>>,
) -> Result<T, String> {
    use futures_util::FutureExt;
    match std::panic::AssertUnwindSafe(load).catch_unwind().await {
        Ok(result) => result.map_err(|err| format!("{err:#}")),
        Err(payload) => Err(format!("pop-up load panicked: {}", panic_reason(&*payload))),
    }
}

fn panic_reason(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

/// A session id that can name a file under the child session root and
/// nowhere else: letters, digits, `_`, `.` and `-` only, never `..`, and
/// one plain path component on every platform (so not `C:x` either).
pub(super) fn is_plain_session_id(session_id: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let mut components = Path::new(session_id).components();
    !session_id.is_empty()
        && session_id.chars().all(allowed)
        && !session_id.contains("..")
        && matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

/// The notice a roster cancel ends with: the tool's message when it
/// gave one, and a warning when it refused.
pub(super) fn cancel_report(id: &str, result: &Result<Value, String>) -> (NoticeKind, String) {
    match result {
        Ok(value) => {
            let message = value.get("message").and_then(Value::as_str);
            match value.get("status").and_then(Value::as_str) {
                Some("ok" | "cancelled") => (
                    NoticeKind::Interrupted,
                    message.map_or_else(|| format!("Cancelled {id}"), str::to_string),
                ),
                _ => (
                    NoticeKind::ToolWarning,
                    format!(
                        "Cancel of {id} refused: {}",
                        message.unwrap_or("no reason given")
                    ),
                ),
            }
        }
        Err(err) => (
            NoticeKind::ToolWarning,
            format!("Cancel of {id} failed: {err}"),
        ),
    }
}

impl App {
    /// Records that a line left for the work task. A command gets its cell
    /// now, so the transcript shows what is running under a modal the
    /// command raises; the output fills in when the turn ends. The view
    /// follows again so the line just sent is not out of sight, and a
    /// focused row lets go: the line opens a new context. `images` is how
    /// many images were pasted into the line.
    pub(crate) fn begin_turn_with_images(&mut self, line: &str, command: bool, images: usize) {
        self.begin_turn_on(if command {
            Cell::command(line)
        } else {
            Cell::user_with_images(line, images)
        });
    }

    /// Records that an autonomous steer turn left for the work task. Its
    /// first cell is the steer's `header`, not the opening: that is not a
    /// line the user typed.
    pub(crate) fn begin_steer_turn(&mut self, header: &str) {
        self.begin_turn_on(Cell::steer(header));
    }

    fn begin_turn_on(&mut self, first: Cell) {
        self.transcript.clear_welcome();
        self.transcript.scroll_to_bottom();
        self.transcript.clear_focus();
        let first_cell = self.transcript.len();
        self.transcript.push(first);
        self.turn = Some(TurnStatus {
            started: self.clock.now(),
            busy: None,
            thinking_since: None,
            tool: None,
            first_cell,
            requested: false,
        });
        self.popup_context_changed();
        self.schedule_frame();
    }

    #[cfg(test)]
    pub(crate) fn begin_turn(&mut self, line: &str, command: bool) {
        self.begin_turn_with_images(line, command, 0);
    }

    /// Records that a pop-up's action left for the work task. It gets no
    /// cell; the status row shows it running as it shows a turn.
    pub(crate) fn begin_popup_run(&mut self) {
        self.turn = Some(TurnStatus {
            started: self.clock.now(),
            busy: None,
            thinking_since: None,
            tool: None,
            first_cell: self.transcript.len(),
            requested: false,
        });
        self.popup_context_changed();
        self.schedule_frame();
    }

    /// Closes the status row's run of pop-up action `run` and reports
    /// what it brought back.
    pub(crate) fn end_popup_run(&mut self, run: RunId, outcome: &TurnOutcome) {
        let turn = self.turn.take();
        self.close_stream();
        if let Some(turn) = &turn {
            self.fail_unreported_tools(turn.first_cell);
        }
        self.finish_popup_run(run, outcome);
    }

    /// Hands what pop-up action `run` brought back to the pop-up that ran
    /// it, which then loads its data again. With that pop-up closed, the
    /// transcript shows it as `end_turn` shows a turn's output and error.
    /// A detached action ends here alone, leaving any turn running.
    pub(crate) fn finish_popup_run(&mut self, run: RunId, outcome: &TurnOutcome) {
        let output = render::plain_text(&outcome.captured).trim_end().to_string();
        let error = outcome.error.as_deref().map(render::plain_text);
        let opener = match self.popup_run {
            Some((id, opener)) if id == run => {
                self.popup_run = None;
                self.popup_run_detached = false;
                Some(opener).filter(|opener| self.popup_open(*opener))
            }
            _ => None,
        };
        match opener {
            Some(opener) => {
                if !outcome.warnings.is_empty()
                    && let Some(popup) = self.open_popup_mut(opener)
                    && let Err(warnings) = popup.on_warnings(outcome.warnings.clone())
                {
                    if self.turn.is_some() {
                        self.transcript.cut_stream();
                    }
                    self.push_warning_notices(&warnings);
                }
                self.hand_popup_result(opener, output, error);
                self.load_popup(opener);
            }
            None => {
                if self.turn.is_some() {
                    self.transcript.cut_stream();
                }
                if !output.is_empty() {
                    self.transcript
                        .push(Cell::notice(NoticeKind::Routing, output));
                }
                self.push_warning_notices(&outcome.warnings);
                if let Some(text) = error {
                    self.transcript.push(Cell::Error {
                        text,
                        cache: LineCache::default(),
                    });
                }
            }
        }
        self.popup_context_changed();
        self.schedule_frame();
    }

    fn push_warning_notices(&mut self, warnings: &[String]) {
        for warning in warnings {
            self.transcript.push(Cell::notice(
                NoticeKind::ToolWarning,
                render::plain_text(warning),
            ));
        }
    }

    /// Whether detached action `run` must not start: the user asked to
    /// quit, or the exit has begun and would not wait for it. A refused
    /// action tells the pop-up that ran it why.
    pub(crate) fn detached_run_refused(&mut self, run: RunId, quit_requested: bool) -> bool {
        if !quit_requested && !self.exiting {
            return false;
        }
        if let Some((id, opener)) = self.popup_run
            && id == run
        {
            self.popup_run = None;
            self.popup_run_detached = false;
            self.popup_context_changed();
            self.hand_popup_result(opener, String::new(), Some(EXITING.to_string()));
        }
        true
    }

    /// Commits what the work task brought back. True when the turn was an
    /// `.undo` that took a steer exchange back: the session's undo prefill
    /// is then the peer's opening, which the composer must not get.
    pub(crate) fn end_turn(&mut self, command: bool, outcome: &TurnOutcome) -> bool {
        let turn = self.turn.take();
        self.close_stream();
        if let Some(turn) = &turn {
            self.fail_unreported_tools(turn.first_cell);
        }
        let mut undid_steer = false;
        if command {
            let turn = turn.expect("end_turn follows begin_turn");
            let index = turn.first_cell;
            let prefix = self.config.command_prefix;
            let Some(Cell::Command {
                name,
                output,
                opened,
                rewind_barrier: barrier,
                fold,
                hint,
                ..
            }) = self.transcript.cell_mut(index)
            else {
                panic!("begin_turn pushed a Command cell for a command turn");
            };
            *output = outcome.captured.clone();
            *opened = turn.requested;
            if is_shell_line(name) && !output.trim().is_empty() {
                // Output longer than the closed row's tail starts closed,
                // so it shows that tail rather than flooding the screen.
                *fold = Some(printed_lines(output) <= TOOL_OUTPUT_TAIL);
            }
            // A command that failed before asking the model changed
            // nothing the picker has to stop at; a macro that failed at a
            // later step already recorded the exchanges before it.
            *barrier = (outcome.error.is_none() || turn.requested)
                .then(|| rewind_barrier(name, prefix, &self.macros, turn.requested))
                .flatten();
            *hint =
                (outcome.error.is_none() && !turn.requested && tip_allowed(outcome.verb_outcome))
                    .then(|| command_hint(&self.config, name))
                    .flatten();
            // `.undo` took the last exchange out of the context; the
            // transcript drops it too, back to the cell that opened it,
            // and the command cell with it.
            if outcome.error.is_none()
                && is_undo(name, prefix)
                && let Some(opener) = undo_opener(self.transcript.cells(), index, prefix)
            {
                undid_steer = matches!(self.transcript.cells()[opener], Cell::Steer { .. });
                self.transcript.truncate(opener);
            }
        } else {
            if let Some(turn) = &turn
                && let Some(Cell::User { opened, .. } | Cell::Steer { opened, .. }) =
                    self.transcript.cell_mut(turn.first_cell)
            {
                *opened = turn.requested;
            }
            if !outcome.captured.trim().is_empty() {
                self.transcript.push(Cell::notice(
                    NoticeKind::Routing,
                    render::plain_text(&outcome.captured).trim_end().to_string(),
                ));
            }
        }
        if let Some(error) = &outcome.error {
            // Errors arrive painted for the REPL like notices do.
            self.transcript.push(Cell::Error {
                text: render::plain_text(error),
                cache: LineCache::default(),
            });
        }
        self.popup_context_changed();
        self.schedule_frame();
        undid_steer
    }

    /// Shows a command that ran beside the turn the way `end_turn` shows
    /// the same command run as a turn of its own; a setting says when it
    /// takes effect. A reply streaming meanwhile is cut around the cell,
    /// so its newest text stays at the bottom.
    pub(crate) fn push_command_result(
        &mut self,
        line: &str,
        result: Result<CommandOutput, String>,
    ) {
        let mut cell = Cell::command(line);
        let (text, tip, error) = match result {
            Ok(CommandOutput::Text(text)) => (text, command_hint(&self.config, line), None),
            Ok(CommandOutput::Usage(text)) => (text, None, None),
            Ok(CommandOutput::Deferred) => {
                (format!("{line} applies from the next turn\n"), None, None)
            }
            Ok(CommandOutput::Failed { text, error }) => (text, None, Some(error)),
            Err(error) => (String::new(), None, Some(error)),
        };
        if let Cell::Command { output, hint, .. } = &mut cell {
            *output = text;
            *hint = tip;
        }
        self.transcript.cut_stream();
        self.transcript.push(cell);
        if let Some(error) = error {
            self.transcript.push(Cell::Error {
                text: render::plain_text(&error),
                cache: LineCache::default(),
            });
        }
    }

    pub(crate) fn begin_exit(&mut self) {
        // Called again (a signal while the exit work already runs) it
        // keeps the first call's start, or the exit's late output so far
        // would fall before it.
        if !self.exiting {
            self.exiting = true;
            self.transcript.clear_welcome();
            self.exit_first_cell = self.transcript.len();
            // The teardown owns the context now; nothing may act beside it.
            self.control = None;
            self.roster_sources = RosterSources::default();
        }
        self.schedule_frame();
    }

    /// A tool row still running when its turn ends never got its
    /// finish hook: the turn was interrupted or the task died under it.
    /// Job and agent rows are left alone; their work goes on in the
    /// background.
    fn fail_unreported_tools(&mut self, first_cell: usize) {
        let now = self.clock.now();
        for index in first_cell..self.transcript.len() {
            let running = matches!(
                self.transcript.cells()[index],
                Cell::Tool {
                    status: ToolStatus::Running { .. },
                    ..
                }
            );
            if running
                && let Some(Cell::Tool { status, .. }) = self.transcript.cell_mut(index)
                && let ToolStatus::Running { since } = *status
            {
                *status = ToolStatus::Failed {
                    elapsed: now.duration_since(since),
                    error: "interrupted".to_string(),
                };
            }
        }
    }

    pub(super) fn take_control_requests(&mut self) -> Vec<ControlRequest> {
        std::mem::take(&mut self.control_requests)
    }

    fn queue_control(&mut self, request: ControlRequest) {
        if self.control.is_none() {
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                "Tasks cannot be reached while the session is ending".to_string(),
            );
            return;
        }
        self.control_requests.push(request);
    }

    pub(super) fn focused_task(&self) -> Option<TaskRow> {
        match self.roster()?.focused() {
            Some(RosterRow::Task(node)) => Some(node.task),
            _ => None,
        }
    }

    /// Cancels the highlighted task while it runs; one that has finished
    /// is left alone, with a notice saying so.
    pub(super) fn cancel_focused_task(&mut self) {
        let Some(task) = self.focused_task() else {
            return;
        };
        if task.status != TaskRowStatus::Running {
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                format!("Task {} has finished; there is nothing to cancel", task.id),
            );
            return;
        }
        self.queue_control(ControlRequest::Cancel {
            id: task.id,
            kind: task.kind,
            child_root: self.child_root.clone(),
        });
    }

    /// Shows the highlighted task in the pager: an agent's own session,
    /// or the root thread from a job's row.
    pub(super) fn open_focused_task(&mut self) {
        let Some(task) = self.focused_task() else {
            return;
        };
        match task.kind {
            TaskKind::Agent => match task.session_id {
                Some(session_id) => self.open_child(session_id, task.name),
                None => self.transcript.push_notice(
                    self.notice_merge_from(),
                    NoticeKind::ToolWarning,
                    format!("Agent {} keeps no session to show", task.id),
                ),
            },
            TaskKind::Job => {
                let row = self.transcript.cells().iter().rposition(
                    |cell| matches!(cell, Cell::Job { job_id, .. } if *job_id == task.id),
                );
                match row {
                    Some(index) => self.open_pager(Pager::root_at(index)),
                    None => self.transcript.push_notice(
                        self.notice_merge_from(),
                        NoticeKind::ToolWarning,
                        format!("Job {} has no row in this transcript", task.id),
                    ),
                }
            }
        }
    }

    /// Opens a child's thread in the pager and asks for its first read.
    pub(super) fn open_child(&mut self, session_id: String, agent: String) {
        if self.control.is_none() {
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                "Transcripts cannot be read while the session is ending".to_string(),
            );
            return;
        }
        if !is_plain_session_id(&session_id) {
            warn!("Refused to read a child session with the id {session_id:?}");
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                format!(
                    "Cannot read the session of {agent}: its id {} is not a plain name",
                    render::plain_text(&session_id)
                ),
            );
            return;
        }
        let Some(root) = self.child_root.as_ref() else {
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                format!("The session of {agent} has not been written yet"),
            );
            return;
        };
        let file = root.child_session_file(&session_id);
        if self.pager().is_some_and(Pager::shows_root) {
            cells::release_full_output_caches(self.transcript.cells_for_layout().0);
        }
        let crumbs = self.thread_tree().0.crumbs(&session_id);
        self.open_pager(Pager::child(session_id.clone(), agent, file.clone()).with_crumbs(crumbs));
        self.read_open_child(session_id, file);
    }

    /// Asks for a read of the child on show. Nothing is read once the
    /// exit has begun; the pager keeps what it has.
    pub(super) fn read_open_child(&mut self, session_id: String, file: PathBuf) {
        if self.control.is_none() {
            return;
        }
        let generation = self.child_reads + 1;
        let Some(pager) = self.pager_mut() else {
            return;
        };
        pager.child_load_started(generation);
        self.child_reads = generation;
        self.control_requests.push(ControlRequest::LoadChild {
            session_id,
            file,
            generation,
        });
    }

    /// Asks for the data of pop-up `id`; of the loads asked for one
    /// pop-up, only the newest is handed to it. A detail asked for
    /// before this opening belongs to a pop-up that is gone, so it is
    /// dropped too, and a failed load's reason gives way to the loading
    /// line.
    pub(super) fn load_popup(&mut self, id: PopupId) {
        self.popup_loads += 1;
        let generation = self.popup_loads;
        self.popup_data_loads.stamp(id, generation);
        self.popup_detail_loads.forget(id);
        self.popup_load_failures.retain(|(failed, _)| *failed != id);
        let filter = self
            .open_popup_mut(id)
            .and_then(|popup| popup.load_filter());
        self.control_requests.push(ControlRequest::LoadPopup {
            id,
            filter,
            generation,
        });
    }

    /// Asks for the detail of the row with `key` in the pop-up on top.
    pub(super) fn load_popup_detail(&mut self, key: String) {
        if self.control.is_none() {
            return;
        }
        let id = match &self.overlay {
            Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) => popup.id(),
            _ => return,
        };
        self.popup_loads += 1;
        let generation = self.popup_loads;
        self.popup_detail_loads.stamp(id, generation);
        self.control_requests.push(ControlRequest::LoadDetail {
            id,
            key,
            generation,
        });
    }

    /// Hands loaded data to pop-up `id` when it is still open and the
    /// load is the newest asked for it, or keeps why it failed for the
    /// pop-up to show; anything else is dropped.
    pub(super) fn popup_loaded(
        &mut self,
        id: PopupId,
        generation: u64,
        result: Result<PopupData, String>,
    ) {
        if let Err(err) = &result {
            warn!("Failed to load the {id:?} pop-up: {err}");
        }
        if !self.popup_data_loads.is_newest(id, generation) {
            return;
        }
        let Some(popup) = self.open_popup_mut(id) else {
            return;
        };
        match result {
            Ok(data) => {
                popup.set_data(data);
                #[cfg(test)]
                self.popup_deliveries.push((id, generation));
            }
            Err(err) => self
                .popup_load_failures
                .push((id, format!("Cannot load the {}: {err}", popup_noun(id)))),
        }
    }

    /// Hands a row's loaded detail to pop-up `id` on the terms
    /// `popup_loaded` hands it data.
    pub(super) fn popup_detail_loaded(
        &mut self,
        id: PopupId,
        key: &str,
        generation: u64,
        result: Result<PopupDetail, String>,
    ) {
        if let Err(err) = &result {
            warn!("Failed to load the detail of {key:?} in the {id:?} pop-up: {err}");
        }
        if !self.popup_detail_loads.is_newest(id, generation) {
            return;
        }
        let Some(popup) = self.open_popup_mut(id) else {
            return;
        };
        match result {
            Ok(detail) => {
                popup.set_detail(key, detail);
                #[cfg(test)]
                self.popup_deliveries.push((id, generation));
            }
            Err(err) => self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                format!(
                    "Cannot load the details of '{}': {err}",
                    render::plain_text(key)
                ),
            ),
        }
    }

    /// Every thread of the session as a tree, from the child-session
    /// root's listing and the children the UI saw start that it does not
    /// list yet, with why the listing failed if it did. With no root
    /// there is no file to open a child from, so the tree is the main
    /// thread alone.
    fn thread_tree(&self) -> (ThreadTree, Option<String>) {
        let mut threads = Vec::new();
        let note = match self.child_root.as_deref() {
            None => None,
            Some(root) => match root.list_children() {
                Ok(children) => {
                    let running: Vec<ProcessStamp> = children
                        .iter()
                        .filter(|meta| meta.status == ChildStatus::Running)
                        .map(ChildMeta::stamp)
                        .collect();
                    let alive = ProcessStamp::alive_set(&running);
                    threads.extend(children.iter().map(|meta| {
                        ThreadNode::child(
                            meta,
                            meta.effective_status_with(|stamp| alive.contains(stamp)),
                        )
                    }));
                    None
                }
                Err(err) => {
                    warn!("Failed to list the child sessions: {err:#}");
                    Some(format!("Cannot list the child sessions: {err:#}"))
                }
            },
        };
        if self.child_root.is_some() {
            let live = &self.child_live;
            threads.extend(live.sessions().map(|session| {
                ThreadNode::live(
                    session.session_id,
                    session.agent,
                    session.outcome,
                    live.parent_of_session(session.session_id),
                    session.started_at,
                )
            }));
        }
        (ThreadTree::new(threads), note)
    }

    /// The threads pop-up on a fresh listing, starting on the thread
    /// keyed `wanted` when it is listed.
    pub(super) fn list_threads(&self, wanted: Option<&str>) -> Threads {
        let (tree, note) = self.noted_thread_tree();
        Threads::new(tree, note, wanted, &self.thread_folds)
    }

    /// The tree for the threads pop-up, with the note it shows above it.
    pub(super) fn noted_thread_tree(&self) -> (ThreadTree, Option<String>) {
        let (tree, note) = self.thread_tree();
        let note = note.or_else(|| (tree.len() == 1).then(|| "No child sessions yet".to_string()));
        (tree, note)
    }

    /// Opens the highlighted thread over the pop-up, which closing the
    /// thread gives back as it was left. A child that cannot be read
    /// closes the pop-up instead, so the notice saying why is not left
    /// under it.
    pub(super) fn choose_thread(&mut self) {
        let Some(Overlay::Threads(threads)) = &self.overlay else {
            return;
        };
        let thread = threads.picked(&self.thread_folds).clone();
        match thread.session_id {
            Some(session_id) => self.open_child(session_id, thread.agent),
            None => self.open_pager(Pager::root()),
        }
        if let Some(Overlay::Threads(_)) = self.overlay {
            self.pop_overlay();
        }
    }

    /// What the running turn printed past its capture, already taken in
    /// as notices. Nothing draws the app once the turn's task is lost,
    /// so a panic message that came this way is handed back to be printed
    /// on the restored terminal.
    pub(super) fn turn_late_output(&self) -> Vec<String> {
        let Some(turn) = &self.turn else {
            return Vec::new();
        };
        self.late_output_since(turn.first_cell)
    }

    /// The exit work's late output: every routing notice since `begin_exit`.
    pub(super) fn exit_late_output(&self) -> Vec<String> {
        self.late_output_since(self.exit_first_cell)
    }

    fn late_output_since(&self, first_cell: usize) -> Vec<String> {
        let cells = self.transcript.cells();
        cells[first_cell.min(cells.len())..]
            .iter()
            .filter_map(|cell| match cell {
                Cell::Notice {
                    kind: NoticeKind::Routing,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}
