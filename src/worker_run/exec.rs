//! The in-box exec stage of a worker run: reads the run plan from stdin, runs its steps
//! in one work session with nothing on stdout, saves the session and leaves the run
//! outcome in the session directory, on every path that can still write a file.

use super::launch::{is_real_dir, outcome_dir};
use super::protocol::{
    OUTCOME_FILE_MAX_BYTES, PROTOCOL_VERSION, RunOutcome, RunOutcomeStatus, RunPlan, RunUsage,
    Step, TaskRun, WorkerTaskId, outcome_rel_path,
};
use crate::config::{
    AppConfig, AppState, Config, Input, MacroModeGuard, RenderMode, RequestContext,
    RunStatsSnapshot, WorkingMode, paths, refresh_mesh_snapshot,
};
use crate::function::clear_inherited_auto_approval;
use crate::function::user_interaction::{take_worker_denied_question, worker_denied_question};
use crate::graph::llm::{CompletionFuture, CompletionRunner};
use crate::hooks;
use crate::mesh::work::area::{RUN_STATE_DIR, confine_in};
use crate::mesh::write_atomically;
use crate::render::render_error;
use crate::repl::run_repl_command_with_prefix;
use crate::repl::{EXIT_CANCEL_WAIT, EXIT_HOOK_DRAIN_TIMEOUT, TurnBracket};
use crate::turn::{SilentSink, TurnDriver, TurnMode};
use crate::utils::{AbortSignal, HEADLESS, create_abort_signal};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use std::env;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a stopped run's own teardown may take before the stop writes the outcome
/// in its place and ends the process.
const STOP_GRACE: Duration = Duration::from_secs(5);

pub(super) async fn run(run: &TaskRun) -> Result<()> {
    let session_dir = env::current_dir().context("Failed to read the work session directory")?;
    let abort = create_abort_signal();
    let stop = Arc::new(StopState::default());
    let plan = watch_for_stop(&session_dir, &run.task, &abort, &stop)
        .context("Failed to listen for SIGTERM")
        .and_then(|()| silence_stdout().context("Failed to silence stdout for the worker run"))
        .and_then(|()| Ok(RunPlan::read_capped(io::stdin().lock())?));
    let outcome = match plan {
        Ok(plan) => run_plan(&plan, &session_dir, abort).await,
        Err(err) => failed(err, RunUsage::default(), None),
    };
    let outcome = if stop.stopped.load(Ordering::SeqCst) {
        stopped_outcome(outcome.usage)
    } else {
        outcome
    };
    if !stop.claim_outcome() {
        // The stop watcher is writing the outcome and ends the process itself.
        return std::future::pending().await;
    }
    write_outcome(&session_dir, &run.task, outcome)
}

/// Shared by the run and its stop watcher so exactly one of them writes the outcome.
#[derive(Default)]
struct StopState {
    stopped: AtomicBool,
    outcome_claimed: AtomicBool,
}

impl StopState {
    fn claim_outcome(&self) -> bool {
        self.outcome_claimed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// The host stops a box run with SIGTERM. The watcher aborts the run so its normal
/// teardown cancels child agents, saves the session and writes a stopped outcome; a
/// headless turn does not always end on abort, so past the grace the watcher writes
/// that outcome itself and exits non-zero.
fn watch_for_stop(
    session_dir: &Path,
    task: &WorkerTaskId,
    abort: &AbortSignal,
    stop: &Arc<StopState>,
) -> io::Result<()> {
    let terminated = terminate_signal()?;
    let session_dir = session_dir.to_path_buf();
    let task = task.clone();
    let abort = Arc::clone(abort);
    let stop = Arc::clone(stop);
    tokio::spawn(async move {
        if !stop_after_grace(terminated, &abort, &stop, STOP_GRACE).await {
            return;
        }
        if let Err(err) = write_outcome(&session_dir, &task, stopped_outcome(RunUsage::default())) {
            render_error(err);
        }
        crate::config::envoy::exit_process(1);
    });
    Ok(())
}

/// Waits for `terminated`, then stops the run and gives its teardown `grace` to claim
/// the outcome. True when it did not, so the caller writes the outcome.
async fn stop_after_grace(
    terminated: impl Future<Output = ()>,
    abort: &AbortSignal,
    stop: &StopState,
    grace: Duration,
) -> bool {
    terminated.await;
    stop.stopped.store(true, Ordering::SeqCst);
    abort.set_ctrlc();
    tokio::time::sleep(grace).await;
    stop.claim_outcome()
}

#[cfg(unix)]
fn terminate_signal() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        if terminate.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    })
}

