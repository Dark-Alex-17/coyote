use super::{emit_assistant_text, emit_notice};
use crate::config::todo_state::TodoState;
use crate::config::{AppConfig, Input, RequestContext, RoleLike, Session, TURN_INTERRUPTED_TEXT};
use crate::events::{NoticeKind, Origin};
use crate::function::agents::{GuardrailAction, check_pending_tasks_guardrail, pending_tasks};
use crate::function::user_interaction::worker_denied_question;
use crate::graph;
use crate::graph::dispatch::{GraphTurn, run_graph_turn};
use crate::graph::llm::CompletionRunner;
use crate::graph::route::Branch;
use crate::hooks::{self, HookEvent};
use crate::repl::{EXIT_CANCEL_WAIT, latch_prompt_interrupt, provider_refusal};
use crate::supervisor::TaskKind;
use crate::utils::{
    AbortSignal, TaskCancelGuard, json_output, strip_think_tag, wait_user_interrupt,
};
use anyhow::{Error, Result};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Which turn loop `TurnDriver::run_turn` runs: the interactive REPL's
/// (compression, auto-continue, interrupt bookkeeping, a divider at the
/// end) or the headless directive's (one request, its tool rounds and the
/// pending-tasks guardrail, nothing else).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMode {
    Repl,
    /// Embeddings are resolved by the caller and a forced branch is
    /// REPL-only, so `run_turn` ignores both here.
    Headless,
}

/// How a turn ended. A headless turn is never reported interrupted: a
/// Ctrl-C there surfaces as an error from the completion instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Interrupted,
}

/// Drives one user-visible turn to completion: the completion `runner`
/// makes every model call and everything the turn shows goes to `ctx.ui`.
pub struct TurnDriver<'a> {
    pub runner: &'a mut CompletionRunner<'a>,
    pub mode: TurnMode,
}

/// Marks an error raised before any request went out, so the turn loop
/// returns it bare instead of treating it as a failed request.
#[derive(Debug)]
pub(crate) struct PreflightError(pub(crate) anyhow::Error);

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PreflightError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl TurnDriver<'_> {
    pub async fn run_turn(
        &mut self,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
        input: Input,
        with_embeddings: bool,
        forced: Option<Branch>,
    ) -> Result<TurnOutcome> {
        // Boxed so a caller's `Send` proof stops here instead of descending
        // through the whole turn loop, which is already at the solver's limit.
        let turn: Pin<Box<dyn Future<Output = Result<TurnOutcome>> + Send + '_>> = match self.mode {
            TurnMode::Repl => {
                Box::pin(self.run_repl(ctx, abort_signal, input, with_embeddings, forced))
            }
            TurnMode::Headless => Box::pin(self.run_headless(ctx, abort_signal, input)),
        };
        let outcome = turn.await;
        ctx.release_steer_handoffs();
        outcome
    }

    async fn run_repl(
        &mut self,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
        input: Input,
        with_embeddings: bool,
        forced: Option<Branch>,
    ) -> Result<TurnOutcome> {
        // The graph branch never reaches the runner's preflight, so a refused
        // image must stop the turn here, before it is recorded or routed.
        input.guard_images()?;
        let mut input = input;
        let mut with_embeddings = with_embeddings;
        // One compress-and-retry per fresh input; tool-loop iterations share it.
        let mut retried_after_compress = false;
        // The graph gate runs once per user turn: tool rounds, the compress
        // retry, the guardrail inject and auto-continue all re-enter the loop
        // with `routed` set, so a chat turn's tool rounds are never
        // re-classified and the graph never runs mid tool-loop.
        let mut routed = false;
        let mut mid_turn: Option<MidTurnReply> = None;
        ctx.last_graph_branch = None;
        let ui = Arc::clone(&ctx.ui);
        let _sigint_bridge = spawn_turn_interrupt_bridge(&abort_signal);
        loop {
            if input.is_empty() {
                return Ok(repl_outcome(&abort_signal));
            }
            ctx.session_abort = Some(abort_signal.clone());
            if with_embeddings {
                let embeddings = input.use_embeddings(abort_signal.clone());
                interruptible_step(ctx, &abort_signal, embeddings).await?;
                with_embeddings = false;
            }
            while ctx.is_compressing_session() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }

            let app = Arc::clone(&ctx.app.config);

            if maybe_auto_compress(ctx, app.as_ref()).await.succeeded {
                input.refresh_session(ctx);
            }

            if !routed
                && input.tool_calls().is_none()
                && graph::active_agent_graph_name(ctx).is_some()
            {
                routed = true;
                ctx.before_chat_completion(&input)?;
                let graph_turn =
                    run_graph_turn(ctx, &input, abort_signal.clone(), forced, self.runner).await;
                let turn = match graph_turn {
                    Ok(turn) => turn,
                    Err(err) => {
                        if abort_signal.aborted_ctrlc() {
                            emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);
                        }
                        return Err(err);
                    }
                };
                match turn {
                    GraphTurn::Run { output, last_run } => {
                        emit_assistant_text(
                            ui.as_ref(),
                            app.as_ref(),
                            &output,
                            Origin::from(&*ctx),
                        )?;
                        input.clear_continue_output();
                        // `None` (a run the graph does not record: no session
                        // block and nothing to carry) clears any stale record
                        // from an earlier run.
                        ctx.record_graph_run(
                            app.as_ref(),
                            &input,
                            &output,
                            last_run.map(|run| *run),
                        )?;
                        settle_turn(ctx, app.as_ref()).await;
                        ui.turn_divider();
                        return Ok(repl_outcome(&abort_signal));
                    }
                    GraphTurn::Chat(attached) => {
                        input = *attached;
                    }
                }
            }

            // Every request of the turn passes here: its first, each tool round's, and
            // the inputs a checkpoint, the guardrail or an auto-continue make afresh.
            ctx.apply_steering(&mut input);
            ctx.apply_envoy_note(&mut input);
            let (output, mut tool_results) = {
                let result = (self.runner)(&input, ctx, abort_signal.clone()).await;
                match result {
                    Ok(v) => v,
                    Err(err) => {
                        let err = match err.downcast::<PreflightError>() {
                            Ok(preflight) => return Err(preflight.0),
                            Err(err) => err,
                        };
                        if compress_for_error_retry(
                            ctx,
                            app.as_ref(),
                            retried_after_compress,
                            &abort_signal,
                            &err,
                        )
                        .await
                        {
                            input.refresh_session(ctx);
                            retried_after_compress = true;
                            continue;
                        }
                        // A refused turn with no tool round to keep has nothing to recover,
                        // so the session keeps no interrupted marker for it, and the input
                        // the runner left as the last message is not offered to `.regenerate`.
                        if input.tool_calls().is_none()
                            && let Some(refusal) = provider_refusal(&err)
                        {
                            debug!("provider refusal explanation: {:?}", refusal.explanation);
                            ctx.discontinuous_last_message();
                            return Err(err);
                        }
                        input.set_reply_only(false);
                        // A request aborted by Ctrl-C without streamed text ends
                        // here rather than in the interrupted arm below, and gets
                        // the same notice.
                        if abort_signal.aborted_ctrlc() {
                            emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);
                        }
                        ctx.on_chat_completion_error(app.as_ref(), &input);
                        return Err(err);
                    }
                }
            };
            // Every handoff route commits here: only now has a request carrying the
            // input's steers been accepted.
            ctx.commit_steer_handoffs(&input);
            // Cleared before anything stores `input`: `.regenerate` and
            // `.continue` must not resend a forced request text-only.
            let forced = input.reply_only();
            input.set_reply_only(false);
            if forced && tool_results.is_empty() && !abort_signal.aborted_ctrlc() {
                if has_visible_text(&output) {
                    input.attach_forced_reply(output);
                }
                // An empty forced reply attaches nothing: the same rounds go
                // again with tools allowed.
                continue;
            }
            ctx.after_chat_completion(app.as_ref(), &input, &output, &tool_results)?;
            let interrupted = abort_signal.aborted_ctrlc();
            if !tool_results.is_empty() {
                if interrupted {
                    debug!(
                        "turn interrupted: {} tool results committed, unfinished tasks {:?}",
                        tool_results.len(),
                        pending_tasks(ctx)
                            .into_iter()
                            .filter(|task| !task.finished)
                            .map(|task| task.id)
                            .collect::<Vec<_>>()
                    );
                    let mut merged = input.merge_tool_results(output.clone(), tool_results);
                    ctx.carry_steer_handoffs(&mut merged);
                    ctx.withhold_unhanded_steers(&mut merged);
                    ctx.after_chat_completion(app.as_ref(), &merged, TURN_INTERRUPTED_TEXT, &[])?;
                    // The marker is bookkeeping, not model text: `.continue` and
                    // `%%` must not replay it. `continuous` stays set so
                    // `.recover` and `.regenerate` work as after any tool turn.
                    if let Some(last) = ctx.last_message.as_mut() {
                        last.output.clear();
                    }
                } else {
                    if let Some(state) = mid_turn.as_mut() {
                        if has_visible_text(&output) {
                            mid_turn = None;
                        } else if state.reminders < MAX_UNANSWERED_REMINDERS {
                            let accepts = input.role().model().accepts_user_after_tool();
                            if let Some(last) = tool_results.last_mut() {
                                last.remind_unanswered(&state.messages, accepts);
                            }
                            state.reminders += 1;
                        } else {
                            debug!(
                                "mid-turn message still unanswered after {MAX_UNANSWERED_REMINDERS} reminders"
                            );
                            mid_turn = None;
                        }
                    }
                    let delivered = tool_results
                        .last()
                        .map(|r| r.user_messages.clone())
                        .unwrap_or_default();
                    input = input.merge_tool_results(output, tool_results);
                    ctx.carry_steer_handoffs(&mut input);
                    if !delivered.is_empty() {
                        let model = input.role().model();
                        let forces = model.forces_mid_turn_reply() && !app.dry_run;
                        let reminds = model.reminds_unanswered_mid_turn_messages();
                        // The forced request goes out before any checkpoint:
                        // its reply has to land on the round still in flight.
                        if forces {
                            input.set_reply_only(true);
                            continue;
                        }
                        if reminds {
                            let mut messages =
                                mid_turn.take().map(|s| s.messages).unwrap_or_default();
                            messages.extend(delivered);
                            mid_turn = Some(MidTurnReply {
                                messages,
                                reminders: 0,
                            });
                        }
                    }
                    let (next, checkpoint) = ctx.maybe_checkpoint_tool_loop(input)?;
                    input = next;
                    if let Some(checkpoint) = checkpoint {
                        emit_notice(
                            ui.as_ref(),
                            NoticeKind::Checkpoint,
                            format!(
                                "\n📎 {}",
                                dim_notice_color(app.as_ref()).italic().paint(format!(
                                    "Checkpointed {} tool results (~{} tokens) to the session; the tool loop continues.",
                                    checkpoint.committed_results, checkpoint.committed_tokens
                                ))
                            ),
                            Origin::from(&*ctx),
                        );
                        retried_after_compress = false;
                    }
                    continue;
                }
            }

            // The guardrail must not run on an interrupted turn: its reminders
            // would be saved as phantom exchanges and, in a session, its
            // force-terminate would cancel the background tasks the user chose to
            // leave running; without one, the arm cancels them itself.
            if interrupted {
                emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);
            } else {
                match check_pending_tasks_guardrail(ctx) {
                    GuardrailAction::Inject(prompt) => {
                        input = Input::from_str(ctx, &prompt, None)?;
                        retried_after_compress = false;
                        continue;
                    }
                    GuardrailAction::ForceTerminate(ids) => {
                        warn!(
                            "Pending-agent guardrail force-cancelled {} agent(s) after max reminders: {:?}",
                            ids.len(),
                            ids
                        );
                    }
                    GuardrailAction::NoAction => {}
                }
            }
            let policy = ctx.continue_policy();
            let next = if abort_signal.aborted_ctrlc() {
                None
            } else {
                ctx.edit_todos(|t| t.next_continuation(&policy))
            };
            if let Some(next) = next {
                emit_notice(
                    ui.as_ref(),
                    NoticeKind::AutoContinue,
                    format!(
                        "\n📋 {}",
                        dim_notice_color(app.as_ref()).italic().paint(format!(
                            "Auto-continuing ({}/{}): {} incomplete todo(s) remain",
                            next.count, policy.max, next.remaining
                        ))
                    ),
                    Origin::from(&*ctx),
                );
                input = Input::from_str(ctx, &next.text, None)?;
                retried_after_compress = false;
                continue;
            }

            settle_turn(ctx, app.as_ref()).await;

            let agent_can_continue_after_compress =
                ctx.todo().would_continue(&ctx.continue_policy()) && !abort_signal.aborted_ctrlc();

            // Auto-continue keys off the compression CONDITION, not the outcome:
            // a transiently failed compression retries at the next turn end, and
            // gating on success would stall an unattended agent at the pause
            // banner with incomplete todos.
            let compression = maybe_auto_compress(ctx, app.as_ref()).await;
            if compression.fired && agent_can_continue_after_compress {
                let policy = ctx.continue_policy();
                if let Some(next) = ctx.edit_todos(|t| t.next_continuation(&policy)) {
                    emit_notice(
                        ui.as_ref(),
                        NoticeKind::AutoContinue,
                        format!(
                            "\n📋 {}",
                            dim_notice_color(app.as_ref()).italic().paint(format!(
                                "Auto-continuing after compression ({}/{}): {} incomplete todo(s) remain",
                                next.count, policy.max, next.remaining
                            ))
                        ),
                        Origin::from(&*ctx),
                    );
                    input = Input::from_str(ctx, &next.text, None)?;
                    retried_after_compress = false;
                    continue;
                }
            }

            ui.turn_divider();
            return Ok(repl_outcome(&abort_signal));
        }
    }

    async fn run_headless(
        &mut self,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
        input: Input,
    ) -> Result<TurnOutcome> {
        let app = Arc::clone(&ctx.app.config);
        let ui = Arc::clone(&ctx.ui);

        if graph::active_agent_graph_name(ctx).is_some() {
            ctx.before_chat_completion(&input)?;
            let graph::dispatch::ChildGraphRun { result, last_run } =
                graph::run_active_agent_graph(ctx, &input, abort_signal.clone()).await?;
            // Under `--json` the reply reaches stdout only inside the
            // report.
            if !json_output() {
                emit_assistant_text(
                    ui.as_ref(),
                    app.as_ref(),
                    &result.output,
                    Origin::from(&*ctx),
                )?;
            }
            ctx.record_graph_run(app.as_ref(), &input, &result.output, last_run)?;
            return Ok(TurnOutcome::Completed);
        }

        let mut input = input;
        loop {
            // Every request of the turn passes here: its first, each tool round's, and
            // the inputs a checkpoint or the guardrail make afresh.
            ctx.settle_mesh_join(&mut input);
            ctx.apply_steering(&mut input);
            ctx.apply_envoy_note(&mut input);
            let (output, tool_results) = (self.runner)(&input, ctx, abort_signal.clone()).await?;
            ctx.commit_steer_handoffs(&input);
            ctx.after_chat_completion(app.as_ref(), &input, &output, &tool_results)?;

            // A denied question ends the run; the requester answers it, not the model.
            if worker_denied_question().is_some() {
                break;
            }

            if !tool_results.is_empty() {
                input = input.merge_tool_results(output, tool_results);
                ctx.carry_steer_handoffs(&mut input);
                let (next, _) = ctx.maybe_checkpoint_tool_loop(input)?;
                input = next;
                continue;
            }

            match check_pending_tasks_guardrail(ctx) {
                GuardrailAction::Inject(prompt) => {
                    input = Input::from_str(ctx, &prompt, None)?;
                    continue;
                }
                GuardrailAction::ForceTerminate(ids) => {
                    warn!(
                        "Pending-agent guardrail force-cancelled {} agent(s) after max reminders: {:?}",
                        ids.len(),
                        ids
                    );
                }
                GuardrailAction::NoAction => {}
            }

            break;
        }

        Ok(TurnOutcome::Completed)
    }
}