/// A worker box runs Linux, the only place the host stops a run with SIGTERM.
#[cfg(not(unix))]
fn terminate_signal() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    Ok(std::future::pending())
}

fn stopped_outcome(usage: RunUsage) -> RunOutcome {
    failed(anyhow!("The run was stopped"), usage, None)
}

async fn run_plan(plan: &RunPlan, session_dir: &Path, abort: AbortSignal) -> RunOutcome {
    let log_path = match crate::setup_logger(true) {
        Ok(log_path) => log_path,
        Err(err) => return failed(err, RunUsage::default(), None),
    };
    // Headless, and the run starts without approval: a guarded tool is approved only when
    // the agent the plan loads brings approval, and is refused otherwise.
    HEADLESS.store(true, Ordering::SeqCst);
    clear_inherited_auto_approval();
    let mut ctx = match load_context(log_path, starts_with_agent(plan), abort.clone()).await {
        Ok(ctx) => ctx,
        Err(err) => return failed(err, RunUsage::default(), None),
    };
    let mut runner = crate::headless_completion_runner(false);
    execute(&mut ctx, plan, session_dir, abort, &mut runner).await
}

/// The context a headless directive would get, with every bit of turn output dropped.
/// An agent brings its own MCP servers, as `--agent` does, so none start before it.
/// A missing config file fails the run rather than starting the first-run setup.
async fn load_context(
    log_path: Option<PathBuf>,
    starts_with_agent: bool,
    abort: AbortSignal,
) -> Result<RequestContext> {
    let start_mcp_servers = !starts_with_agent;
    let config_file = paths::config_file();
    if !config_file.is_file() {
        bail!(
            "This worker run has no config file at {}, so it cannot start",
            config_file.display()
        );
    }
    let config = Config::load_with_interpolation(false, false).await?;
    let app_config = Arc::new(AppConfig::from_config(config)?);
    let app = AppState::init(
        Arc::clone(&app_config),
        log_path,
        start_mcp_servers,
        false,
        false,
        abort.clone(),
    )
    .await?;
    let mut ctx = RequestContext::bootstrap(Arc::new(app), WorkingMode::Cmd, false)?;
    ctx.bootstrap_tools(&app_config, start_mcp_servers, abort)
        .await?;
    ctx.render_mode = RenderMode::Silent;
    ctx.ui = Arc::new(SilentSink);
    Ok(ctx)
}

/// Runs the plan in `ctx` and tears the run down. A question denied on the way ends
/// the run as answered, carrying the question, even when the step it stopped surfaced
/// the denial as an error.
async fn execute(
    ctx: &mut RequestContext,
    plan: &RunPlan,
    session_dir: &Path,
    abort: AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> RunOutcome {
    let call_text = Arc::new(Mutex::new(String::new()));
    let mut tapped = tap_call_text(runner, Arc::clone(&call_text));
    let steps = run_steps(ctx, plan, session_dir, abort.clone(), &mut tapped).await;
    ctx.top_level_agent_finished(steps.as_ref().err(), Some(&abort));
    ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
    let question = take_worker_denied_question();
    let steps = match steps {
        Err(_) if question.is_some() => {
            // The error may quote peer text, so only the fact of it is logged.
            log::debug!("A step error after a denied question was discarded");
            Ok(())
        }
        steps => steps,
    };
    // Cmd mode never saves a session on exit, so the save comes first.
    let saved = match ctx.session {
        Some(_) => ctx.save_session(None, None),
        None => Ok(()),
    };
    let usage = run_usage(&ctx.run_stats.snapshot());
    // The turn a denied question cuts short never records a `last_message`.
    let reply = if question.is_some() {
        call_text.lock().clone()
    } else {
        ctx.last_message
            .as_ref()
            .map(|message| message.output.clone())
            .unwrap_or_default()
    };
    let exited = ctx.exit_session();
    hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
    match steps.and(saved).and(exited) {
        Ok(()) => RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: match question.as_deref() {
                Some(question) if reply.is_empty() => question.to_string(),
                Some(question) => format!("{reply}\n\n{question}"),
                None => reply,
            },
            usage,
            interaction_question: question,
        },
        Err(err) => failed(err, usage, question),
    }
}