fn repl_outcome(abort_signal: &AbortSignal) -> TurnOutcome {
    if abort_signal.aborted_ctrlc() {
        TurnOutcome::Interrupted
    } else {
        TurnOutcome::Completed
    }
}

/// Messages delivered mid-turn that the model has not yet answered in
/// visible text.
struct MidTurnReply {
    messages: Vec<String>,
    reminders: u8,
}

const MAX_UNANSWERED_REMINDERS: u8 = 2;

fn has_visible_text(output: &str) -> bool {
    !strip_think_tag(output).trim().is_empty()
}

/// The end-of-turn bookkeeping every completed turn shares, graph run or
/// chat: the continuation counter resets, the pause banner is emitted and a
/// temp session gets its autoname.
async fn settle_turn(ctx: &mut RequestContext, app: &AppConfig) {
    ctx.edit_todos(TodoState::end_turn);
    emit_pause_banner(ctx);
    autoname_with_notice(ctx, app).await;
}

/// Names a temp session that is due for it, announcing the request on
/// `ctx.ui` first. A failed autoname is logged and not retried in this
/// process; the session keeps its temp name.
pub(crate) async fn autoname_with_notice(ctx: &mut RequestContext, app: &AppConfig) {
    if !ctx.maybe_autoname_session() {
        return;
    }
    emit_notice(
        ctx.ui.as_ref(),
        NoticeKind::Autoname,
        format!(
            "\n📢 {}",
            dim_notice_color(app)
                .italic()
                .paint("Autonaming the session."),
        ),
        Origin::from(&*ctx),
    );
    let result = ctx.autoname_session(app).await;
    if let Some(session) = ctx.session.as_mut() {
        session.set_autonaming(false);
        if result.is_err() {
            session.mark_autoname_failed();
        }
    }
    if let Err(err) = result {
        warn!("Failed to autoname the session: {err:#}");
    }
}

pub(crate) struct AutoCompressOutcome {
    pub(crate) fired: bool,
    pub(crate) succeeded: bool,
}

pub(crate) async fn maybe_auto_compress(
    ctx: &mut RequestContext,
    app: &AppConfig,
) -> AutoCompressOutcome {
    let keep = ctx.compression_keep_policy(None);
    let should_compress = ctx.session.as_ref().is_some_and(|session| {
        session.needs_compression(app.compression_threshold, keep)
            || session.safety_valve_triggered(
                app.compression_safety_valve,
                keep,
                ctx.last_prompt_token_usage,
            )
    });
    if !should_compress {
        return AutoCompressOutcome {
            fired: false,
            succeeded: false,
        };
    }
    AutoCompressOutcome {
        fired: true,
        succeeded: run_auto_compress(ctx, app).await,
    }
}

pub(crate) async fn run_auto_compress(ctx: &mut RequestContext, app: &AppConfig) -> bool {
    if let Some(session) = ctx.session.as_mut() {
        session.set_compressing(true);
    }

    emit_notice(
        ctx.ui.as_ref(),
        NoticeKind::Compress,
        format!(
            "\n📢 {}",
            dim_notice_color(app)
                .italic()
                .paint("Compressing the session."),
        ),
        Origin::from(&*ctx),
    );

    let compressed = auto_compress_session(ctx, app).await;
    if let Some(session) = ctx.session.as_mut() {
        session.set_compressing(false);
    }
    compressed
}

/// A context-overflow rejection is proof the prompt is too big even when the
/// model declares no window for the valve to measure against, so it earns
/// the same compress-and-retry as a tripped valve, provided there is a
/// session with something to fold.
pub(crate) async fn compress_for_error_retry(
    ctx: &mut RequestContext,
    app: &AppConfig,
    already_retried: bool,
    abort_signal: &AbortSignal,
    err: &Error,
) -> bool {
    if already_retried || abort_signal.aborted() {
        return false;
    }
    let keep = ctx.compression_keep_policy(None);
    let valve_triggered = ctx.session.as_ref().is_some_and(|session| {
        session.safety_valve_triggered(
            app.compression_safety_valve,
            keep,
            ctx.last_prompt_token_usage,
        )
    });
    let compressible = ctx.session.as_ref().is_some_and(Session::has_user_messages);
    (valve_triggered || (compressible && graph::is_context_overflow_error(err)))
        && run_auto_compress(ctx, app).await
}

pub(crate) async fn auto_compress_session(ctx: &mut RequestContext, app: &AppConfig) -> bool {
    match ctx.compress_session().await {
        Ok(()) => {
            hooks::fire(
                HookEvent::SessionCompressed,
                ctx,
                &hooks::role_extras(ctx),
                None,
            );
            true
        }
        Err(err) => {
            warn!("Failed to compress the session: {err:#}");
            emit_notice(
                ctx.ui.as_ref(),
                NoticeKind::Compress,
                format!("\n{}", compression_failure_notice(app, &err)),
                Origin::from(&*ctx),
            );
            false
        }
    }
}

pub(crate) fn compression_failure_notice(app: &AppConfig, err: &Error) -> String {
    dim_notice_color(app)
        .italic()
        .paint(format!("⚠️ Compression failed: {err:#}"))
        .to_string()
}

pub(crate) fn dim_notice_color(app: &AppConfig) -> nu_ansi_term::Color {
    if app.light_theme() {
        nu_ansi_term::Color::LightGray
    } else {
        nu_ansi_term::Color::DarkGray
    }
}

pub(crate) fn spawn_turn_interrupt_bridge(abort_signal: &AbortSignal) -> TaskCancelGuard {
    let signal = abort_signal.clone();
    TaskCancelGuard::spawn_one(async move { wait_user_interrupt(Some(&signal)).await })
}

pub(crate) fn pause_banner_text(ctx: &RequestContext) -> Option<String> {
    let reason = ctx.todo().paused()?;
    if !ctx.todo().list().has_incomplete() {
        return None;
    }
    let remaining = ctx.todo().list().incomplete_count();
    Some(format!(
        "Auto-continue paused, awaiting user ({remaining} incomplete todo(s) preserved): {reason}"
    ))
}

pub(crate) fn emit_pause_banner(ctx: &RequestContext) {
    if let Some(text) = pause_banner_text(ctx) {
        emit_notice(
            ctx.ui.as_ref(),
            NoticeKind::AutoContinue,
            format!(
                "\n⏸ {}",
                dim_notice_color(&ctx.app.config).italic().paint(text)
            ),
            Origin::from(ctx),
        );
    }
}

pub(crate) fn interrupted_turn_notice(ctx: &RequestContext) -> Option<String> {
    let running: Vec<String> = pending_tasks(ctx)
        .into_iter()
        .filter(|task| !task.finished)
        .map(|task| {
            let kind = match task.kind {
                TaskKind::Agent => "agent",
                TaskKind::Job => "job",
            };
            format!("{} ({kind})", task.id)
        })
        .collect();
    if running.is_empty() {
        // Grandchild-only activity has no top-level id to list, but it is
        // what the second Ctrl-C would cancel, so the notice must still
        // agree with `latch_prompt_interrupt`.
        let has_active_tasks = ctx
            .supervisor
            .as_ref()
            .is_some_and(|supervisor| supervisor.read().has_active_tasks());
        if has_active_tasks {
            return Some("Turn interrupted; background work is still running. Press Ctrl-C again to cancel it, or type to continue.".into());
        }
        return None;
    }
    Some(format!(
        "Turn interrupted; {} background task(s) still running: {}. Press Ctrl-C again to cancel them, or type to continue.",
        running.len(),
        running.join(", ")
    ))
}

/// The notice for a Ctrl-C that ended the turn, whichever way the turn ended.
/// In the REPL without a session the press also cancels the turn's
/// background work; in a session it leaves that work for a second press.
/// The full-screen UI never cancels it here, because its task roster lets
/// the user cancel each task later.
pub(crate) async fn turn_interrupt_notice(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
) -> Option<String> {
    if ctx.session.is_none() && !crate::tui::active() {
        cancel_sessionless_turn_tasks(ctx, abort_signal).await
    } else {
        interrupted_turn_notice(ctx)
    }
}

/// Awaits a step that runs before the turn's request, such as the RAG
/// lookup, so a Ctrl-C that fails it shows the same notice (and, without a
/// session, cancels the same background work) as an aborted request.
pub(crate) async fn interruptible_step<T>(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    step: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = step.await;
    if result.is_err() && abort_signal.aborted_ctrlc() {
        emit_turn_notice(ctx, turn_interrupt_notice(ctx, abort_signal).await);
    }
    result
}

/// The notice for a sessionless turn whose interrupt is cancelling
/// `unfinished` top-level tasks; zero means only a sub-agent's own children
/// were live, which have no top-level id to count.
fn sessionless_cancelling_notice(unfinished: usize) -> String {
    if unfinished == 0 {
        return "Turn interrupted; cancelling the background work.".into();
    }
    format!("Turn interrupted; cancelling {unfinished} background task(s).")
}

/// The notice for agents that had not stopped when the cancel wait of
/// `wait` gave up.
pub(crate) fn sessionless_still_running_notice(names: &[String], wait: Duration) -> String {
    format!(
        "{} background agent(s) still running after {}s: {}. Press Ctrl-C again at the idle prompt to cancel them.",
        names.len(),
        wait.as_secs(),
        names.join(", ")
    )
}

/// Without a session the next prompt carries no history of what this turn
/// started, so the interrupt that ended the turn also cancels that work and
/// waits for the agents to finish. The cancel is announced before the wait,
/// which can take seconds; returns the notice naming the agents still
/// running when the wait gave up, or `None` when nothing was running or
/// everything stopped in time.
pub(crate) async fn cancel_sessionless_turn_tasks(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
) -> Option<String> {
    let supervisor = ctx.supervisor.clone()?;
    let has_active_tasks = supervisor.read().has_active_tasks();
    if !has_active_tasks {
        return None;
    }
    let unfinished = pending_tasks(ctx)
        .into_iter()
        .filter(|task| !task.finished)
        .count();
    latch_prompt_interrupt(abort_signal, &supervisor);
    emit_turn_notice(
        ctx,
        Some(
            ctx.render_hints(&sessionless_cancelling_notice(unfinished))
                .into_owned(),
        ),
    );
    ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
    let mut still_running: Vec<String> = {
        let supervisor = supervisor.read();
        supervisor
            .list_agents()
            .into_iter()
            .filter(|(id, _)| supervisor.is_finished(id) == Some(false))
            .map(|(id, _)| id.to_string())
            .collect()
    };
    if still_running.is_empty() {
        return None;
    }
    still_running.sort();
    Some(
        ctx.render_hints(&sessionless_still_running_notice(
            &still_running,
            EXIT_CANCEL_WAIT,
        ))
        .into_owned(),
    )
}

fn emit_turn_notice(ctx: &RequestContext, notice: Option<String>) {
    if let Some(text) = notice {
        #[cfg(test)]
        turn_notice_sink::record(&text);
        emit_notice(
            ctx.ui.as_ref(),
            NoticeKind::Interrupted,
            format!(
                "\n⏸ {}",
                dim_notice_color(&ctx.app.config).italic().paint(text)
            ),
            Origin::from(ctx),
        );
    }
}

/// Records every notice `emit_turn_notice` shows on the current thread, so
/// a test running the turn on its own runtime thread reads only its own.
#[cfg(test)]
pub(crate) mod turn_notice_sink {
    use std::cell::RefCell;