async fn run_steps(
    ctx: &mut RequestContext,
    plan: &RunPlan,
    session_dir: &Path,
    abort: AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> Result<()> {
    let (session_line, steps) = session_step(plan);
    recheck_path_params(session_dir, plan)?;
    run_command(ctx, abort.clone(), &session_line).await?;
    ctx.top_level_agent_started();
    for step in steps {
        recheck_path_params(session_dir, plan)?;
        match step {
            Step::Command { verb, args } => {
                let line = format!(".{verb} {}", args.join(" "));
                run_command(ctx, abort.clone(), line.trim_end()).await?;
            }
            Step::Prompt { text } => run_prompt(ctx, abort.clone(), text, &mut *runner).await?,
        }
        if worker_denied_question().is_some() {
            break;
        }
    }
    Ok(())
}

/// Wraps `runner` so `text` holds the model text of the latest call, or nothing when
/// that call failed.
fn tap_call_text<'r>(
    runner: &'r mut CompletionRunner<'_>,
    text: Arc<Mutex<String>>,
) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send + 'r
{
    move |input, ctx, abort| {
        text.lock().clear();
        let call = runner(input, ctx, abort);
        let text = Arc::clone(&text);
        Box::pin(async move {
            let result = call.await;
            if let Ok((output, _)) = &result {
                output.clone_into(&mut text.lock());
            }
            result
        })
    }
}

/// The steps name path params as plain text and open them as they run, so each param is
/// confined again before every step: a step may have replaced a path with a link since
/// the launch stage checked it.
fn recheck_path_params(session_dir: &Path, plan: &RunPlan) -> Result<()> {
    for (param, path) in &plan.path_params {
        if let Err(err) = confine_in(session_dir, path) {
            bail!("Path param `{param}` no longer confines: {err}");
        }
    }
    Ok(())
}

/// The line that resumes or creates the plan's session, and the steps left after it. A
/// plan led by `.agent` resumes that agent's session, so the session goes right after
/// the agent name, where the REPL reads it; any other plan opens a plain session.
fn session_step(plan: &RunPlan) -> (String, &[Step]) {
    if let Some((Step::Command { verb, args }, rest)) = plan.steps.split_first()
        && verb == "agent"
        && let Some((name, options)) = args.split_first()
    {
        let line = [name, &plan.session]
            .into_iter()
            .chain(options)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        return (format!(".agent {line}"), rest);
    }
    (format!(".session {}", plan.session), &plan.steps)
}

/// A command step runs as a non-isolated macro step would: in the run's own context,
/// with the steps' guards that refuse to open an editor or nest a macro.
async fn run_command(ctx: &mut RequestContext, abort: AbortSignal, line: &str) -> Result<()> {
    let prefix = ctx.command_prefix().with_dot();
    let mut live = MacroModeGuard::new(ctx);
    let result = run_repl_command_with_prefix(&mut live, abort, line, prefix).await;
    refresh_mesh_snapshot(&live);
    result.map(drop)
}

/// A prompt step is only ever text for the model, whatever it starts with.
async fn run_prompt(
    ctx: &mut RequestContext,
    abort: AbortSignal,
    text: &str,
    runner: &mut CompletionRunner<'_>,
) -> Result<()> {
    let bracket = TurnBracket::enter(ctx);
    let result = async {
        let mut input = Input::from_str(ctx, text, None)?;
        input.use_embeddings(abort.clone()).await?;
        ctx.session_abort = Some(abort.clone());
        let mut driver = TurnDriver {
            runner,
            mode: TurnMode::Headless,
        };
        driver
            .run_turn(ctx, abort.clone(), input, false, None)
            .await
    }
    .await;
    bracket.finish(ctx, &abort, result).map(drop)
}

fn starts_with_agent(plan: &RunPlan) -> bool {
    matches!(plan.steps.first(), Some(Step::Command { verb, .. }) if verb == "agent")
}

/// Every branch and child context shares the root's `RunStats` and records each call
/// on it, so these counters already hold the descendants' usage; adding the
/// descendant ledger on top would count those calls twice.
fn run_usage(stats: &RunStatsSnapshot) -> RunUsage {
    RunUsage {
        turns: stats.model_calls,
        tool_calls: stats.tool_calls,
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        cache_read_input_tokens: stats.cache_read_input_tokens,
        cache_creation_input_tokens: stats.cache_creation_input_tokens,
        cost_usd: stats.total_cost_usd,
    }
}

fn failed(err: anyhow::Error, usage: RunUsage, question: Option<String>) -> RunOutcome {
    RunOutcome {
        v: PROTOCOL_VERSION,
        status: RunOutcomeStatus::Failed,
        content: format!("{err:#}"),
        usage,
        interaction_question: question,
    }
}