    thread_local! {
        static NOTICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(text: &str) {
        NOTICES.with(|notices| notices.borrow_mut().push(text.to_string()));
    }

    /// Removes and returns everything this thread recorded so far.
    pub(crate) fn drain() -> Vec<String> {
        NOTICES.with(|notices| notices.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::test_fakes::{FixedReplyClient, RecordingChatClient};
    use crate::client::{
        ChatCompletionsOutput, MessageContent, MessageRole, Model, ModelData,
        call_chat_completions, call_chat_completions_streaming,
    };
    use crate::config::{AppState, WorkingMode};
    use crate::events::{Event, RecordingSink};
    use crate::function::jobs::RingBuf;
    use crate::function::user_interaction::{WorkerRunGuard, handle_user_tool};
    use crate::function::{ToolCall, ToolResult, eval_tool_calls};
    use crate::graph::llm::CompletionFuture;
    use crate::graph::llm::test_support::{boxed_completion, completion_runner};
    use crate::supervisor::mailbox::Inbox;
    use crate::supervisor::notification::{FORCED_REPLY_RESUME_TEXT, SystemNotification};
    use crate::supervisor::{AgentHandle, JobHandle, JobResult, JobState, JobStatus, Supervisor};
    use crate::utils::create_abort_signal;
    use parking_lot::{Mutex, RwLock};
    use serde_json::{Value, json};
    use serial_test::serial;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn silent_ctx() -> RequestContext {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.ui = Arc::new(crate::turn::SilentSink);
        ctx
    }

    fn silent_child_ctx(agent_id: &str) -> RequestContext {
        let mut ctx = silent_ctx();
        ctx.self_agent_id = Some(agent_id.to_string());
        ctx.current_depth = 1;
        ctx
    }

    fn child_origin(agent_id: &str) -> Origin {
        Origin {
            agent_id: Some(agent_id.to_string()),
            depth: 1,
            node: None,
        }
    }

    async fn drive(
        ctx: &mut RequestContext,
        mode: TurnMode,
        text: &str,
        runner: &mut CompletionRunner<'_>,
    ) -> TurnOutcome {
        let input = Input::from_str(ctx, text, None).unwrap();
        let mut driver = TurnDriver { runner, mode };
        driver
            .run_turn(ctx, create_abort_signal(), input, false, None)
            .await
            .unwrap()
    }

    #[test]
    #[serial]
    fn pause_banner_is_published_as_an_auto_continue_notice() {
        let mut ctx = silent_ctx();
        ctx.edit_todos(|t| t.add("pending work", None)).unwrap();
        ctx.edit_todos(|t| t.pause("probe-pause-x7x"));
        let sink = RecordingSink::install();

        emit_pause_banner(&ctx);

        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| {
                matches!(event, Event::Notice { text, .. } if text.contains("probe-pause-x7x"))
            })
            .collect();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert!(matches!(
            &recorded[0],
            Event::Notice {
                kind: NoticeKind::AutoContinue,
                text,
                ..
            } if text.starts_with("\n⏸ ")
        ));
    }

    #[test]
    #[serial]
    fn a_child_context_notice_carries_its_agent_id_and_depth() {
        let mut ctx = silent_child_ctx("child-notice-x7x");
        ctx.edit_todos(|t| t.add("pending work", None)).unwrap();
        ctx.edit_todos(|t| t.pause("probe-child-pause-x7x"));
        let sink = RecordingSink::install();

        emit_pause_banner(&ctx);

        let origins: Vec<Origin> = sink
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Notice { text, origin, .. } if text.contains("probe-child-pause-x7x") => {
                    Some(origin)
                }
                _ => None,
            })
            .collect();
        assert_eq!(origins, vec![child_origin("child-notice-x7x")]);
    }

    #[tokio::test]
    async fn a_failed_autoname_is_not_retried_on_the_next_turn() {
        let mut ctx = silent_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut session = Session::default();
        session.set_name(crate::config::TEMP_SESSION_NAME.to_string());
        session.set_save_session(Some(true));
        session.add_message(&input, "hello").unwrap();
        ctx.session = Some(session);
        let app = Arc::clone(&ctx.app.config);
        assert!(ctx.session.as_ref().unwrap().need_autoname());

        autoname_with_notice(&mut ctx, &app).await;

        assert_eq!(ctx.session.as_ref().unwrap().autoname(), None);
        assert!(!ctx.maybe_autoname_session());
    }

    #[tokio::test]
    #[serial]
    async fn repl_turn_publishes_the_pause_banner_when_auto_continue_is_paused() {
        let mut ctx = silent_ctx();
        ctx.edit_todos(|t| t.add("pending work", None)).unwrap();
        ctx.edit_todos(|t| t.pause("probe-driver-pause-x7x"));
        let mut runner = completion_runner(|_input, _ctx, _abort| {
            boxed_completion(async { Ok(("done".to_string(), vec![])) })
        });
        let sink = RecordingSink::install();

        let outcome = drive(&mut ctx, TurnMode::Repl, "hi", &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| {
                matches!(event, Event::Notice { text, .. } if text.contains("probe-driver-pause-x7x"))
            })
            .collect();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert!(matches!(
            &recorded[0],
            Event::Notice {
                kind: NoticeKind::AutoContinue,
                ..
            }
        ));
    }

    fn auto_continue_ctx(max: usize) -> RequestContext {
        let mut ctx = silent_ctx();
        ctx.update_app_config(|app| {
            app.function_calling_support = true;
            app.auto_continue = true;
            app.max_auto_continues = max;
            app.dry_run = true;
        });
        ctx.edit_todos(|t| t.init("Ship feature"));
        ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
        ctx.edit_todos(|t| t.add("Write tests", None)).unwrap();
        ctx
    }