/// A step may have replaced the run state dir or the task dir with a link out of the
/// session dir, so the outcome is written only through real directories. Failing that
/// there is no safe place for it, and the error goes to the caller instead.
fn write_outcome(session_dir: &Path, task: &WorkerTaskId, outcome: RunOutcome) -> Result<()> {
    for dir in [
        session_dir.join(RUN_STATE_DIR),
        outcome_dir(session_dir, task),
    ] {
        if let Err(err) = fs::create_dir(&dir)
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err).with_context(|| format!("Failed to create '{}'", dir.display()));
        }
        if !is_real_dir(&dir) {
            bail!(
                "Refusing to write the worker-run outcome: '{}' is not a real directory",
                dir.display()
            );
        }
    }
    write_atomically(
        &session_dir.join(outcome_rel_path(task)),
        &outcome_json(outcome)?,
    )
}

/// The host refuses an outcome file past `OUTCOME_FILE_MAX_BYTES`, so a long reply is
/// cut at its end until the document fits, then the question if it alone is too long.
/// The question keeps its own field, so cutting it from the content loses nothing.
fn outcome_json(mut outcome: RunOutcome) -> Result<Vec<u8>> {
    loop {
        let json = outcome.to_json()?;
        let max = OUTCOME_FILE_MAX_BYTES as usize;
        if json.len() <= max {
            return Ok(json);
        }
        let text = match outcome.interaction_question.as_mut() {
            Some(question) if outcome.content.is_empty() => question,
            _ => &mut outcome.content,
        };
        if text.is_empty() {
            bail!("The worker-run outcome is larger than {OUTCOME_FILE_MAX_BYTES} bytes");
        }
        // Escaping makes the JSON longer than the text by an unknown factor, so the text
        // is cut in proportion and the fit checked again.
        let keep = text.floor_char_boundary((text.len() * max / json.len()).min(text.len() - 1));
        text.truncate(keep);
    }
}

/// Points fd 1 at /dev/null for the rest of the process: session replay and command
/// output print straight to stdout whatever the render mode, and no peer text may reach
/// the run's logs. Errors still go to stderr.
#[cfg(unix)]
fn silence_stdout() -> io::Result<()> {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    io::stdout().flush()?;
    let null = std::fs::File::options().write(true).open("/dev/null")?;
    // SAFETY: both descriptors are open; dup2 takes no pointers.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A worker box runs Linux; with no `dup2` here a local exec on Windows keeps stdout.
#[cfg(not(unix))]
fn silence_stdout() -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::TokenUsage;
    use crate::config::RunCallOutcome;
    use crate::function::user_interaction::{WorkerRunGuard, handle_user_tool};
    use crate::function::{ToolCall, ToolResult};
    use crate::graph::llm::test_support::{boxed_completion, completion_runner};
    use crate::supervisor::mailbox::Inbox;
    use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult, Supervisor};
    use crate::testing::{ScratchDirGuard, TestConfigDirGuard};
    use crate::worker_run::protocol::{InteractionPolicy, WorkerTaskId};
    use parking_lot::RwLock;
    use serde_json::json;
    use serial_test::serial;
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    const SESSION: &str = "work-0123456789abcdef01234567";

    /// A config dir whose model is never contacted. The test build pins the model
    /// registry to the `test-seeded` client before any test runs, so the client carries
    /// that name and the model resolves by name through it.
    struct TestBox {
        config: TestConfigDirGuard,
        session_dir: ScratchDirGuard,
        _worker: WorkerRunGuard,
    }

    impl TestBox {
        /// The dry-run model answers every request by echoing the messages it was sent,
        /// but a dry run records no history.
        fn dry_run(label: &str) -> Self {
            Self::new(label, true)
        }

        /// Records history like a real run; its prompts go through
        /// [`run_echoing`](Self::run_echoing), as the model it names has no endpoint.
        fn recording(label: &str) -> Self {
            Self::new(label, false)
        }

        fn new(label: &str, dry_run: bool) -> Self {
            let config = TestConfigDirGuard::new(label);
            let vault_pass = config.path.join("vault-pass");
            fs::write(&vault_pass, "test-password\n").unwrap();
            fs::write(
                config.path.join("config.yaml"),
                format!(
                    "model: test-seeded:dry-model\n\
                     dry_run: {dry_run}\n\
                     vault_password_file: '{}'\n\
                     clients:\n\
                     \x20 - type: openai\n\
                     \x20   name: test-seeded\n\
                     \x20   auth: none\n\
                     \x20   api_key: unused\n\
                     save: false\n\
                     memory: false\n",
                    vault_pass.display()
                ),
            )
            .unwrap();
            Self {
                session_dir: ScratchDirGuard::new(label),
                config,
                _worker: WorkerRunGuard::set(true),
            }
        }

        fn write_agent(&self, name: &str) {
            let dir = self.config.path.join("agents").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("config.yaml"),
                format!("name: {name}\ninstructions: You help.\n"),
            )
            .unwrap();
        }

        fn session_file(&self, agent: Option<&str>, name: &str) -> PathBuf {
            let base = match agent {
                Some(agent) => self.config.path.join("agents").join(agent),
                None => self.config.path.clone(),
            };
            base.join("sessions").join(format!("{name}.yaml"))
        }

        fn run(&self, steps: Vec<Step>) -> RunOutcome {
            let mut runner = crate::headless_completion_runner(false);
            self.run_with(steps, &mut runner)
        }

        fn run_with(&self, steps: Vec<Step>, runner: &mut CompletionRunner<'_>) -> RunOutcome {
            self.run_plan(&plan(steps), runner)
        }

        fn run_plan(&self, plan: &RunPlan, runner: &mut CompletionRunner<'_>) -> RunOutcome {
            run_async(async {
                let abort = create_abort_signal();
                let mut ctx = load_context(None, starts_with_agent(plan), abort.clone())
                    .await
                    .unwrap();
                execute(&mut ctx, plan, &self.session_dir.path, abort, runner).await
            })
        }

        /// Answers each prompt with the messages it carries, history included, as the
        /// dry-run model does.
        fn run_echoing(&self, steps: Vec<Step>) -> RunOutcome {
            let mut runner = completion_runner(|input, _ctx, _abort| {
                let reply = input.echo_messages();
                boxed_completion(async move { Ok((reply, Vec::new())) })
            });
            self.run_with(steps, &mut runner)
        }
    }

    /// Drives a run on a thread with extra stack headroom: the command dispatch and
    /// turn poll frames are deep in debug builds and overflow the default test-thread
    /// stack.
    fn run_async<F>(f: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(f)
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    fn plan(steps: Vec<Step>) -> RunPlan {
        RunPlan {
            v: PROTOCOL_VERSION,
            profile: "default".to_string(),
            steps,
            session: SESSION.to_string(),
            interaction: InteractionPolicy::Deny,
            expires_at_secs: None,
            path_params: BTreeMap::new(),
        }
    }

    fn prompt(text: &str) -> Step {
        Step::Prompt {
            text: text.to_string(),
        }
    }

    fn command(verb: &str, args: &[&str]) -> Step {
        Step::Command {
            verb: verb.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    fn assert_answered(outcome: &RunOutcome) {
        assert_eq!(outcome.status, RunOutcomeStatus::Answered, "{outcome:?}");
        assert_eq!(outcome.interaction_question, None, "{outcome:?}");
    }

    #[test]
    #[serial]
    fn a_plan_of_command_and_prompt_steps_answers_with_the_last_reply() {
        let run = TestBox::dry_run("worker-exec-two-steps");

        let outcome = run.run(vec![
            command("model", &["test-seeded:dry-model"]),
            prompt("first step f1x"),
            prompt("second step s2y"),
        ]);

        assert_answered(&outcome);
        assert!(outcome.content.contains("second step s2y"), "{outcome:?}");
        assert_eq!(outcome.usage.turns, 2, "{outcome:?}");
        assert!(run.session_file(None, SESSION).is_file());
    }

    #[test]
    #[serial]
    fn a_second_run_on_the_same_session_continues_its_conversation() {
        let run = TestBox::recording("worker-exec-resume");

        assert_answered(&run.run_echoing(vec![prompt("remember alpha a7q")]));
        let outcome = run.run_echoing(vec![prompt("what was it")]);

        assert_answered(&outcome);
        assert!(
            outcome.content.contains("remember alpha a7q"),
            "{outcome:?}"
        );
        assert!(outcome.content.contains("what was it"), "{outcome:?}");
    }

    #[test]
    #[serial]
    fn a_plan_led_by_an_agent_creates_then_resumes_that_agents_session() {
        let run = TestBox::recording("worker-exec-agent");
        run.write_agent("helper");

        let first = run.run_echoing(vec![
            command("agent", &["helper"]),
            prompt("remember beta b3k"),
        ]);
        assert_answered(&first);
        assert!(run.session_file(Some("helper"), SESSION).is_file());
        assert!(!run.session_file(None, SESSION).exists());

        let second = run.run_echoing(vec![command("agent", &["helper"]), prompt("what was it")]);

        assert_answered(&second);
        assert!(second.content.contains("remember beta b3k"), "{second:?}");
        assert!(second.content.contains("You help."), "{second:?}");
    }

    #[test]
    #[serial]
    fn a_prompt_step_led_by_a_dot_goes_to_the_model_as_text() {
        let run = TestBox::dry_run("worker-exec-dot-prompt");

        let outcome = run.run(vec![prompt(".session hijack")]);

        assert_answered(&outcome);
        assert!(outcome.content.contains(".session hijack"), "{outcome:?}");
        assert_eq!(outcome.usage.turns, 1, "{outcome:?}");
        assert!(run.session_file(None, SESSION).is_file());
        assert!(!run.session_file(None, "hijack").exists());
    }

    /// The runner plays a model that asks the user on its first call; the run must
    /// stop there, so a second call never happens.
    #[test]
    #[serial]
    fn a_denied_question_ends_the_run_and_later_steps_never_run() {
        for surfaces_as_error in [false, true] {
            let run = TestBox::dry_run("worker-exec-denied");
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let mut runner = completion_runner(move |_input, ctx, _abort| {
                seen.fetch_add(1, Ordering::SeqCst);
                boxed_completion(async move {
                    let args = json!({ "question": "which branch? q7w", "options": ["a", "b"] });
                    let output = handle_user_tool(ctx, "user__select", &args).await?;
                    if surfaces_as_error {
                        bail!("The worker run stopped");
                    }
                    let call = ToolCall::new("user__select".to_string(), args, Some("c1".into()));
                    Ok((String::new(), vec![ToolResult::new(call, output)]))
                })
            });

            let outcome = run.run_with(
                vec![
                    prompt("pick one"),
                    prompt("never sent n9v"),
                    command("model", &["nowhere:missing"]),
                ],
                &mut runner,
            );

            assert_eq!(outcome.status, RunOutcomeStatus::Answered, "{outcome:?}");
            assert_eq!(
                outcome.interaction_question.as_deref(),
                Some("which branch? q7w")
            );
            assert!(
                outcome.content.ends_with("which branch? q7w"),
                "{outcome:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{surfaces_as_error}");
            assert_eq!(worker_denied_question(), None);
            assert!(run.session_file(None, SESSION).is_file());
        }
    }

    #[test]
    #[serial]
    fn a_denied_question_carries_the_denying_turns_text_ahead_of_the_question() {
        let run = TestBox::dry_run("worker-exec-denied-text");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            boxed_completion(async move {
                if call == 0 {
                    return Ok(("step one s1r".to_string(), Vec::new()));
                }
                let args = json!({ "question": "which file? g4u" });
                let output = handle_user_tool(ctx, "user__input", &args).await?;
                let call = ToolCall::new("user__input".to_string(), args, Some("c1".into()));
                Ok((
                    "step two s2t".to_string(),
                    vec![ToolResult::new(call, output)],
                ))
            })
        });

        let outcome = run.run_with(vec![prompt("one"), prompt("two")], &mut runner);

        assert_eq!(outcome.status, RunOutcomeStatus::Answered, "{outcome:?}");
        assert_eq!(outcome.content, "step two s2t\n\nwhich file? g4u");
        assert_eq!(
            outcome.interaction_question.as_deref(),
            Some("which file? g4u")
        );
    }

    /// The child stops only when cancelled, so the run can only end answered with the
    /// child's signal set if teardown cancelled it.
    #[test]
    #[serial]
    fn a_denied_question_cancels_child_agents_still_running() {
        let run = TestBox::dry_run("worker-exec-denied-cancels");
        let child_abort = create_abort_signal();
        let signal = Arc::clone(&child_abort);
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            let abort = Arc::clone(&signal);
            let join_handle = tokio::spawn(async move {
                while !abort.aborted() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(AgentResult {
                    id: "a1".to_string(),
                    agent_name: "explore".to_string(),
                    output: String::new(),
                    exit_status: AgentExitStatus::Completed,
                    session_id: None,
                })
            });
            let mut supervisor = Supervisor::new(4, 3);
            supervisor
                .register(AgentHandle {
                    id: "a1".to_string(),
                    agent_name: "explore".to_string(),
                    depth: 1,
                    inbox: Arc::new(Inbox::new()),
                    abort_signal: Arc::clone(&signal),
                    join_handle,
                    child_supervisor: None,
                    session_id: None,
                    child_session_root: None,
                    succeeded: Default::default(),
                    started_at: Instant::now(),
                })
                .unwrap();
            ctx.supervisor = Some(Arc::new(RwLock::new(supervisor)));
            boxed_completion(async move {
                let args = json!({ "question": "which branch? q8r", "options": ["a", "b"] });
                handle_user_tool(ctx, "user__select", &args).await?;
                bail!("The worker run stopped");
            })
        });

        let outcome = run.run_with(vec![prompt("pick one")], &mut runner);

        assert_eq!(outcome.status, RunOutcomeStatus::Answered, "{outcome:?}");
        assert_eq!(
            outcome.interaction_question.as_deref(),
            Some("which branch? q8r")
        );
        assert!(child_abort.aborted_ctrlc());
    }

    /// A child context records its call on the run's shared stats as the client does,
    /// which also files it in the descendant ledger; the outcome counts it once.
    #[test]
    #[serial]
    fn a_child_agents_usage_is_counted_once_in_the_outcome() {
        let run = TestBox::dry_run("worker-exec-child-usage");
        let mut runner = completion_runner(|_input, ctx, _abort| {
            let mut child = RequestContext::new_for_child(
                Arc::clone(&ctx.app),
                ctx,
                1,
                Arc::new(Inbox::new()),
                "agent_test_1".to_string(),
            );
            let usage = TokenUsage {
                input_tokens: Some(70),
                output_tokens: Some(9),
                ..Default::default()
            };
            let model = child.current_model().clone();
            child.record_run_call(RunCallOutcome::Succeeded {
                usage: Some(&usage),
                cost: Some(0.5),
            });
            child.record_token_usage(Some(usage), &model);
            let descendants = ctx.run_stats.descendants().total();
            assert_eq!(descendants.calls, 1);
            assert_eq!(descendants.tokens.input_tokens, Some(70));
            boxed_completion(async { Ok((String::new(), Vec::new())) })
        });

        let outcome = run.run_with(vec![prompt("delegate")], &mut runner);

        assert_answered(&outcome);
        assert_eq!(outcome.usage.turns, 1, "{outcome:?}");
        assert_eq!(outcome.usage.input_tokens, Some(70), "{outcome:?}");
        assert_eq!(outcome.usage.output_tokens, Some(9), "{outcome:?}");
        assert_eq!(outcome.usage.cost_usd, Some(0.5), "{outcome:?}");
    }

    #[test]
    #[serial]
    fn a_failing_step_yields_a_failed_outcome_and_stops_the_run() {
        let run = TestBox::dry_run("worker-exec-failed-step");

        let outcome = run.run(vec![
            command("model", &["nowhere:missing"]),
            prompt("never sent"),
        ]);

        assert_eq!(outcome.status, RunOutcomeStatus::Failed, "{outcome:?}");
        assert!(outcome.content.contains("nowhere:missing"), "{outcome:?}");
        assert_eq!(outcome.usage.turns, 0, "{outcome:?}");
    }

    #[test]
    #[serial]
    fn a_session_that_fails_to_resume_yields_a_failed_outcome() {
        let run = TestBox::dry_run("worker-exec-bad-resume");
        let file = run.session_file(None, SESSION);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "model: ''\nmessages: []\n").unwrap();

        let outcome = run.run(vec![prompt("never sent")]);

        assert_eq!(outcome.status, RunOutcomeStatus::Failed, "{outcome:?}");
        assert_eq!(outcome.usage.turns, 0, "{outcome:?}");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_path_param_through_a_symlink_fails_the_run_before_any_step() {
        let run = TestBox::dry_run("worker-exec-symlinked-param");
        let session_dir = &run.session_dir.path;
        fs::create_dir(session_dir.join("real")).unwrap();
        std::os::unix::fs::symlink(session_dir.join("real"), session_dir.join("link")).unwrap();
        let mut runner = crate::headless_completion_runner(false);
        let mut plan = plan(vec![prompt("never sent")]);
        plan.path_params = BTreeMap::from([
            ("notes".to_string(), "real/notes.md".to_string()),
            ("target".to_string(), "link/notes.md".to_string()),
        ]);

        let outcome = run.run_plan(&plan, &mut runner);

        assert_eq!(outcome.status, RunOutcomeStatus::Failed, "{outcome:?}");
        assert!(outcome.content.contains("`target`"), "{outcome:?}");
        assert!(!outcome.content.contains("`notes`"), "{outcome:?}");
        assert_eq!(outcome.usage.turns, 0, "{outcome:?}");

        plan.path_params.remove("target");
        assert_answered(&run.run_plan(&plan, &mut runner));
    }

    #[test]
    fn the_session_goes_right_after_the_agent_name_and_the_agent_step_is_consumed() {
        let agent_led = plan(vec![
            command("agent", &["helper", "tone=dry"]),
            prompt("hi"),
        ]);
        let (line, rest) = session_step(&agent_led);
        assert_eq!(line, format!(".agent helper {SESSION} tone=dry"));
        assert_eq!(rest, &agent_led.steps[1..]);

        let plain = plan(vec![command("model", &["m"]), prompt("hi")]);
        let (line, rest) = session_step(&plain);
        assert_eq!(line, format!(".session {SESSION}"));
        assert_eq!(rest, &plain.steps[..]);
    }

    #[test]
    fn the_outcome_is_written_where_the_host_reads_it_and_parses_strictly() {
        let scratch = ScratchDirGuard::new("worker-exec-outcome");
        let task = WorkerTaskId::parse("t1").unwrap();
        let outcome = RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: "done".to_string(),
            usage: RunUsage {
                turns: 2,
                tool_calls: 1,
                input_tokens: Some(10),
                ..RunUsage::default()
            },
            interaction_question: None,
        };

        write_outcome(&scratch.path, &task, outcome.clone()).unwrap();

        let dir = scratch.path.join(".coyote-work").join("t1");
        assert_eq!(RunOutcome::read_from(&dir).unwrap(), outcome);
    }

    #[cfg(unix)]
    #[test]
    fn an_outcome_is_not_written_through_a_symlinked_state_or_task_dir() {
        let task = WorkerTaskId::parse("t1").unwrap();
        let outcome = RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: "done".to_string(),
            usage: RunUsage::default(),
            interaction_question: None,
        };
        for linked in [".coyote-work", ".coyote-work/t1"] {
            let scratch = ScratchDirGuard::new("worker-exec-outcome-link");
            let outside = ScratchDirGuard::new("worker-exec-outcome-outside");
            fs::create_dir(scratch.path.join(".coyote-work")).unwrap();
            let link = scratch.path.join(linked);
            fs::remove_dir(&link).ok();
            std::os::unix::fs::symlink(&outside.path, &link).unwrap();

            let err = write_outcome(&scratch.path, &task, outcome.clone()).unwrap_err();

            assert!(err.to_string().contains("not a real directory"), "{err:#}");
            assert_eq!(fs::read_dir(&outside.path).unwrap().count(), 0, "{linked}");
        }
    }

    #[test]
    fn a_reply_too_long_for_the_outcome_file_is_cut_to_fit_and_keeps_the_question() {
        let question = "which one? q1".to_string();
        let outcome = RunOutcome {
            v: PROTOCOL_VERSION,
            status: RunOutcomeStatus::Answered,
            content: "\u{e9}\"".repeat(OUTCOME_FILE_MAX_BYTES as usize),
            usage: RunUsage::default(),
            interaction_question: Some(question.clone()),
        };

        let json = outcome_json(outcome).unwrap();

        assert!(
            json.len() as u64 <= OUTCOME_FILE_MAX_BYTES,
            "{}",
            json.len()
        );
        let parsed = RunOutcome::from_json(&json).unwrap();
        assert!(parsed.content.starts_with("\u{e9}\""));
        assert_eq!(parsed.interaction_question, Some(question));
    }

    #[tokio::test]
    async fn a_stop_aborts_the_run_and_takes_the_outcome_when_teardown_misses_the_grace() {
        let abort = create_abort_signal();
        let stop = StopState::default();

        let claimed = stop_after_grace(std::future::ready(()), &abort, &stop, Duration::ZERO).await;

        assert!(claimed);
        assert!(abort.aborted_ctrlc());
        assert!(stop.stopped.load(Ordering::SeqCst));
        assert!(!stop.claim_outcome(), "a second writer must lose");
    }

    #[tokio::test]
    async fn a_stop_leaves_the_outcome_to_a_teardown_that_claimed_it_within_the_grace() {
        let abort = create_abort_signal();
        let stop = StopState::default();
        assert!(stop.claim_outcome());

        let claimed = stop_after_grace(std::future::ready(()), &abort, &stop, Duration::ZERO).await;

        assert!(!claimed);
        assert!(abort.aborted_ctrlc());
    }

    #[test]
    fn a_stopped_outcome_fails_naming_the_stop_and_keeps_the_usage() {
        let usage = RunUsage {
            turns: 2,
            ..RunUsage::default()
        };

        let outcome = stopped_outcome(usage.clone());

        assert_eq!(outcome.status, RunOutcomeStatus::Failed);
        assert_eq!(outcome.content, "The run was stopped");
        assert_eq!(outcome.usage, usage);
        assert_eq!(outcome.interaction_question, None);
    }
}