    fn auto_continue_notices(sink: &RecordingSink) -> Vec<String> {
        sink.drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Notice {
                    kind: NoticeKind::AutoContinue,
                    text,
                    ..
                } if text.contains("Auto-continuing") => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[serial]
    async fn incomplete_todos_continue_the_turn_until_the_max() {
        let mut ctx = auto_continue_ctx(2);
        let expected = format!(
            "{}\n\n{}",
            ctx.continue_policy().prompt,
            ctx.todo().list().render_for_model()
        );
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&inputs);
        let mut runner = completion_runner(move |input, _ctx, _abort| {
            seen.lock().push(input.text());
            boxed_completion(async { Ok(("done".to_string(), vec![])) })
        });
        let sink = RecordingSink::install();

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(
            *inputs.lock(),
            vec!["hi".to_string(), expected.clone(), expected]
        );
        let notices = auto_continue_notices(&sink);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].contains("Auto-continuing (1/2): 2 incomplete todo(s) remain"),
            "{notices:?}"
        );
        assert!(
            notices[1].contains("Auto-continuing (2/2): 2 incomplete todo(s) remain"),
            "{notices:?}"
        );
        assert_eq!(ctx.todo().continues(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_compression_at_turn_end_buys_exactly_one_more_continue() {
        let mut ctx = auto_continue_ctx(1);
        ctx.update_app_config(|app| {
            app.compression_threshold = 1000;
            app.compression_keep_last = 1;
        });
        let mut session = Session::default();
        session.set_model(Model::new("openai", "test-compress-model"));
        ctx.session = Some(session);
        ctx.test_summary_fetch = Some(Arc::new(|_: &str| "summary".to_string()));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        // The history only outgrows the threshold during the final request,
        // so the loop-top compression cannot fold it before the turn ends.
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                let bulk = Input::from_str(ctx, &"word ".repeat(5000), None).unwrap();
                let session = ctx.session.as_mut().unwrap();
                session.add_message(&bulk, "ok").unwrap();
                session.update_tokens();
            }
            boxed_completion(async { Ok(("done".to_string(), vec![])) })
        });
        let sink = RecordingSink::install();

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let notices = auto_continue_notices(&sink);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].contains("Auto-continuing (1/1): 2 incomplete todo(s) remain"),
            "{notices:?}"
        );
        assert!(
            notices[1]
                .contains("Auto-continuing after compression (1/1): 2 incomplete todo(s) remain"),
            "{notices:?}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn headless_turn_publishes_the_printed_reply_as_assistant_text() {
        let mut ctx = silent_ctx();
        let reply = "probe-driver-plain-reply-x7x";
        let client = Arc::new(FixedReplyClient::new(reply));
        let mut runner = completion_runner(move |input, ctx, abort| {
            let client = Arc::clone(&client);
            boxed_completion(async move {
                ctx.before_chat_completion(input)?;
                call_chat_completions(input, true, false, client.as_ref(), ctx, abort).await
            })
        });
        let sink = RecordingSink::install();

        let outcome = drive(&mut ctx, TurnMode::Headless, "hi", &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::AssistantText { text, .. } if text == reply))
            .collect();
        assert_eq!(
            recorded,
            vec![Event::AssistantText {
                text: reply.to_string(),
                markdown: true,
                origin: Origin::detached(),
            }]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_child_context_assistant_text_carries_its_agent_id_and_depth() {
        let mut ctx = silent_child_ctx("child-text-x7x");
        let reply = "probe-driver-child-reply-x7x";
        let client = Arc::new(FixedReplyClient::new(reply));
        let mut runner = completion_runner(move |input, ctx, abort| {
            let client = Arc::clone(&client);
            boxed_completion(async move {
                ctx.before_chat_completion(input)?;
                call_chat_completions(input, true, false, client.as_ref(), ctx, abort).await
            })
        });
        let sink = RecordingSink::install();

        let outcome = drive(&mut ctx, TurnMode::Headless, "hi", &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::AssistantText { text, .. } if text == reply))
            .collect();
        assert_eq!(
            recorded,
            vec![Event::AssistantText {
                text: reply.to_string(),
                markdown: true,
                origin: child_origin("child-text-x7x"),
            }]
        );
    }

    #[tokio::test]
    #[serial]
    async fn repl_turn_publishes_each_streamed_delta() {
        let mut ctx = silent_ctx();
        let reply = "probe-driver-stream-delta-x7x";
        let client = Arc::new(FixedReplyClient::new(reply));
        let mut runner = completion_runner(move |input, ctx, abort| {
            let client = Arc::clone(&client);
            boxed_completion(async move {
                ctx.before_chat_completion(input)?;
                call_chat_completions_streaming(input, client.as_ref(), ctx, abort).await
            })
        });
        let sink = RecordingSink::install();

        let outcome = drive(&mut ctx, TurnMode::Repl, "hi", &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        let deltas: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::TextDelta { text, .. } if text == reply))
            .collect();
        assert_eq!(
            deltas,
            vec![Event::TextDelta {
                text: reply.to_string(),
                origin: Origin::detached(),
            }]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_child_context_text_delta_carries_its_agent_id_and_depth() {
        let mut ctx = silent_child_ctx("child-delta-x7x");
        let reply = "probe-driver-child-delta-x7x";
        let client = Arc::new(FixedReplyClient::new(reply));
        let mut runner = completion_runner(move |input, ctx, abort| {
            let client = Arc::clone(&client);
            boxed_completion(async move {
                ctx.before_chat_completion(input)?;
                call_chat_completions_streaming(input, client.as_ref(), ctx, abort).await
            })
        });
        let sink = RecordingSink::install();

        let outcome = drive(&mut ctx, TurnMode::Headless, "hi", &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        let deltas: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::TextDelta { text, .. } if text == reply))
            .collect();
        assert_eq!(
            deltas,
            vec![Event::TextDelta {
                text: reply.to_string(),
                origin: child_origin("child-delta-x7x"),
            }]
        );
    }

    /// A line the user queued mid-turn rides on the last tool result of
    /// the round that follows it, so the model reads it before its next
    /// step.
    #[tokio::test]
    #[serial]
    async fn a_queued_user_message_reaches_the_model_at_the_next_tool_round() {
        let mut ctx = silent_ctx();
        let probe = "queued-probe-x7x";
        ctx.notification_queue
            .push(SystemNotification::user_message(probe));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => boxed_completion(async move {
                    let call = ToolCall::new(
                        "unknown_tool".to_string(),
                        json!({}),
                        Some("id-1".to_string()),
                    );
                    let results = eval_tool_calls(ctx, vec![call]).await?;
                    Ok((String::new(), results))
                }),
                _ => {
                    let results = &input
                        .tool_calls()
                        .as_ref()
                        .expect("the second call carries the first round's results")
                        .tool_results;
                    let notifications = &results.last().unwrap().output["system_notifications"];
                    assert_eq!(notifications[0]["event"], "user_message");
                    assert_eq!(notifications[0]["text"], probe);
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
            }
        });

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drive(&mut ctx, TurnMode::Repl, "hi", &mut runner),
        )
        .await
        .expect("the two-round turn did not finish within 5s");

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A `user__input` a worker run denies ends the headless turn on that round: the
    /// round's results are never sent back, so the model sees exactly one request.
    #[tokio::test]
    #[serial]
    async fn a_worker_run_denial_ends_the_headless_turn_after_one_call() {
        let _worker = WorkerRunGuard::set(true);
        let mut ctx = silent_ctx();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            seen.fetch_add(1, Ordering::SeqCst);
            boxed_completion(async move {
                let args = json!({ "question": "which branch? wd-7q" });
                let output = handle_user_tool(ctx, "user__input", &args).await?;
                let call = ToolCall::new("user__input".to_string(), args, Some("id-1".to_string()));
                Ok((String::new(), vec![ToolResult::new(call, output)]))
            })
        });

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            drive(&mut ctx, TurnMode::Headless, "hi", &mut runner),
        )
        .await
        .expect("the denied turn did not finish within 5s");

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            worker_denied_question().as_deref(),
            Some("which branch? wd-7q")
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_turn_declares_the_envoy_note_tool_and_serves_the_note_before_it_ends() {
        use crate::function::mesh::envoy_note::{self, note_taking_ctx};

        const NOTE: &str = "Chose the streaming parser";
        let mut ctx = note_taking_ctx();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            let declared = input
                .declared_function_names()
                .contains(&envoy_note::name());
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => boxed_completion(async move {
                    assert!(declared, "the first request declares the tool");
                    let call = ToolCall::new(
                        envoy_note::name(),
                        json!({"text": NOTE}),
                        Some("id-1".to_string()),
                    );
                    let results = eval_tool_calls(ctx, vec![call]).await?;
                    assert_eq!(results[0].output["status"], "ok", "{:?}", results[0]);
                    Ok((String::new(), results))
                }),
                _ => {
                    let served = ctx
                        .app
                        .mesh
                        .brief()
                        .map(|brief| brief.text.clone())
                        .unwrap_or_default();
                    assert!(
                        served.contains(&format!("## Notes from the session\n{NOTE}")),
                        "{served}"
                    );
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// One tool round through `eval_tool_calls`, so a queued user line is
    /// delivered on its last result.
    fn tool_round<'a>(ctx: &'a mut RequestContext, text: &str) -> CompletionFuture<'a> {
        let text = text.to_string();
        boxed_completion(async move {
            let call = ToolCall::new(
                "unknown_tool".to_string(),
                json!({}),
                Some("id-1".to_string()),
            );
            let results = eval_tool_calls(ctx, vec![call]).await?;
            Ok((text, results))
        })
    }

    fn sent_messages(input: &Input) -> Vec<crate::client::Message> {
        input
            .prepare_completion_data(input.role().model(), false)
            .unwrap()
            .messages
    }

    fn last_result(input: &Input) -> ToolResult {
        input
            .tool_calls()
            .as_ref()
            .expect("the input carries the tool rounds")
            .tool_results
            .last()
            .unwrap()
            .clone()
    }

    async fn drive_scripted(
        ctx: &mut RequestContext,
        runner: &mut CompletionRunner<'_>,
    ) -> TurnOutcome {
        tokio::time::timeout(
            Duration::from_secs(5),
            drive(ctx, TurnMode::Repl, "hi", runner),
        )
        .await
        .expect("the scripted turn did not finish within 5s")
    }

    fn claude_ctx() -> RequestContext {
        let mut ctx = silent_ctx();
        ctx.model = Model::new("claude", "claude-sonnet-4-5");
        ctx
    }

    #[tokio::test]
    #[serial]
    async fn a_delivered_message_gets_a_text_only_request_and_its_reply_is_kept() {
        let _config = crate::testing::TestConfigDirGuard::new("turn-driver-forced-reply");
        let mut ctx = claude_ctx();
        let mut session = Session::default();
        session.set_model(ctx.model.clone());
        ctx.session = Some(session);
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => {
                    assert!(!input.reply_only());
                    tool_round(ctx, "")
                }
                2 => {
                    assert!(input.reply_only());
                    boxed_completion(async { Ok(("Working on it.".to_string(), vec![])) })
                }
                _ => {
                    assert!(!input.reply_only());
                    let tail: Vec<_> = sent_messages(input)
                        .iter()
                        .rev()
                        .take(2)
                        .map(|m| (m.role, m.content.to_text()))
                        .collect();
                    assert_eq!(
                        tail,
                        vec![
                            (MessageRole::User, FORCED_REPLY_RESUME_TEXT.to_string()),
                            (MessageRole::Assistant, "Working on it.".to_string()),
                        ]
                    );
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(ctx.todo().continues(), 0);
        let session = ctx.session.as_ref().unwrap();
        let [user, tool, closing] = session.messages() else {
            panic!("one exchange: {:?}", session.messages());
        };
        assert_eq!(user.content.to_text(), "hi");
        let MessageContent::ToolCalls(tool_calls) = &tool.content else {
            panic!("{tool:?}");
        };
        let result = tool_calls.tool_results.last().unwrap();
        assert_eq!(result.user_messages, vec!["status?".to_string()]);
        assert_eq!(result.forced_reply.as_deref(), Some("Working on it."));
        assert_eq!(closing.content.to_text(), "done");
        let saved = serde_yaml::to_string(session.messages()).unwrap();
        assert!(!saved.contains(FORCED_REPLY_RESUME_TEXT), "{saved}");
    }

    #[tokio::test]
    #[serial]
    async fn ctrl_c_during_the_text_only_request_ends_the_turn() {
        let mut ctx = claude_ctx();
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |_input, ctx, abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => tool_round(ctx, ""),
                _ => boxed_completion(async move {
                    abort.set_ctrlc();
                    Ok(("Work".to_string(), vec![]))
                }),
            }
        });
        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Interrupted);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let kept = ctx
            .last_message
            .as_ref()
            .expect("the interrupted turn is kept");
        assert!(last_result(&kept.input).forced_reply.is_none());
        assert!(!kept.input.reply_only());
    }

    /// A tool round large enough that an 8k-window session checkpoints it.
    fn big_tool_round<'a>(ctx: &'a mut RequestContext) -> CompletionFuture<'a> {
        boxed_completion(async move {
            let call = ToolCall::new(
                "unknown_tool".to_string(),
                json!({}),
                Some("id-1".to_string()),
            );
            let mut results = eval_tool_calls(ctx, vec![call]).await?;
            for result in &mut results {
                result.output = json!("x".repeat(20_000));
            }
            Ok((String::new(), results))
        })
    }

    #[tokio::test]
    #[serial]
    async fn the_text_only_request_goes_out_before_a_due_checkpoint() {
        let _config = crate::testing::TestConfigDirGuard::new("turn-driver-checkpoint");
        let mut ctx = silent_ctx();
        let mut data = ModelData::new("small-window");
        data.max_input_tokens = Some(8_000);
        let model = Model::from_config("claude", &[data]).remove(0);
        ctx.model = model.clone();
        let mut session = Session::default();
        session.set_model(model);
        ctx.session = Some(session);
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            let committed = ctx.session.as_ref().unwrap().messages().len();
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => big_tool_round(ctx),
                2 => {
                    assert!(input.reply_only());
                    assert_eq!(committed, 0, "no checkpoint before the forced request");
                    assert_eq!(
                        last_result(input).user_messages,
                        vec!["status?".to_string()]
                    );
                    boxed_completion(async { Ok(("Working on it.".to_string(), vec![])) })
                }
                3 => {
                    assert!(!input.reply_only());
                    assert_eq!(committed, 0);
                    assert_eq!(
                        last_result(input).forced_reply.as_deref(),
                        Some("Working on it.")
                    );
                    big_tool_round(ctx)
                }
                4 => {
                    assert!(input.tool_calls().is_none(), "the later round checkpointed");
                    let messages = ctx.session.as_ref().unwrap().messages();
                    let [_, tool, _] = messages else {
                        panic!("one checkpointed exchange: {messages:?}");
                    };
                    let MessageContent::ToolCalls(tool_calls) = &tool.content else {
                        panic!("{tool:?}");
                    };
                    assert_eq!(
                        tool_calls.tool_results[0].forced_reply.as_deref(),
                        Some("Working on it.")
                    );
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
                n => panic!("unexpected call {n}"),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    #[serial]
    async fn an_empty_forced_reply_is_retried_with_tools_and_not_reminded() {
        let mut ctx = claude_ctx();
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => tool_round(ctx, ""),
                2 => {
                    assert!(input.reply_only());
                    boxed_completion(async { Ok(("<think>hidden</think>".to_string(), vec![])) })
                }
                3 => {
                    assert!(!input.reply_only());
                    assert!(last_result(input).forced_reply.is_none());
                    assert!(
                        sent_messages(input)
                            .iter()
                            .all(|m| m.content.to_text() != FORCED_REPLY_RESUME_TEXT)
                    );
                    tool_round(ctx, "")
                }
                4 => {
                    assert!(!input.reply_only());
                    assert!(last_result(input).unanswered_user_messages.is_empty());
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
                n => panic!("unexpected call {n}"),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    fn bedrock_ctx() -> RequestContext {
        let mut ctx = silent_ctx();
        ctx.model = Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0");
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        ctx
    }

    #[tokio::test]
    #[serial]
    async fn claude_on_bedrock_gets_at_most_two_reminders_over_tool_only_rounds() {
        let mut ctx = bedrock_ctx();
        let reminded = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&reminded);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            let call = seen.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(!input.reply_only());
            if call > 1 {
                record
                    .lock()
                    .push(last_result(input).unanswered_user_messages.len());
            }
            match call {
                1..=4 => tool_round(ctx, ""),
                _ => boxed_completion(async { Ok(("done".to_string(), vec![])) }),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        assert_eq!(*reminded.lock(), vec![0, 1, 1, 0]);
    }

    #[tokio::test]
    #[serial]
    async fn claude_on_bedrock_stops_being_reminded_after_a_visible_reply() {
        let mut ctx = bedrock_ctx();
        let reminded = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&reminded);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            let call = seen.fetch_add(1, Ordering::SeqCst) + 1;
            if call > 1 {
                record
                    .lock()
                    .push(last_result(input).unanswered_user_messages.len());
            }
            match call {
                1 => tool_round(ctx, ""),
                2 => tool_round(ctx, "Working on it."),
                3 => tool_round(ctx, ""),
                _ => boxed_completion(async { Ok(("done".to_string(), vec![])) }),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(*reminded.lock(), vec![0, 0, 0]);
    }

    #[tokio::test]
    #[serial]
    async fn an_openai_model_gets_neither_a_forced_request_nor_reminders() {
        let mut ctx = silent_ctx();
        ctx.model = Model::new("openai", "gpt-4o");
        ctx.notification_queue
            .push(SystemNotification::user_message("status?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            assert!(!input.reply_only());
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => tool_round(ctx, ""),
                2 => {
                    assert_eq!(
                        last_result(input).user_messages,
                        vec!["status?".to_string()]
                    );
                    tool_round(ctx, "")
                }
                3 => {
                    assert!(last_result(input).unanswered_user_messages.is_empty());
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
                n => panic!("unexpected call {n}"),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    #[serial]
    async fn a_message_queued_during_the_forced_request_is_forced_at_the_next_round() {
        let mut ctx = claude_ctx();
        ctx.notification_queue
            .push(SystemNotification::user_message("first?"));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => tool_round(ctx, ""),
                2 => {
                    assert!(input.reply_only());
                    ctx.notification_queue
                        .push(SystemNotification::user_message("second?"));
                    boxed_completion(async { Ok(("reply one".to_string(), vec![])) })
                }
                3 => {
                    assert!(!input.reply_only());
                    tool_round(ctx, "")
                }
                4 => {
                    assert!(input.reply_only());
                    assert_eq!(
                        last_result(input).user_messages,
                        vec!["second?".to_string()]
                    );
                    boxed_completion(async { Ok(("reply two".to_string(), vec![])) })
                }
                5 => {
                    let replies: Vec<_> = input
                        .tool_calls()
                        .as_ref()
                        .unwrap()
                        .tool_results
                        .iter()
                        .map(|r| r.forced_reply.clone())
                        .collect();
                    assert_eq!(
                        replies,
                        vec![Some("reply one".to_string()), Some("reply two".to_string())]
                    );
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
                n => panic!("unexpected call {n}"),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    #[serial]
    async fn two_messages_in_one_round_get_one_forced_request() {
        let mut ctx = claude_ctx();
        ctx.notification_queue
            .push(SystemNotification::user_message("first?"));
        ctx.notification_queue
            .push(SystemNotification::user_message("second?"));
        let forced = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&forced);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |input, ctx, _abort| {
            if input.reply_only() {
                counted.fetch_add(1, Ordering::SeqCst);
                assert_eq!(last_result(input).user_messages.len(), 2);
            }
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => tool_round(ctx, ""),
                _ => boxed_completion(async { Ok(("both answered".to_string(), vec![])) }),
            }
        });

        let outcome = drive_scripted(&mut ctx, &mut runner).await;

        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(forced.load(Ordering::SeqCst), 1);
    }

    /// Registers a job that runs for a minute unless aborted.
    fn register_running_job(ctx: &mut RequestContext, id: &str) -> tokio::task::AbortHandle {
        let join_handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(JobResult {
                output: json!("done"),
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        let abort = join_handle.abort_handle();
        let supervisor = Supervisor::new(0, 3).with_max_concurrent_jobs(4);
        let supervisor = Arc::new(RwLock::new(supervisor));
        supervisor
            .write()
            .register(JobHandle {
                id: id.to_string(),
                tool: "execute_command".to_string(),
                started_at: std::time::Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
        ctx.supervisor = Some(supervisor);
        abort
    }

    /// Registers an agent that never finishes unless aborted.
    fn register_running_agent(ctx: &mut RequestContext, id: &str) -> tokio::task::AbortHandle {
        let join_handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            anyhow::bail!("the agent outlived its test")
        });
        let abort = join_handle.abort_handle();
        let supervisor = Arc::new(RwLock::new(Supervisor::new(4, 3)));
        supervisor
            .write()
            .register(AgentHandle {
                id: id.to_string(),
                agent_name: "explore".to_string(),
                depth: 1,
                inbox: Arc::new(Inbox::new()),
                abort_signal: create_abort_signal(),
                join_handle,
                child_supervisor: None,
                session_id: None,
                child_session_root: None,
                succeeded: Default::default(),
                started_at: std::time::Instant::now(),
            })
            .unwrap();
        ctx.supervisor = Some(supervisor);
        abort
    }

    fn vision_model() -> Model {
        let mut data = ModelData::new("eyes");
        data.supports_vision = true;
        Model::from_config("openai", &[data]).remove(0)
    }

    /// Drives a turn whose first reply is `wait`, sends an image line
    /// while it waits, and checks that the next request body carries the
    /// line with its placeholder in the tool message and the image itself,
    /// labeled as the user's, in the user message right after it.
    async fn assert_an_image_line_sent_mid_wait_reaches_the_next_request_body(
        ctx: &mut RequestContext,
        wait: ToolCall,
    ) {
        let shot = crate::utils::temp_file("-mid-turn-request-", ".png");
        let _shot_guard = crate::utils::fs::TempFileGuard::new(vec![shot.clone()]);
        image::RgbaImage::new(2, 2)
            .save_with_format(&shot, image::ImageFormat::Png)
            .unwrap();
        let shot = shot.display().to_string();
        let client = Arc::new(RecordingChatClient::new(
            ctx.model.clone(),
            vec![ChatCompletionsOutput {
                text: String::new(),
                tool_calls: vec![wait],
                thinking: vec![],
                display_thinking: vec![],
                usage: None,
                refusal: None,
            }],
        ));
        let recorded = Arc::clone(&client);
        let mut runner = completion_runner(move |input, ctx, abort| {
            let client = Arc::clone(&client);
            boxed_completion(async move {
                ctx.before_chat_completion(input)?;
                call_chat_completions(input, false, false, client.as_ref(), ctx, abort).await
            })
        });
        let queue = Arc::clone(&ctx.notification_queue);
        let line = shot.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            queue.push(SystemNotification::UserMessage {
                text: "look at [Image #1]".to_string(),
                images: vec![line],
            });
        });

        let finished = tokio::time::timeout(
            Duration::from_secs(10),
            drive(ctx, TurnMode::Repl, "wait on it", &mut runner),
        )
        .await;
        finished.expect("the wait did not end for the image line");

        let bodies = recorded.bodies();
        let messages = bodies.get(1).expect("no request followed the wait")["messages"]
            .as_array()
            .unwrap();
        let at = messages
            .iter()
            .position(|message| message["role"] == "tool")
            .expect("the second request has the wait's tool message");
        let output: Value =
            serde_json::from_str(messages[at]["content"].as_str().unwrap()).unwrap();
        assert_eq!(output["status"], "user_message", "{output}");
        let notification = &output["system_notifications"][0];
        assert_eq!(notification["text"], "look at [Image #1]", "{output}");
        assert_eq!(notification["images"], 1, "{output}");
        let images = &messages[at + 1];
        assert_eq!(images["role"], "user", "{images}");
        assert_eq!(
            images["content"][0]["text"],
            "Image #1 from the user's message sent mid-turn"
        );
        let url = images["content"][1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
        assert!(url.len() > "data:image/png;base64,".len(), "{url}");
    }

    #[tokio::test]
    #[serial]
    async fn an_image_line_sent_mid_wait_reaches_the_next_request_body() {
        let mut ctx = silent_ctx();
        ctx.model = vision_model();
        ctx.tool_scope.functions.append_job_functions();
        let job = register_running_job(&mut ctx, "job_wait_x7x");
        let collect = ToolCall::new(
            "job__collect".to_string(),
            json!({"id": "job_wait_x7x"}),
            Some("call_1".to_string()),
        );

        assert_an_image_line_sent_mid_wait_reaches_the_next_request_body(&mut ctx, collect).await;
        job.abort();
    }

    #[tokio::test]
    #[serial]
    async fn an_image_line_sent_mid_collect_reaches_the_next_request_body() {
        let mut ctx = silent_ctx();
        ctx.model = vision_model();
        ctx.tool_scope.functions.append_supervisor_functions();
        let agent = register_running_agent(&mut ctx, "agent_wait_x7x");
        let collect = ToolCall::new(
            "agent__collect".to_string(),
            json!({"id": "agent_wait_x7x"}),
            Some("call_1".to_string()),
        );

        assert_an_image_line_sent_mid_wait_reaches_the_next_request_body(&mut ctx, collect).await;
        agent.abort();
    }

    /// The sent event marks the line joining the next request's history,
    /// not that request succeeding: when the request then fails, the
    /// event has fired exactly once and the merged tool result the turn
    /// keeps for a retry still carries the line.
    #[tokio::test]
    #[serial]
    async fn a_queued_user_message_is_announced_once_even_when_the_next_request_fails() {
        let mut ctx = silent_ctx();
        let probe = "queued-failed-probe-x7x";
        ctx.notification_queue
            .push(SystemNotification::user_message(probe));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                1 => boxed_completion(async move {
                    let call = ToolCall::new(
                        "unknown_tool".to_string(),
                        json!({}),
                        Some("id-1".to_string()),
                    );
                    let results = eval_tool_calls(ctx, vec![call]).await?;
                    Ok((String::new(), results))
                }),
                _ => boxed_completion(async { Err(anyhow::anyhow!("the request failed")) }),
            }
        });
        let sink = RecordingSink::install();

        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut driver = TurnDriver {
            runner: &mut runner,
            mode: TurnMode::Repl,
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            driver.run_turn(&mut ctx, create_abort_signal(), input, false, None),
        )
        .await
        .expect("the failing turn did not finish within 5s");

        assert!(result.is_err(), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let sent: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::QueuedInputSent { text, .. } if text == probe))
            .collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let kept = ctx
            .last_message
            .as_ref()
            .expect("the failed request's input is kept for a retry");
        let results = &kept
            .input
            .tool_calls()
            .as_ref()
            .expect("the kept input carries the tool round")
            .tool_results;
        let notifications = &results.last().unwrap().output["system_notifications"];
        assert_eq!(notifications[0]["text"], probe);
    }

    /// An interrupt that lands during the tool round the line was merged
    /// into ends the turn there: the event has fired once and the
    /// committed tool result still carries the line for the next request.
    #[tokio::test]
    #[serial]
    async fn a_queued_user_message_survives_an_interrupt_after_it_was_merged() {
        let mut ctx = silent_ctx();
        let probe = "queued-interrupted-probe-x7x";
        ctx.notification_queue
            .push(SystemNotification::user_message(probe));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut runner = completion_runner(move |_input, ctx, abort| {
            seen.fetch_add(1, Ordering::SeqCst);
            boxed_completion(async move {
                let call = ToolCall::new(
                    "unknown_tool".to_string(),
                    json!({}),
                    Some("id-1".to_string()),
                );
                let results = eval_tool_calls(ctx, vec![call]).await?;
                abort.set_ctrlc();
                Ok((String::new(), results))
            })
        });
        let sink = RecordingSink::install();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drive(&mut ctx, TurnMode::Repl, "hi", &mut runner),
        )
        .await
        .expect("the interrupted turn did not finish within 5s");

        assert_eq!(outcome, TurnOutcome::Interrupted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let sent: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::QueuedInputSent { text, .. } if text == probe))
            .collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let kept = ctx
            .last_message
            .as_ref()
            .expect("the interrupted round is committed");
        let results = &kept
            .input
            .tool_calls()
            .as_ref()
            .expect("the committed input carries the tool round")
            .tool_results;
        let notifications = &results.last().unwrap().output["system_notifications"];
        assert_eq!(notifications[0]["text"], probe);
    }

    /// A headless turn on a top-level one-shot context over a live node that a
    /// trusted peer, granted steering, may steer.
    #[cfg(unix)]
    mod steering {
        use super::*;
        use crate::config::publish_mesh_snapshot;
        use crate::mesh::MeshSlot;
        use crate::mesh::Rfc3339;
        use crate::mesh::message::Disposition;
        use crate::mesh::pending::{InboundRecord, SteerProposal};
        use crate::mesh::snapshot::TurnState;
        use crate::mesh::steering::{SteerHandle, answer};
        use crate::mesh::test_support::envoy_model::function_calling_model;
        use crate::mesh::test_support::{PeerStub, StartedRuntime, started_runtime_on_with};
        use crate::mesh::trust::TrustOptions;
        use crate::testing::AtomicFlagGuard;
        use crate::utils::{ACP_SERVER, HEADLESS};
        use rns_transport::iface::tcp_server::TcpServer;
        use std::time::SystemTime;

        struct HeadlessSteering {
            ctx: RequestContext,
            peer: PeerStub,
            started: StartedRuntime,
        }

        impl HeadlessSteering {
            async fn start(tag: &str) -> Self {
                let peer =
                    PeerStub::listen(&format!("{tag}-peer"), TcpServer::DEFAULT_CLIENT_MTU).await;
                let started = started_runtime_on_with(tag, peer.port(), |config| {
                    config.steering.enabled = true;
                })
                .await;
                let runtime = started.runtime.clone();
                let mut ctx = silent_ctx();
                ctx.model = function_calling_model();
                ctx.tool_scope.functions.append_mesh_functions();
                ctx.app.mesh.install(runtime.clone()).unwrap();
                peer.trust(&runtime.current_destination_hash(), runtime.fingerprint());
                peer.announce(Some("Peer")).await;
                let to = peer.destination_hex();
                peer.wait_to_be_filed(&runtime.peers(), &to).await;
                runtime
                    .trust()
                    .trust_destination(
                        ctx.app.mesh.as_ref(),
                        &to,
                        TrustOptions::default(),
                        SystemTime::now(),
                    )
                    .unwrap();
                peer.wait_until_reachable(&runtime).await;
                runtime
                    .trust()
                    .grant_steering(&peer.identity_hex(), None, SystemTime::now())
                    .unwrap();
                publish_mesh_snapshot(&ctx, TurnState::idle_now());
                Self { ctx, peer, started }
            }

            fn filer(&self) -> SteerFiler {
                SteerFiler {
                    identity: self.peer.identity_hex(),
                    destination: self.peer.destination_hex(),
                }
            }

            async fn stop(self) {
                assert!(self.ctx.app.mesh.stop().await.unwrap());
                self.peer.stop().await;
                self.started.relay_handle.abort();
            }
        }

        /// Files steers from the peer, from inside a runner that only has the context.
        #[derive(Clone)]
        struct SteerFiler {
            identity: String,
            destination: String,
        }

        impl SteerFiler {
            fn handle(&self, id: &str) -> SteerHandle {
                SteerHandle::mint(&self.identity, &self.destination, id).unwrap()
            }

            fn file(&self, mesh: &MeshSlot, id: &str, content: &str) {
                let now = SystemTime::now();
                let record = InboundRecord {
                    received_at: Rfc3339::at(now),
                    ..InboundRecord::steer_fixture(&self.identity, &self.destination, id)
                        .with_proposal(SteerProposal {
                            title: Some(format!("Title of {id}")),
                            content: content.to_string(),
                            fields: None,
                            parts: Vec::new(),
                            files_withheld: 0,
                        })
                };
                mesh.inbound_store().unwrap().upsert(record, now).unwrap();
            }
        }

        /// The steer entries on the newest tool round's notifications.
        fn delivered_steers(input: &Input) -> Vec<String> {
            let output = &last_result(input).output;
            output["system_notifications"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|note| note["event"] == "steer")
                .map(|note| note["text"].as_str().unwrap().to_string())
                .collect()
        }

        async fn drive_headless(
            ctx: &mut RequestContext,
            runner: &mut CompletionRunner<'_>,
        ) -> TurnOutcome {
            tokio::time::timeout(
                Duration::from_secs(10),
                drive(ctx, TurnMode::Headless, "hi", runner),
            )
            .await
            .expect("the headless turn did not finish within 10s")
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_steer_filed_mid_turn_is_handed_at_the_next_round_and_answered() {
            let mut session = HeadlessSteering::start("driver-headless-steer").await;
            let filer = session.filer();
            let handle = filer.handle("s1");
            let answered = handle.clone();
            let tool = answer::declaration().name;
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let mut runner = completion_runner(move |input, ctx, _abort| {
                match seen.fetch_add(1, Ordering::SeqCst) + 1 {
                    1 => {
                        filer.file(&ctx.app.mesh, "s1", "headless-steer-probe");
                        tool_round(ctx, "")
                    }
                    2 => {
                        assert!(input.declared_function_names().contains(&tool));
                        let steers = delivered_steers(input);
                        assert_eq!(steers.len(), 1, "{steers:?}");
                        assert!(steers[0].contains("headless-steer-probe"), "{}", steers[0]);
                        let call = ToolCall::new(
                            tool.clone(),
                            json!({"steer": answered.to_string(), "answer": "yes"}),
                            Some("id-2".to_string()),
                        );
                        boxed_completion(async move {
                            let results = eval_tool_calls(ctx, vec![call]).await?;
                            assert_eq!(results[0].output["status"], "replied", "{:?}", results[0]);
                            Ok((String::new(), results))
                        })
                    }
                    _ => boxed_completion(async { Ok(("done".to_string(), vec![])) }),
                }
            });

            let outcome = drive_headless(&mut session.ctx, &mut runner).await;

            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert!(session.ctx.steers_handed.lock().contains(&handle));
            let replies: Vec<_> = session
                .peer
                .seen()
                .into_iter()
                .filter(|body| body.in_reply_to.as_deref() == Some("s1"))
                .collect();
            assert_eq!(replies.len(), 1, "{replies:?}");
            assert_eq!(replies[0].disposition, Some(Disposition::Answered));
            session.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_steer_filed_after_the_last_request_stays_open_and_unhanded() {
            let mut session = HeadlessSteering::start("driver-headless-late-steer").await;
            let filer = session.filer();
            let handle = filer.handle("s1");
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let mut runner = completion_runner(move |_input, ctx, _abort| {
                seen.fetch_add(1, Ordering::SeqCst);
                filer.file(&ctx.app.mesh, "s1", "late-steer-probe");
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            });

            let outcome = drive_headless(&mut session.ctx, &mut runner).await;

            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let unhanded: Vec<SteerHandle> = session
                .ctx
                .unhanded_steers(SystemTime::now())
                .into_iter()
                .map(|steer| steer.handle)
                .collect();
            assert_eq!(unhanded, vec![handle.clone()]);
            assert!(!session.ctx.steers_handed.lock().contains(&handle));
            session.stop().await;
        }

        /// Runs a two-round headless turn on `session` that files a steer under `id`
        /// in its first round, and returns the steer text the second request carried.
        async fn handed_mid_turn(session: &mut HeadlessSteering, id: &'static str) -> String {
            let filer = session.filer();
            let carried = Arc::new(Mutex::new(Vec::new()));
            let kept = Arc::clone(&carried);
            let calls = Arc::new(AtomicUsize::new(0));
            let mut runner = completion_runner(move |input, ctx, _abort| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    filer.file(&ctx.app.mesh, id, &format!("{id}-probe"));
                    return tool_round(ctx, "");
                }
                *kept.lock() = delivered_steers(input);
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            });

            drive_headless(&mut session.ctx, &mut runner).await;

            let steers = carried.lock().clone();
            assert_eq!(steers.len(), 1, "{steers:?}");
            assert!(steers[0].contains(&format!("{id}-probe")), "{}", steers[0]);
            steers[0].clone()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_steer_handed_in_a_one_shot_run_never_names_the_user_tools() {
            let _acp = AtomicFlagGuard::set(&ACP_SERVER, false);
            let mut session = HeadlessSteering::start("driver-headless-user-tools").await;
            for (headless, id) in [(false, "s1"), (true, "s2")] {
                let _headless = AtomicFlagGuard::set(&HEADLESS, headless);
                let text = handed_mid_turn(&mut session, id).await;
                assert!(!text.contains("user__"), "headless {headless}: {text}");
            }
            session.stop().await;
        }
    }

    /// A headless turn while a join runs in the background, parked on the slot the way
    /// a headless host parks it.
    #[cfg(unix)]
    mod background_join {
        use super::*;
        use crate::function::mesh::is_mesh_tool;
        use crate::mesh::mesh_cache_dir;
        use crate::mesh::test_support::envoy_model::function_calling_model;
        use crate::mesh::test_support::{TempDir, loopback_relay, mesh_paths, rnsd_config};
        use crate::repl::mesh::{JoinPlan, capture};
        use tokio::sync::oneshot;

        const HELD_INSTANCE_ID: &str = "00112233445566778899aabbccddeeff";

        fn join_ctx(port: u16, session: Session) -> RequestContext {
            let mut ctx = silent_ctx();
            // Requests that declare no functions are left declaring none, so the turn
            // starts with the todo tools for the mesh tools to join.
            ctx.tool_scope.functions.append_todo_functions();
            ctx.update_app_config(|app| {
                app.function_calling_support = true;
                app.auto_continue = true;
                app.dry_run = true;
                app.mesh = rnsd_config(port);
            });
            ctx.session = Some(session);
            ctx.role_like_mut()
                .unwrap()
                .set_model(function_calling_model());
            ctx
        }

        fn named_session() -> Session {
            let mut session = Session::default();
            session.set_name("headless-join".to_string());
            session
        }

        /// Parks `plan`'s start on the slot behind a gate the returned sender opens.
        fn park_gated(ctx: &RequestContext, plan: JoinPlan) -> oneshot::Sender<()> {
            let (open, gate) = oneshot::channel::<()>();
            let slot = Arc::clone(&ctx.app.mesh);
            ctx.app.mesh.begin_join(tokio::spawn(async move {
                gate.await?;
                plan.start(slot).await
            }));
            open
        }

        /// A runner whose first request opens `gate`, waits for the join to finish and
        /// asks for a tool round, and whose later requests end the turn. Each request
        /// records whether it declared mesh tools and whether a node was up.
        fn opening_runner(
            gate: oneshot::Sender<()>,
            seen: Arc<Mutex<Vec<(bool, bool)>>>,
        ) -> impl for<'a> FnMut(
            &'a Input,
            &'a mut RequestContext,
            AbortSignal,
        ) -> CompletionFuture<'a>
        + Send {
            let mut gate = Some(gate);
            completion_runner(move |input, ctx, _abort| {
                let declared = input
                    .declared_function_names()
                    .iter()
                    .any(|name| is_mesh_tool(name));
                seen.lock().push((declared, ctx.app.mesh.get().is_some()));
                let Some(gate) = gate.take() else {
                    return boxed_completion(async { Ok(("done".to_string(), vec![])) });
                };
                let mesh = Arc::clone(&ctx.app.mesh);
                boxed_completion(async move {
                    gate.send(()).unwrap();
                    mesh.await_join(Duration::from_secs(10)).await;
                    let call = ToolCall::new(
                        "unknown_tool".to_string(),
                        json!({}),
                        Some("id-1".to_string()),
                    );
                    let results = eval_tool_calls(ctx, vec![call]).await?;
                    Ok((String::new(), results))
                })
            })
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_first_request_goes_out_before_a_held_join_and_the_next_one_settles_it() {
            let _capture = capture::install();
            let (addr, relay, _) = loopback_relay().await;
            let tmp = TempDir::new("driver-headless-join");
            let mut ctx = join_ctx(addr.port(), named_session());
            let plan = JoinPlan::prepare(&ctx, false)
                .unwrap()
                .with_paths(mesh_paths(&tmp));
            let gate = park_gated(&ctx, plan);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut runner = opening_runner(gate, Arc::clone(&seen));

            let outcome = drive(&mut ctx, TurnMode::Headless, "hi", &mut runner).await;

            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(*seen.lock(), [(false, false), (true, true)]);
            let runtime = ctx.app.mesh.get().expect("the join installed the node");
            assert_eq!(
                ctx.session.as_ref().unwrap().mesh_instance_id(),
                Some(runtime.current_instance_id().as_str())
            );
            let snapshot = ctx
                .app
                .mesh
                .snapshot()
                .expect("the settle published a snapshot");
            assert!(snapshot.steering.capable);
            assert!(ctx.app.mesh.stop().await.unwrap());
            relay.abort();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_join_refused_by_another_process_is_one_stderr_line_and_the_turn_finishes() {
            let _capture = capture::install();
            let (addr, relay, _) = loopback_relay().await;
            let tmp = TempDir::new("driver-headless-join-refused");
            let paths = mesh_paths(&tmp);
            // Held the way another process holds it: locked, with that process's pid in it.
            let locks = mesh_cache_dir(&paths.cache_dir);
            std::fs::create_dir_all(&locks).unwrap();
            let lock = locks.join(format!("{HELD_INSTANCE_ID}.lock"));
            std::fs::write(&lock, "4242").unwrap();
            let held = std::fs::File::open(&lock).unwrap();
            held.try_lock().unwrap();
            let mut session = named_session();
            session.set_mesh_instance_id(HELD_INSTANCE_ID.to_string());
            let mut ctx = join_ctx(addr.port(), session);
            let plan = JoinPlan::prepare(&ctx, false).unwrap().with_paths(paths);
            let gate = park_gated(&ctx, plan);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut runner = opening_runner(gate, Arc::clone(&seen));

            let outcome = drive(&mut ctx, TurnMode::Headless, "hi", &mut runner).await;

            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(*seen.lock(), [(false, false), (false, false)]);
            let stderr = capture::stderr_lines();
            assert_eq!(stderr.len(), 1, "{stderr:?}");
            assert!(stderr[0].contains("(pid 4242)"), "{}", stderr[0]);
            assert!(!ctx.app.config.mesh.enabled);
            relay.abort();
        }
    }
}
