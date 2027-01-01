mod acp;
mod artifacts;
mod cli;
mod client;
mod config;
#[cfg(test)]
mod doc_drift;
mod events;
mod function;
mod graph;
mod hooks;
#[cfg(test)]
mod hygiene_pins;
mod rag;
mod render;
mod repl;
mod runs;
#[macro_use]
mod utils;
mod mcp;
mod mesh;
mod parsers;
mod prompt;
mod sandbox;
#[cfg(test)]
mod source_scan;
mod supervisor;
#[cfg(test)]
mod testing;
mod tui;
mod turn;
mod vault;
mod worker;
mod worker_run;

#[macro_use]
extern crate log;

use crate::cli::Cli;
use crate::cli::json_output::DirectiveOutcome;
use crate::client::{
    Client, ModelType, call_chat_completions, call_chat_completions_streaming, catalog,
    list_models, oauth,
};
use crate::config::add_client::add_client_cli;
use crate::config::headless_mesh::{HeadlessMesh, StopCause, headless_stop_budget};
use crate::config::instructions::WORKSPACE_INSTRUCTIONS_FILE_NAME;
use crate::config::{
    Agent, AgentListing, AppConfig, AppState, CODE_ROLE, Config, EXPLAIN_SHELL_ROLE, Input,
    MemoryScope, RenderMode, RequestContext, RunStats, SHELL_ROLE, TEMP_SESSION_NAME, WorkingMode,
    ensure_parent_exists, install_builtins, list_agents_for_humans, load_env_file, macro_execute,
    maybe_spawn_models_refresh, publish_mesh_snapshot, register_envoy_source, sync_models,
};
use crate::config::{memory, memory_migrate, paths};
use crate::events::Origin;
use crate::graph::llm::CompletionFuture;
use crate::mcp::oauth::{
    McpTokenStatus, ProxyTokenStatus, is_safe_mcp_server_name, mcp_token_for_proxy,
};
use crate::mcp::{McpMissingSecrets, McpServer, load_mcp_servers};
use crate::mesh::snapshot::TurnState;
use crate::prompt::{InquirePrompter, Prompter};
use crate::render::{prompt_theme, render_error};
use crate::repl::{EXIT_HOOK_DRAIN_TIMEOUT, Repl, TurnBracket, sweep_stale_pasted_images};
use crate::tui::job_kill_grace;
use crate::turn::{SilentSink, TurnDriver, TurnMode};
use crate::utils::termination::Termination;
use crate::utils::*;
use crate::vault::Vault;
use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use client::ClientConfig;
use inquire::{Text, set_global_render_config};
use log::LevelFilter;
use log4rs::append::console::{ConsoleAppender, Target};
use log4rs::append::rolling_file::RollingFileAppender;
use log4rs::append::rolling_file::policy::compound::CompoundPolicy;
use log4rs::append::rolling_file::policy::compound::roll::fixed_window::FixedWindowRoller;
use log4rs::append::rolling_file::policy::compound::trigger::size::SizeTrigger;
use log4rs::config::{Appender, Logger, Root};
use log4rs::encode::pattern::PatternEncoder;
use oauth::OAuthProvider;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use std::{env, fs, process, sync::Arc};

const MAIN_STACK_SIZE: usize = 16 * 1024 * 1024;
/// The name of the thread `main` hands the runtime to; the UI's panic
/// echo recognises the main thread by it.
pub(crate) const MAIN_THREAD_NAME: &str = "main";
/// Recognised before clap parses, so the daemon starts without the CLI's
/// completion and config setup.
const RUNS_DAEMON_FLAG: &str = "--runs-daemon";
const RUNS_EXEC_FLAG: &str = "--runs-exec";

fn first_arg_is(flag: &str) -> bool {
    env::args_os().nth(1).as_deref() == Some(OsStr::new(flag))
}

/// Bootstraps the async entry point on a dedicated thread with an explicit
/// large stack instead of `#[tokio::main]`, which would poll the root
/// future on the (small, non-configurable) OS main thread. Everything else
/// matches the macro expansion: same multi-thread runtime flavor, same
/// `enable_all()` driver set (so `tokio::signal::ctrl_c()` keeps working),
/// same `block_on` of the async body, and the `Result` propagates
/// unchanged. Worker threads get the same headroom because spawned tasks
/// (graph nodes, subagents) embed the same class of giant state machine.
/// The thread is named "main" and panics are re-raised on the real main
/// thread without re-invoking the panic hook, keeping panic output and the
/// exit code identical to the direct arrangement.
fn main() -> Result<()> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("no rustls crypto provider is installed before main");
    if first_arg_is(RUNS_DAEMON_FLAG) {
        // SAFETY: no other thread exists yet; the runtime is built below.
        // The daemon's tracing layer reads it to keep colour codes out of
        // its log file.
        unsafe { env::set_var("NO_COLOR", "1") };
    }
    load_env_file()?;
    let raw_args: Vec<OsString> = env::args_os().skip(1).collect();
    let worker_run = if first_arg_is(RUNS_DAEMON_FLAG) || first_arg_is(RUNS_EXEC_FLAG) {
        None
    } else {
        // Ahead of the completer and the envoy source: a probe must leave the config and
        // cache dirs untouched.
        worker_run::split_worker_run_args(&raw_args).unwrap_or_else(|err| exit_usage_error(&err))
    };
    if worker_run
        .as_ref()
        .is_some_and(|run| run.invocation.stage() == worker_run::protocol::WorkerRunStage::Exec)
    {
        function::clear_inherited_auto_approval();
    }
    std::thread::Builder::new()
        .name(MAIN_THREAD_NAME.into())
        .stack_size(MAIN_STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(MAIN_STACK_SIZE)
                .build()
                .expect("failed to build the tokio runtime")
                .block_on(async_main(raw_args, worker_run))
        })
        .expect("failed to spawn the main bootstrap thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

async fn async_main(
    raw_args: Vec<OsString>,
    worker_run: Option<worker_run::WorkerRunArgs>,
) -> Result<()> {
    if first_arg_is(RUNS_DAEMON_FLAG) {
        return runs::engine::daemon::run_daemon().await;
    }
    if first_arg_is(RUNS_EXEC_FLAG) {
        let code = runs::exec::run_exec().await?;
        process::exit(code);
    }
    if let Some(worker_run) = worker_run {
        if let Some(id) = worker_run.run_child_of {
            runs::exec::mark_run_child(id);
        }
        mark_worker_run_stage(worker_run.invocation.stage());
        if matches!(
            worker_run.invocation,
            worker_run::protocol::WorkerRunInvocation::Launch(_)
        ) {
            setup_logger(true)?;
        }
        let line = worker_run::run(&worker_run.invocation).await?;
        if !line.is_empty() {
            println!("{line}");
        }
        return Ok(());
    }
    CompleteEnv::with_factory(Cli::command).complete();
    let _envoy_dir = register_envoy_source();

    if let Some(invocation) = sandbox::split_sandbox_args(&raw_args)? {
        setup_logger(true)?;
        let code = sandbox::launch(invocation)?;
        if code != 0 {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            process::exit(code);
        }
        return Ok(());
    }

    let program = env::args_os()
        .next()
        .unwrap_or_else(|| OsString::from("coyote"));
    let cli = Cli::try_parse()
        .and_then(|cli| cli.desugar_command_as(&program))
        .unwrap_or_else(|mut err| {
            cli::add_prompt_quoting_tip(&mut err, raw_args.first().map(OsString::as_os_str));
            err.exit()
        });
    reject_unsplit_sandbox(&cli)?;
    if cli.runs_daemon {
        bail!("{RUNS_DAEMON_FLAG} must be the first argument");
    }
    if cli.runs_exec {
        bail!("{RUNS_EXEC_FLAG} must be the first argument");
    }
    if let Err(err) = reject_misplaced_worker_run(&cli) {
        exit_usage_error(&err);
    }
    if let Some(id) = cli.runs_child_of {
        runs::exec::mark_run_child(id);
    }

    if let Some(server) = cli.mcp_oauth_token.as_deref() {
        return print_mcp_oauth_token(server).await;
    }

    if cli.dangerously_skip_permissions {
        unsafe {
            env::set_var("AUTO_CONFIRM", "true");
        }
    }

    if let Some(shell) = cli.completions {
        let mut cmd = Cli::command();
        shell.generate_completions(&mut cmd);
        return Ok(());
    }

    if cli.tail_logs {
        tail_logs(cli.disable_log_colors).await;
        return Ok(());
    }

    if let Some(code) = runs::cli::handle(&cli).await {
        if code != 0 {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            config::envoy::exit_process(code);
        }
        return Ok(());
    }

    let text = if cli.acp_server || cli.worker || cli.memory_migrate.is_some() || cli.add_client {
        None
    } else {
        cli.text()?
    };
    let working_mode = if !cli.acp_server && !cli.worker && text.is_none() && cli.file.is_empty() {
        WorkingMode::Repl
    } else {
        WorkingMode::Cmd
    };
    if (cli.tui || cli.repl) && !working_mode.is_repl() {
        let flag = if cli.tui { "--tui" } else { "--repl" };
        bail!("{flag} requires the interactive mode; drop the prompt");
    }

    if cli.headless || cli.acp_server {
        if cli.headless && !cli.acp_server && text.is_none() && cli.file.is_empty() {
            bail!("--headless requires a prompt argument; REPL mode is not supported");
        }

        unsafe {
            env::set_var("AUTO_CONFIRM", "true");
        }

        HEADLESS.store(true, Ordering::SeqCst);

        if cli.acp_server {
            ACP_SERVER.store(true, Ordering::SeqCst);
        }
    }
    // Headless without setting AUTO_CONFIRM: unless the operator opted in with
    // AUTO_CONFIRM, a question the worker meets is refused rather than answered yes on
    // the operator's behalf.
    if cli.worker {
        HEADLESS.store(true, Ordering::SeqCst);
    }

    if cli.json {
        if text.is_none() && cli.file.is_empty() {
            bail!("--json requires a prompt (argument, -f, or stdin)");
        }

        JSON_OUTPUT.store(true, Ordering::SeqCst);
    }

    let info_flag = cli.info
        || cli.sync_models
        || cli.list_models
        || cli.list_roles
        || cli.list_agents
        || cli.list_rags
        || cli.list_macros
        || cli.list_skills
        || cli.list_sessions;
    let readout_flag = (cli.info
        || cli.list_models
        || cli.list_roles
        || cli.list_agents
        || cli.list_rags
        || cli.list_macros
        || cli.list_skills
        || cli.list_sessions)
        && !cli.sync_models;
    let mcp_inspect =
        cli.mcp_list && cli.mcp_get.is_none() && cli.mcp_remove.is_none() && cli.mcp_add.is_none();
    let vault_inspect = cli.list_secrets
        && cli.add_secret.is_none()
        && cli.get_secret.is_none()
        && cli.update_secret.is_none()
        && cli.delete_secret.is_none();
    let inspection_only =
        (readout_flag || vault_inspect || mcp_inspect) && cli.agent.is_none() && cli.role.is_none();

    let log_path = setup_logger(cli.acp_server || cli.worker)?;

    if run_cli_flag(&cli, inspection_only, mcp_inspect, vault_inspect).await? {
        return Ok(());
    }

    let abort_signal = create_abort_signal();
    let start_mcp_servers = cli.agent.is_none() && cli.role.is_none() && !cli.worker;
    let mut cfg = Config::load_with_interpolation(info_flag, readout_flag).await?;
    // Before `from_config*`, which refuses `mesh.enabled` without function calling.
    if cli.no_mesh {
        cfg.mesh.enabled = false;
    }
    let mut app_config = if readout_flag {
        AppConfig::from_config_lenient(cfg)?
    } else {
        AppConfig::from_config(cfg)?
    };
    if cli.no_workspace_mcp {
        app_config.no_workspace_mcp = true;
    }
    if cli.no_workspace_macros {
        app_config.no_workspace_macros = true;
    }
    app_config.ui = Some(config::run_ui(
        cli.macro_name.is_some(),
        io::stdin().is_terminal(),
        *IS_STDOUT_TERMINAL,
        cli.tui,
        cli.repl,
        app_config.ui,
    ));
    let app_config: Arc<AppConfig> = Arc::new(app_config);
    let app_state: Arc<AppState> = Arc::new(
        AppState::init(
            app_config,
            log_path,
            start_mcp_servers,
            info_flag,
            inspection_only,
            abort_signal.clone(),
        )
        .await?,
    );
    let mut ctx = RequestContext::bootstrap(app_state, working_mode, info_flag)?;
    if cli.worker {
        let code = match worker::run_worker(ctx).await {
            Ok(()) => 0,
            Err(err) => {
                render_error(err);
                1
            }
        };
        config::envoy::exit_process(code);
    }
    let app_config = Arc::clone(&ctx.app.config);
    if !inspection_only {
        ctx.bootstrap_tools(&app_config, start_mcp_servers, abort_signal.clone())
            .await?;
    }

    {
        let app = &*ctx.app.config;
        if app.highlight {
            let render_opts = app.render_options()?;
            if let Some(ref theme) = render_opts.theme {
                utils::init_tool_colors(theme);
            }
            set_global_render_config(prompt_theme(render_opts)?)
        }
    }

    if let Err(err) = run(ctx, cli, text, abort_signal).await {
        render_error(err);
        config::envoy::exit_process(1);
    }
    Ok(())
}

/// The CLI-only flag paths, in the order the flags take precedence; each
/// finishes the run before any UI starts. `Ok(false)` means no such flag
/// was given and the caller goes on to the REPL or TUI.
#[expect(
    clippy::disallowed_methods,
    reason = "the CLI flag paths of main (--install, --update, --vault, ...) and install_builtins (Skip mode, never prompts); each returns before any UI starts"
)]
async fn run_cli_flag(
    cli: &Cli,
    inspection_only: bool,
    mcp_inspect: bool,
    vault_inspect: bool,
) -> Result<bool> {
    if let Some(path) = &cli.generate_models {
        catalog::generate_models_file(path).await?;
        return Ok(true);
    }

    if let Some(version) = &cli.update {
        let version = version.clone();
        let force = cli.force;
        let prompter = InquirePrompter::new(Arc::default());
        tokio::task::spawn_blocking(move || {
            config::run_self_update(version, force, &prompter, " or pass --force.")
        })
        .await??;
        return Ok(true);
    }

    if cli.list_bundles {
        config::list_installed_bundles()?;
        return Ok(true);
    }

    if let Some(scope) = cli.memory_migrate {
        let round_chains = memory_migrate::configured_round_chains().context(
            "memory_round_chains could not be read; fix the config and rerun --memory-migrate",
        )?;
        let report = memory_migrate::run(scope, cli.apply, round_chains)?;
        print!("{report}");
        report.into_result()?;
        return Ok(true);
    }

    // Ahead of install_builtins, so a refused run writes nothing.
    if cli.add_client {
        let prompter = InquirePrompter::new(Arc::default());
        add_client_cli(&paths::config_file(), &prompter, &mut |line| {
            println!("{line}")
        })
        .await?;
        return Ok(true);
    }

    if !inspection_only {
        install_builtins(&InquirePrompter::new(Arc::default()))?;
    }

    if let Some(category) = cli.install_builtins {
        config::install_assets(
            category,
            &InquirePrompter::new(Arc::default()),
            cli.yes,
            " or pass --yes.",
        )?;
        return Ok(true);
    }

    if let Some(value) = cli.install.as_deref() {
        config::install_or_update(
            value,
            cli.git_host.as_deref(),
            cli.filter,
            cli.install_force,
            config::InstallIo {
                prefix: config::CommandPrefix::default(),
                prompter: &InquirePrompter::new(Arc::default()),
                remedy: config::CLI_CONFLICT_REMEDY,
                force_flag: "--install-force",
            },
        )?;
        return Ok(true);
    }

    if let Some(spec) = cli.update_bundle.as_deref() {
        config::update_bundle(spec, cli.yes, &InquirePrompter::new(Arc::default()))?;
        return Ok(true);
    }

    if let Some(name) = cli.uninstall.as_deref() {
        config::uninstall_bundle(name, cli.yes, &InquirePrompter::new(Arc::default()))?;
        return Ok(true);
    }

    if let Some(client_arg) = &cli.authenticate {
        let cfg = Config::load_with_interpolation(true, false).await?;
        let app_config = AppConfig::from_config(cfg)?;
        let prompter = InquirePrompter::new(Arc::default());
        let (client_name, provider) =
            resolve_oauth_client(client_arg.as_deref(), &app_config.clients, &prompter)?;
        oauth::run_oauth_flow(
            &*provider,
            &client_name,
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await?;
        return Ok(true);
    }

    if let Some(server_name) = &cli.auth_mcp {
        let cfg = Config::load_with_interpolation(true, false).await?;
        let app_config = AppConfig::from_config(cfg)?;
        let vault = Vault::init(&app_config)?;
        let mcp_path = paths::mcp_config_file();
        if !mcp_path.exists() {
            bail!(
                "No MCP configuration file found at '{}'",
                mcp_path.display()
            );
        }

        let raw = tokio::fs::read_to_string(&mcp_path)
            .await
            .with_context(|| format!("Failed to read MCP config at '{}'", mcp_path.display()))?;

        let spec = auth_mcp_server_spec(&raw, &vault, server_name)?;
        if !spec.is_remote() {
            bail!(
                "MCP server '{server_name}' is a stdio server; OAuth is only supported for http/sse servers"
            );
        }

        let url = spec.url.as_deref().expect("validated: remote spec has url");
        let prompter = InquirePrompter::new(Arc::default());
        mcp::oauth::run_mcp_oauth_flow(
            server_name,
            url,
            spec.oauth.as_ref(),
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await?;
        println!("Authentication saved. '{server_name}' is now available for use.");

        return Ok(true);
    }

    let mcp_action =
        cli.mcp_list || cli.mcp_get.is_some() || cli.mcp_remove.is_some() || cli.mcp_add.is_some();
    if mcp_action {
        let cfg = Config::load_with_interpolation(true, mcp_inspect).await?;
        let app_config = if mcp_inspect {
            AppConfig::from_config_lenient(cfg)?
        } else {
            AppConfig::from_config(cfg)?
        };
        let vault = if mcp_inspect {
            Vault::init_lenient(&app_config)
        } else {
            Vault::init(&app_config)?
        };

        mcp::manage::handle(cli, &vault)?;

        return Ok(true);
    }

    let vault_flags = cli.add_secret.is_some()
        || cli.get_secret.is_some()
        || cli.update_secret.is_some()
        || cli.delete_secret.is_some()
        || cli.list_secrets;
    if vault_flags {
        let cfg = Config::load_with_interpolation(true, vault_inspect).await?;
        let app_config = if vault_inspect {
            AppConfig::from_config_lenient(cfg)?
        } else {
            AppConfig::from_config(cfg)?
        };
        let vault = Vault::init(&app_config)?;
        Vault::handle_vault_flags(cli, &vault, &InquirePrompter::new(Arc::default()))?;
        return Ok(true);
    }

    Ok(false)
}

async fn run(
    mut ctx: RequestContext,
    cli: Cli,
    text: Option<String>,
    abort_signal: AbortSignal,
) -> Result<()> {
    if cli.sync_models {
        let url = ctx.app.config.sync_models_url();
        return sync_models(url.as_deref(), abort_signal.clone()).await;
    }

    if cli.list_models {
        let models = list_models(ctx.app.config.as_ref(), ModelType::Chat)
            .iter()
            .map(|model| model.id())
            .collect::<Vec<_>>()
            .join("\n");
        println!("{models}");
        return Ok(());
    }
    if cli.list_roles {
        let roles = paths::list_roles(true).join("\n");
        println!("{roles}");
        return Ok(());
    }
    if cli.list_agents {
        let agents = list_agents_for_humans()
            .iter()
            .map(AgentListing::list_line)
            .collect::<Vec<_>>()
            .join("\n");
        println!("{agents}");
        return Ok(());
    }
    if cli.list_rags {
        let rags = paths::list_rags().join("\n");
        println!("{rags}");
        return Ok(());
    }
    if cli.list_macros {
        let macros = paths::list_macros().join("\n");
        println!("{macros}");
        return Ok(());
    }
    if cli.list_skills {
        let skills = paths::list_skills().join("\n");
        println!("{skills}");
        return Ok(());
    }
    let skills = cli.skills();
    if skills.len() == 1 {
        let name = &skills[0];
        paths::validate_skill_name(name)?;
        if !paths::has_skill(name) {
            if json_output() {
                bail!("Skill '{name}' is not installed");
            }
            let app = Arc::clone(&ctx.app.config);
            print!("{}", ctx.upsert_skill(app.as_ref(), name)?);
            return Ok(());
        }
    } else if skills.len() > 1 {
        for name in &skills {
            paths::validate_skill_name(name)?;
            if !paths::has_skill(name) {
                bail!("Skill '{name}' is not installed");
            }
        }
    }

    if cli.dry_run {
        ctx.update_app_config(|app| app.dry_run = true);
    }

    if let Some(agent) = &cli.agent {
        if cli.build_tools {
            info!("Building tools for agent '{agent}'...");
            Agent::init(
                &ctx.app.config,
                &ctx.app,
                &ctx.model,
                ctx.info_flag,
                agent,
                abort_signal.clone(),
                Arc::clone(&ctx.prompter),
            )
            .await?;
            return Ok(());
        }

        let session = cli.session.as_ref().map(|v| match v {
            Some(v) => v.as_str(),
            None => TEMP_SESSION_NAME,
        });
        if !cli.agent_variable.is_empty() {
            ctx.agent_variables = Some(
                cli.agent_variable
                    .chunks(2)
                    .map(|v| (v[0].to_string(), v[1].to_string()))
                    .collect(),
            );
        }
        let app = Arc::clone(&ctx.app.config);
        ctx.use_agent(app.as_ref(), agent, session, abort_signal.clone())
            .await?;
        // The top-level agent bracket does NOT open here: the inspection
        // flags below (--list-sessions, --info, --rebuild-rag, --init-*)
        // return early without running the agent, and an open bracket on
        // those paths would leak `agent.started` with no terminal event.
        // It opens at the dispatch sites further down, where a run is
        // actually committed, including the --macro arm, which executes
        // rather than inspects.
    } else {
        let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
        if let Some(prompt) = &cli.temp_role {
            ctx.use_temp_role(app.as_ref(), prompt)?;
        } else if let Some(name) = &cli.role {
            ctx.use_role(app.as_ref(), name, abort_signal.clone())
                .await?;
        } else if cli.execute {
            ctx.use_role(app.as_ref(), SHELL_ROLE, abort_signal.clone())
                .await?;
        } else if cli.code {
            ctx.use_role(app.as_ref(), CODE_ROLE, abort_signal.clone())
                .await?;
        }
        if let Some(session) = &cli.session {
            ctx.use_session(
                app.as_ref(),
                session.as_ref().map(|v| v.as_str()),
                abort_signal.clone(),
            )
            .await?;
        }
        if let Some(rag) = &cli.rag {
            ctx.use_rag(Some(rag), abort_signal.clone()).await?;
        }
    }

    if cli.build_tools {
        return Ok(());
    }

    if cli.list_sessions {
        let sessions = ctx.list_sessions().join("\n");
        println!("{sessions}");
        return Ok(());
    }
    if let Some(model_id) = &cli.model {
        let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
        ctx.set_model_on_role_like(app.as_ref(), model_id)?;
    }
    if cli.no_stream {
        ctx.update_app_config(|app| app.stream = false);
    }
    if cli.raw_markdown {
        ctx.update_app_config(|app| app.raw_markdown = true);
    }
    if cli.no_memory {
        ctx.update_app_config(|app| app.memory = Some(false));
    }
    if cli.no_workspace_instructions {
        ctx.update_app_config(|app| app.workspace_instructions = Some(false));
    }
    if !cli.workspace_instructions_file.is_empty() {
        let files = cli.workspace_instructions_file.clone();
        ctx.update_app_config(|app| {
            app.workspace_instructions_files = Some(files);
        });
    }
    if cli.empty_session {
        ctx.empty_session()?;
    }
    if cli.save_session {
        ctx.set_save_session_this_time()?;
    }
    if let Some(scope) = cli.init_memory {
        let (path, content) = match scope {
            MemoryScope::Global => (
                paths::global_memory_index_file(),
                "# Global Memory\n\n<!-- Universal facts about you go here. The LLM uses this as always-on context. -->\n<!-- Drill files (when created) are listed below. -->\n",
            ),
            MemoryScope::Workspace => {
                let root = memory::init_workspace_root(&env::current_dir()?);
                (
                    paths::workspace_memory_index_file_for(&root),
                    "# Workspace Memory Index\n\n<!-- Facts about this project go here. The LLM uses this as always-on context. -->\n<!-- Drill files (when created) are listed below. -->\n",
                )
            }
        };

        if path.exists() {
            eprintln!("Memory marker already exists at '{}'.", path.display());
            return Ok(());
        }

        match scope {
            MemoryScope::Global => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, content)?;
            }
            MemoryScope::Workspace => memory::write_workspace_memory_index(&path, content)?,
        }
        println!("✓ Created memory marker at '{}'.", path.display());
        return Ok(());
    }
    if cli.init_instructions {
        let path = env::current_dir()?.join(WORKSPACE_INSTRUCTIONS_FILE_NAME);

        if path.exists() {
            eprintln!(
                "Workspace instructions already exist at '{}'.",
                path.display()
            );

            return Ok(());
        }

        fs::write(
            &path,
            "# Project Instructions\n\n<!-- Human-curated instructions for AI agents working in this repo. -->\n<!-- Coyote injects this file into the system prompt read-only, in full. -->\n",
        )?;
        println!("✓ Created workspace instructions at '{}'.", path.display());

        return Ok(());
    }
    if cli.info {
        let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
        let info = ctx.info(app.as_ref())?;
        println!("{info}");
        return Ok(());
    }
    let is_repl = ctx.working_mode.is_repl();
    if cli.rebuild_rag {
        ctx.rebuild_rag(abort_signal.clone()).await?;
        if is_repl {
            return Ok(());
        }
    }
    if let Some(name) = &cli.macro_name {
        ctx.top_level_agent_started();
        publish_mesh_snapshot(&ctx, TurnState::working_now());
        let result = macro_execute(&mut ctx, name, text.as_deref(), abort_signal.clone()).await;
        ctx.cancel_background_tasks();
        publish_mesh_snapshot(&ctx, TurnState::idle_now());
        ctx.top_level_agent_finished(result.as_ref().err(), Some(&abort_signal));
        hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
        return result;
    }
    if cli.execute && !is_repl {
        // Dispatch committed: open the top-level agent bracket only now,
        // past every inspection-flag early return above.
        ctx.top_level_agent_started();
        publish_mesh_snapshot(&ctx, TurnState::working_now());
        let result = async {
            let input = create_input(&ctx, text, &cli.file, abort_signal.clone()).await?;
            shell_execute(&mut ctx, &SHELL, input, abort_signal.clone()).await
        }
        .await;
        publish_mesh_snapshot(&ctx, TurnState::idle_now());
        ctx.top_level_agent_finished(result.as_ref().err(), Some(&abort_signal));
        hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
        return result;
    }

    {
        let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
        ctx.apply_prelude(app.as_ref(), abort_signal.clone())
            .await?;
    }

    for name in &cli.skills() {
        ctx.load_skill_repl(name, abort_signal.clone()).await?;
    }

    if cli.acp_server {
        ctx.render_mode = RenderMode::Silent;
        ctx.ui = Arc::new(SilentSink);
        let result = acp::run_acp_server(ctx, abort_signal).await;
        hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
        return result;
    }

    // Dispatch committed (headless directive or REPL): open the top-level
    // agent bracket only now, past every inspection-flag early return
    // above. The ACP server stays unbracketed deliberately. The headless
    // arm closes the bracket below; the REPL closes it at teardown (or on
    // an interactive agent switch).
    let (run_stats, mesh) = begin_run(&mut ctx, !is_repl);
    match is_repl {
        false => {
            // Armed only around a mesh, which has a farewell to send: arming replaces the
            // default disposition of TERM, HUP and INT on unix (ctrl_c and ctrl_break on
            // Windows), and a run without a node keeps dying the old way.
            let mut termination = mesh.as_ref().and_then(|_| {
                Termination::arm()
                    .map_err(|err| warn!("Failed to arm the termination signals: {err}"))
                    .ok()
            });
            let signal = async {
                match termination.as_mut() {
                    Some(termination) => termination.recv().await,
                    None => std::future::pending().await,
                }
            };
            let json_report = json_output();
            if json_report {
                ctx.render_mode = RenderMode::Silent;
            }
            let started_at = Instant::now();
            let model = ctx.current_model().id();
            let session_id = ctx.session.as_ref().map(|s| s.name().to_string());
            publish_mesh_snapshot(&ctx, TurnState::working_now());
            let turn = async {
                let mut input = create_input(&ctx, text, &cli.file, abort_signal.clone()).await?;
                input.use_embeddings(abort_signal.clone()).await?;
                start_directive(&mut ctx, input, cli.code, abort_signal.clone()).await
            };
            // The aborted turn gets what the kill grace leaves after the mesh's stop budget.
            let abort_wait = job_kill_grace().saturating_sub(headless_stop_budget());
            let (result, cause) = run_until_signal(turn, signal, &abort_signal, abort_wait).await;
            let elapsed = started_at.elapsed();
            publish_mesh_snapshot(&ctx, TurnState::idle_now());
            let result = end_one_shot_run(&mut ctx, mesh, cause, result, &abort_signal).await;
            hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
            if json_report {
                cli::json_output::emit(&result, model, session_id, &run_stats, elapsed);
            }
            runs::exec::write_run_usage(&run_stats.snapshot());
            result.map(|_| ())
        }
        true => {
            let full_screen = ctx.ui_kind() == config::UiKind::Tui;
            if full_screen {
                // Refused here, before the models refresh and the REPL
                // setup are started on the UI's behalf; `tui::run` checks
                // again so it holds on its own, whoever calls it.
                tui::ensure_tty()?;
            } else if !*IS_STDOUT_TERMINAL {
                bail!("No TTY for REPL")
            }
            maybe_spawn_models_refresh(&ctx.app.config);
            config::child_sessions::sweep_orphans();
            // Both shells save pasted images to the same cache.
            sweep_stale_pasted_images();
            if full_screen {
                return tui::run(ctx).await;
            }
            start_interactive(ctx).await
        }
    }
}

async fn start_directive(
    ctx: &mut RequestContext,
    input: Input,
    code_mode: bool,
    abort_signal: AbortSignal,
) -> Result<DirectiveOutcome> {
    let bracket = TurnBracket::enter(ctx);
    let result = start_directive_inner(ctx, input, code_mode, abort_signal.clone()).await;
    bracket.finish(ctx, &abort_signal, result)
}

/// Opens the top-level agent bracket before a one-shot run starts its mesh, so
/// `agent.started` fires before `mesh.started`. The REPL starts its mesh itself.
fn begin_run(ctx: &mut RequestContext, one_shot: bool) -> (Arc<RunStats>, Option<HeadlessMesh>) {
    ctx.top_level_agent_started();
    let run_stats = ctx.begin_run_stats();
    let mesh = one_shot.then(|| HeadlessMesh::begin(ctx)).flatten();
    (run_stats, mesh)
}

/// Stops the mesh, saves the session when the turn succeeded, then closes the
/// top-level agent bracket, so `mesh.stopped` fires before `agent.completed`.
async fn end_one_shot_run<T>(
    ctx: &mut RequestContext,
    mesh: Option<HeadlessMesh>,
    cause: StopCause,
    result: Result<T>,
    abort_signal: &AbortSignal,
) -> Result<T> {
    if let Some(mesh) = mesh {
        mesh.finish(ctx, cause).await;
    }
    let result = match cause {
        // A turn that still finished inside the abort wait was asked to stop, so the
        // run ends as an aborted turn and saves nothing.
        StopCause::Signal => result.and_then(|_| Err(aborted_turn())),
        // After the mesh's stop, so an instance id a late join minted is saved with
        // the session.
        StopCause::EndOfRun => result.and_then(|outcome| ctx.exit_session().map(|()| outcome)),
    };
    ctx.top_level_agent_finished(result.as_ref().err(), Some(abort_signal));
    result
}

fn aborted_turn() -> anyhow::Error {
    anyhow!("Aborted.")
}

/// Runs `work` to its end unless `signal` resolves first. Then the work is aborted
/// the way Ctrl-C aborts it and gets `abort_wait` to end through its own error path;
/// past that it is dropped, so a turn deaf to the abort cannot hold the exit.
async fn run_until_signal<T>(
    work: impl Future<Output = Result<T>>,
    signal: impl Future<Output = ()>,
    abort_signal: &AbortSignal,
    abort_wait: Duration,
) -> (Result<T>, StopCause) {
    let mut work = pin!(work);
    tokio::select! {
        biased;
        result = &mut work => (result, StopCause::EndOfRun),
        () = signal => {
            abort_signal.set_ctrlc();
            let result = tokio::time::timeout(abort_wait, work)
                .await
                .unwrap_or_else(|_| Err(aborted_turn()));
            (result, StopCause::Signal)
        }
    }
}

async fn start_directive_inner(
    ctx: &mut RequestContext,
    input: Input,
    code_mode: bool,
    abort_signal: AbortSignal,
) -> Result<DirectiveOutcome> {
    ctx.session_abort = Some(abort_signal.clone());
    let extract_code = !*IS_STDOUT_TERMINAL && code_mode;
    let mut runner = headless_completion_runner(extract_code);
    let mut driver = TurnDriver {
        runner: &mut runner,
        mode: TurnMode::Headless,
    };
    driver
        .run_turn(ctx, abort_signal, input, false, None)
        .await?;
    // The turn's final reply, chat or graph, is the last message it recorded.
    let output = ctx
        .last_message
        .as_ref()
        .map(|message| message.output.clone())
        .unwrap_or_default();
    Ok(DirectiveOutcome::new(ctx, output))
}

/// One model call as a headless directive makes it: build the client, run
/// the before-hook, then stream unless the input or code extraction (which
/// needs the whole reply) says otherwise.
fn headless_completion_runner(
    extract_code: bool,
) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
{
    move |input, ctx, abort| {
        Box::pin(async move {
            let client = input.create_client()?;
            ctx.before_chat_completion(input)?;
            if !input.stream() || extract_code {
                call_chat_completions(input, true, extract_code, client.as_ref(), ctx, abort).await
            } else {
                call_chat_completions_streaming(input, client.as_ref(), ctx, abort).await
            }
        })
    }
}

async fn start_interactive(ctx: RequestContext) -> Result<()> {
    let mut repl: Repl = Repl::init(ctx)?;
    repl.run().await
}

#[expect(
    clippy::disallowed_methods,
    reason = "the -e flow; the process never reaches a UI"
)]
async fn shell_execute(
    ctx: &mut RequestContext,
    shell: &Shell,
    mut input: Input,
    abort_signal: AbortSignal,
) -> Result<()> {
    let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
    // Each revision round is its own turn: the recursive 'r' call re-enters.
    let bracket = TurnBracket::enter(ctx);
    let result = shell_execute_turn(ctx, &input, abort_signal.clone()).await;
    let (client, eval_str) = bracket.finish(ctx, &abort_signal, result)?;
    if app.dry_run {
        app.print_markdown(&eval_str)?;
        return Ok(());
    }
    if *IS_STDOUT_TERMINAL {
        let options = ["execute", "revise", "describe", "copy", "quit"];
        let command = color_text(eval_str.trim(), nu_ansi_term::Color::Rgb(255, 165, 0));
        let first_letter_color = nu_ansi_term::Color::Cyan;
        let prompt_text = options
            .iter()
            .map(|v| format!("{}{}", color_text(&v[0..1], first_letter_color), &v[1..]))
            .collect::<Vec<String>>()
            .join(&dimmed_text(" | "));
        loop {
            println!("{command}");
            let answer_char =
                read_single_key(&['e', 'r', 'd', 'c', 'q'], 'e', &format!("{prompt_text}: "))?;

            match answer_char {
                'e' => {
                    debug!("{} {:?}", shell.cmd, [&shell.arg, &eval_str]);
                    let code = run_command(&shell.cmd, &[&shell.arg, &eval_str], None)?;
                    if code == 0 && app.save_shell_history {
                        let _ = append_to_shell_history(&shell.name, &eval_str, code);
                    }
                    ctx.top_level_agent_finished(None, None);
                    hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
                    config::envoy::exit_process(code);
                }
                'r' => {
                    let revision = Text::new("Enter your revision:").prompt()?;
                    let text = format!("{}\n{revision}", input.text());
                    input.set_text(text);
                    return Box::pin(shell_execute(ctx, shell, input, abort_signal.clone())).await;
                }
                'd' => {
                    let role = ctx.retrieve_role(app.as_ref(), EXPLAIN_SHELL_ROLE)?;
                    let input = Input::from_str(ctx, &eval_str, Some(role))?;
                    if input.stream() {
                        call_chat_completions_streaming(
                            &input,
                            client.as_ref(),
                            ctx,
                            abort_signal.clone(),
                        )
                        .await?;
                    } else {
                        call_chat_completions(
                            &input,
                            true,
                            false,
                            client.as_ref(),
                            ctx,
                            abort_signal.clone(),
                        )
                        .await?;
                    }
                    println!();
                    continue;
                }
                'c' => {
                    set_text(&eval_str)?;
                    println!("{}", dimmed_text("✓ Copied the command."));
                }
                _ => {}
            }
            break;
        }
    } else {
        println!("{eval_str}");
    }
    Ok(())
}

async fn shell_execute_turn(
    ctx: &mut RequestContext,
    input: &Input,
    abort_signal: AbortSignal,
) -> Result<(Box<dyn Client>, String)> {
    let app: Arc<AppConfig> = Arc::clone(&ctx.app.config);
    let client = input.create_client()?;
    ctx.before_chat_completion(input)?;
    let (eval_str, _) =
        call_chat_completions(input, false, true, client.as_ref(), ctx, abort_signal).await?;

    ctx.after_chat_completion(app.as_ref(), input, &eval_str, &[])?;
    if eval_str.is_empty() {
        bail!("No command generated");
    }
    Ok((client, eval_str))
}

async fn create_input(
    ctx: &RequestContext,
    text: Option<String>,
    file: &[String],
    abort_signal: AbortSignal,
) -> Result<Input> {
    let text = text.unwrap_or_default();
    let input = if file.is_empty() {
        Input::from_str(ctx, &text, None)?
    } else {
        Input::from_files_with_spinner(ctx, &text, file.to_vec(), None, abort_signal).await?
    };
    if input.is_empty() {
        bail!("No input");
    }
    input.guard_images()?;
    Ok(input)
}

/// `--sandbox` is split off before clap runs; reaching the parser with it set
/// would run the request unsandboxed on the host.
fn reject_unsplit_sandbox(cli: &Cli) -> Result<()> {
    if cli.sandbox {
        bail!(
            "Internal error: --sandbox reached the host argument parser instead of being forwarded"
        );
    }

    Ok(())
}

fn reject_misplaced_worker_run(cli: &Cli) -> Result<()> {
    if let Some(arg) = cli
        .prompt_args()
        .iter()
        .find(|arg| worker_run::is_worker_flag(OsStr::new(arg)))
    {
        bail!("{arg} is a worker-run argument; --worker-run=<stage> must be the first argument");
    }

    Ok(())
}

fn mark_worker_run_stage(stage: worker_run::protocol::WorkerRunStage) {
    WORKER_RUN_EXEC.store(
        stage == worker_run::protocol::WorkerRunStage::Exec,
        Ordering::SeqCst,
    );
}

/// Exits 2, the status clap gives a usage error, for argv refused outside clap.
fn exit_usage_error(err: &anyhow::Error) -> ! {
    eprintln!("error: {err:#}");
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    config::envoy::exit_process(2);
}

/// sbx's credential command captures stdout as the bearer token, so nothing
/// else may be written there.
async fn print_mcp_oauth_token(server: &str) -> Result<()> {
    let token = resolve_mcp_oauth_token(server).await?;
    io::stdout().write_all(token.as_bytes())?;
    io::stdout().flush()?;
    Ok(())
}

async fn resolve_mcp_oauth_token(server: &str) -> Result<String> {
    if env::var_os(sandbox::SANDBOX_ENV_FLAG).is_some() {
        bail!(
            "Refusing to print an MCP OAuth token: ${} is set, and this command runs on the host only",
            sandbox::SANDBOX_ENV_FLAG
        );
    }

    if !is_safe_mcp_server_name(server) {
        bail!("Invalid MCP server name '{server}': it must not contain '/', '\\' or '..'");
    }

    match mcp_token_for_proxy(server).await {
        ProxyTokenStatus::Fresh(token) => Ok(token),
        ProxyTokenStatus::Stale(token) => {
            eprintln!(
                "Warning: refreshing the OAuth token for MCP server '{server}' failed; serving the current token. Run `coyote --auth-mcp {server}` to re-authenticate"
            );
            Ok(token)
        }
        ProxyTokenStatus::Unavailable(McpTokenStatus::NotAuthenticated) => bail!(
            "MCP server '{server}' has no stored OAuth token; run `coyote --auth-mcp {server}`"
        ),
        ProxyTokenStatus::Unavailable(McpTokenStatus::RefreshFailed | McpTokenStatus::Token(_)) => {
            bail!(
                "Failed to refresh the OAuth token for MCP server '{server}'; run `coyote --auth-mcp {server}`"
            )
        }
    }
}

fn setup_logger(console_to_stderr: bool) -> Result<Option<PathBuf>> {
    let (log_level, log_path) = paths::log_config()?;
    if log_level == LevelFilter::Off {
        return Ok(None);
    }
    let encoder = Box::new(PatternEncoder::new(
        "{d(%Y-%m-%d %H:%M:%S%.3f)(utc)} <{i}> [{l}] {f}:{L} - {m}{n}",
    ));
    let log_filter = env::var(get_env_name("log_filter")).ok();
    let console_appender = |encoder: Box<PatternEncoder>| {
        let mut builder = ConsoleAppender::builder().encoder(encoder);
        if console_to_stderr {
            builder = builder.target(Target::Stderr);
        }
        builder.build()
    };
    match log_path.clone() {
        None => {
            log4rs::init_config(init_console_logger(
                log_level,
                log_filter,
                console_appender(encoder),
            ))?;
        }
        Some(path) => {
            ensure_parent_exists(&path)?;

            let archive_pattern = path
                .with_extension("archived.{}.log")
                .to_string_lossy()
                .into_owned();
            let trigger = SizeTrigger::new(10 * 1024 * 1024);
            let roller = FixedWindowRoller::builder()
                .build(&archive_pattern, paths::LOG_ARCHIVE_COUNT)
                .unwrap();
            let policy = CompoundPolicy::new(Box::new(trigger), Box::new(roller));

            let file_appender = RollingFileAppender::builder()
                .encoder(encoder.clone())
                .build(path, Box::new(policy));

            match file_appender {
                Ok(appender) => {
                    log4rs::init_config(init_file_logger(log_level, log_filter, appender))?
                }
                Err(_) => log4rs::init_config(init_console_logger(
                    log_level,
                    log_filter,
                    console_appender(encoder),
                ))?,
            };
        }
    }
    Ok(log_path)
}

fn init_file_logger(
    log_level: LevelFilter,
    log_filter: Option<String>,
    file_appender: RollingFileAppender,
) -> log4rs::Config {
    let root_log_level = if log_filter.is_some() {
        LevelFilter::Off
    } else {
        log_level
    };
    let mut config_builder = log4rs::Config::builder()
        .appender(Appender::builder().build("logfile", Box::new(file_appender)));

    if let Some(filter) = log_filter {
        config_builder = config_builder.logger(Logger::builder().build(filter, log_level));
    }

    config_builder
        .build(Root::builder().appender("logfile").build(root_log_level))
        .unwrap()
}

fn init_console_logger(
    log_level: LevelFilter,
    log_filter: Option<String>,
    console_appender: ConsoleAppender,
) -> log4rs::Config {
    let root_log_level = if log_filter.is_some() {
        LevelFilter::Off
    } else {
        log_level
    };
    let mut config_builder = log4rs::Config::builder()
        .appender(Appender::builder().build("console", Box::new(console_appender)));

    if let Some(filter) = log_filter {
        config_builder = config_builder.logger(Logger::builder().build(filter, log_level));
    }

    config_builder
        .build(Root::builder().appender("console").build(root_log_level))
        .unwrap()
}

/// The OAuth client to sign in to: the one named by `explicit`, the only
/// OAuth-capable one, or a pick between several. The pick, and the
/// no-terminal refusal naming `--authenticate <CLIENT_NAME>` as its
/// remedy, is reached from the CLI alone: the REPL's `.authenticate`
/// names either the client it was given or the current model's, so under
/// it `explicit` is never `None`.
fn resolve_oauth_client(
    explicit: Option<&str>,
    clients: &[ClientConfig],
    prompter: &dyn Prompter,
) -> Result<(String, Box<dyn OAuthProvider>)> {
    let find_by_name = |name: &str| -> Option<&ClientConfig> {
        clients.iter().find(|cc| {
            let (n, _, auth) = oauth::client_config_info(cc);
            n == name && auth == Some("oauth")
        })
    };

    let target = if let Some(name) = explicit {
        find_by_name(name)
            .ok_or_else(|| anyhow!("Client '{name}' not found or doesn't support OAuth"))?
    } else {
        let candidates = oauth::list_oauth_capable_clients(clients);
        match candidates.len() {
            0 => bail!("No OAuth-capable clients configured."),
            1 => find_by_name(&candidates[0]).unwrap(),
            _ => {
                crate::prompt::require_human(
                    prompter,
                    format_args!(
                        "pick between the OAuth-capable clients ({})",
                        candidates.join(", ")
                    ),
                    " or pass --authenticate <CLIENT_NAME>.",
                )?;
                let choice = crate::prompt::select_closed(
                    prompter,
                    "Select a client to authenticate:",
                    candidates,
                )?;
                find_by_name(&choice)
                    .ok_or_else(|| anyhow!("Selected client '{choice}' not found"))?
            }
        }
    };

    let name = oauth::client_config_info(target).0.to_string();
    let provider = oauth::get_oauth_provider_for_client(target, &client::ALL_PROVIDER_MODELS)
        .ok_or_else(|| {
            anyhow!(
                "Could not build OAuth provider for '{name}' (no oauth config in models.yaml or user config)"
            )
        })?;

    Ok((name, provider))
}

/// The entry `--auth-mcp` authenticates. Only the target's own secrets
/// matter: another server with a missing secret does not stop it.
fn auth_mcp_server_spec(content: &str, vault: &Vault, server_name: &str) -> Result<McpServer> {
    let mut mcp_config =
        load_mcp_servers(content, vault).context("Failed to load MCP config file")?;
    if let Some(spec) = mcp_config.mcp_servers.swap_remove(server_name) {
        return Ok(spec);
    }
    match mcp_config.blocked.get(server_name) {
        Some(secrets) => bail!("{}", McpMissingSecrets::new(server_name, secrets)),
        None => bail!("MCP server '{server_name}' not found in mcp.json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Model, ModelData};
    use crate::prompt::{
        HeadlessPrompter, NeedsHuman, PromptAction, PromptAnswer, ScriptedPrompter,
    };
    use serial_test::serial;

    fn oauth_client(name: &str) -> ClientConfig {
        serde_yaml::from_str(&format!("type: claude\nname: {name}\nauth: oauth\n")).unwrap()
    }

    /// With more than one OAuth-capable client and none named, the pick is
    /// a closed Select through the prompter.
    #[test]
    #[serial]
    fn resolve_oauth_client_asks_which_client_through_the_prompter() {
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let clients = [oauth_client("work"), oauth_client("home")];
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("home".into())]);

        let (name, _) = resolve_oauth_client(None, &clients, &prompter).unwrap();

        assert_eq!(name, "home");
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(requests[0].question, "Select a client to authenticate:");
        assert!(requests[0].closed);
        assert_eq!(requests[0].options, ["work", "home"]);
    }

    /// Without a terminal the pick is refused up front in the shared
    /// refusal shape, naming the flag that skips the menu.
    #[test]
    #[serial]
    fn resolve_oauth_client_without_a_tty_is_refused_before_any_prompt() {
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let clients = [oauth_client("work"), oauth_client("home")];
        let prompter = ScriptedPrompter::refusing();

        let err = resolve_oauth_client(None, &clients, &prompter)
            .map(|(name, _)| name)
            .unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with("Refusing to pick between the OAuth-capable clients (work, home)"),
            "{message}"
        );
        assert!(
            message.ends_with("Re-run in a terminal or pass --authenticate <CLIENT_NAME>."),
            "{message}"
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    #[serial]
    fn resolve_oauth_client_with_no_human_is_refused() {
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let clients = [oauth_client("work"), oauth_client("home")];

        let err = resolve_oauth_client(None, &clients, &HeadlessPrompter)
            .map(|(name, _)| name)
            .unwrap_err();

        assert!(NeedsHuman::caused(&err), "{err:?}");
    }

    #[test]
    fn resolve_oauth_client_with_one_candidate_never_prompts() {
        let clients = [oauth_client("work")];

        let (name, _) =
            resolve_oauth_client(None, &clients, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(name, "work");
    }

    #[test]
    fn reject_unsplit_sandbox_refuses_a_parsed_sandbox_flag() {
        let cli = Cli::try_parse_from(["coyote", "--sandbox"]).unwrap();

        let err = reject_unsplit_sandbox(&cli).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Internal error: --sandbox reached the host argument parser instead of being forwarded"
        );
    }

    #[test]
    fn reject_unsplit_sandbox_allows_a_plain_invocation() {
        let cli = Cli::try_parse_from(["coyote", "hi"]).unwrap();

        reject_unsplit_sandbox(&cli).unwrap();
    }

    #[test]
    fn a_worker_run_flag_after_the_first_argument_is_refused() {
        for args in [
            &["coyote", "hi", "--worker-run=probe"][..],
            &["coyote", "-a", "r", "--worker-task", "t1"],
            &["coyote", "--headless", "hi", "--worker-run=launch"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();

            let err = reject_misplaced_worker_run(&cli).unwrap_err().to_string();

            assert!(
                err.contains("must be the first argument"),
                "{args:?}: {err}"
            );
        }
    }

    #[test]
    fn worker_run_words_inside_a_prompt_are_not_refused() {
        let cli = Cli::try_parse_from(["coyote", "mention --worker-run here"]).unwrap();

        reject_misplaced_worker_run(&cli).unwrap();
    }

    /// `mesh.stopped` fires as a spawned hook task, so an exit path that
    /// returns without draining can let the runtime shut down before the
    /// hook's child process starts.
    #[test]
    fn the_acp_server_exit_path_drains_pending_hooks_before_returning() {
        let main = include_str!("main.rs").replace("\r\n", "\n");
        let main = &main[..main.find("\n#[cfg(test)]\nmod tests").unwrap()];
        let start = main.find("\n    if cli.acp_server {\n").unwrap();
        let branch = &main[start..];
        let branch = &branch[..branch.find("\n    }\n").unwrap()];

        let served = branch
            .find("let result = acp::run_acp_server(")
            .unwrap_or_else(|| panic!("the ACP branch keeps the server's result:\n{branch}"));
        let drained = branch
            .find("hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;")
            .unwrap_or_else(|| panic!("the ACP branch drains pending hooks:\n{branch}"));
        let returned = branch
            .find("return result;")
            .unwrap_or_else(|| panic!("the ACP branch returns the server's result:\n{branch}"));
        assert!(served < drained && drained < returned, "{branch}");
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_without_a_signal_is_an_end_of_run() {
        let abort = create_abort_signal();

        let (result, cause) = run_until_signal(
            async { Ok("reply") },
            std::future::pending(),
            &abort,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(result.unwrap(), "reply");
        assert_eq!(cause, StopCause::EndOfRun);
        assert!(!abort.aborted());
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_aborts_the_work_and_keeps_its_error() {
        let abort = create_abort_signal();
        let work = async {
            wait_abort_signal(&abort).await;
            Err::<(), _>(anyhow!("the turn saw the abort"))
        };

        let (result, cause) =
            run_until_signal(work, async {}, &abort, Duration::from_secs(1)).await;

        assert_eq!(result.unwrap_err().to_string(), "the turn saw the abort");
        assert_eq!(cause, StopCause::Signal);
        assert!(abort.aborted_ctrlc());
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_gives_up_on_work_deaf_to_the_abort() {
        let abort = create_abort_signal();
        let started = tokio::time::Instant::now();

        let (result, cause) = run_until_signal(
            std::future::pending::<Result<()>>(),
            async {},
            &abort,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(result.unwrap_err().to_string(), "Aborted.");
        assert_eq!(cause, StopCause::Signal);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[cfg(unix)]
    const ONE_SHOT_AGENT: &str = "one-shot-agent";

    /// Runs a one-shot bracket whose mesh joins through a loopback relay and returns
    /// the run's result with every bus event published meanwhile, in firing order.
    #[cfg(unix)]
    async fn bracket_a_joined_run(
        cause: StopCause,
        result: Result<&'static str>,
    ) -> (Result<&'static str>, Vec<crate::events::Event>) {
        use crate::config::{AgentConfig, MeshConfig, Session};
        use crate::mesh::test_support::{loopback_relay, rnsd_config};

        let _guard = crate::testing::TestConfigDirGuard::new("main-end-one-shot");
        let _capture = crate::repl::mesh::capture::install();
        let (addr, relay, _) = loopback_relay().await;
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            mesh: MeshConfig {
                enabled: true,
                ..rnsd_config(addr.port())
            },
            function_calling_support: true,
            ..(*app.config).clone()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let mut session = Session::default();
        session.set_name("end-one-shot".to_string());
        ctx.session = Some(session);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: ONE_SHOT_AGENT.to_string(),
            ..AgentConfig::default()
        }));
        let bus = crate::events::RecordingSink::install();

        let (_, mesh) = begin_run(&mut ctx, true);
        assert!(mesh.is_some(), "the mesh starts for the session");
        ctx.app.mesh.await_join(Duration::from_secs(30)).await;
        let result = end_one_shot_run(&mut ctx, mesh, cause, result, &create_abort_signal()).await;

        relay.abort();
        (result, bus.drain())
    }

    /// Asserts the bracket's hook firing order: agent.started, mesh.started,
    /// mesh.stopped, agent.completed.
    #[cfg(unix)]
    fn assert_the_mesh_runs_inside_the_agent_bracket(events: &[crate::events::Event]) {
        use crate::events::Event;

        let top_level = format!("top-{ONE_SHOT_AGENT}-");
        let position = |wanted: &dyn Fn(&Event) -> bool| {
            events
                .iter()
                .position(wanted)
                .unwrap_or_else(|| panic!("every bracket event fires: {events:?}"))
        };
        let mesh_hook = |hook: hooks::HookEvent| move |event: &Event| matches!(event, Event::Hook { event, .. } if *event == hook);
        let order = [
            position(
                &|event| matches!(event, Event::AgentStarted { agent_id, .. } if agent_id.starts_with(&top_level)),
            ),
            position(&mesh_hook(hooks::HookEvent::MeshStarted)),
            position(&mesh_hook(hooks::HookEvent::MeshStopped)),
            position(
                &|event| matches!(event, Event::AgentFinished { agent_id, .. } if agent_id.starts_with(&top_level)),
            ),
        ];
        assert!(order.is_sorted(), "{order:?} in {events:?}");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn one_shot_run_brackets_the_mesh_inside_the_agent() {
        let (result, events) = bracket_a_joined_run(StopCause::EndOfRun, Ok("reply")).await;

        assert_eq!(result.unwrap(), "reply");
        assert_the_mesh_runs_inside_the_agent_bracket(&events);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn one_shot_run_after_a_signal_keeps_the_order_and_the_error() {
        let (result, events) =
            bracket_a_joined_run(StopCause::Signal, Err(anyhow!("the turn was aborted"))).await;

        assert_eq!(result.unwrap_err().to_string(), "the turn was aborted");
        assert_the_mesh_runs_inside_the_agent_bracket(&events);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn one_shot_run_that_finishes_after_a_signal_still_ends_aborted() {
        let (result, events) = bracket_a_joined_run(StopCause::Signal, Ok("reply")).await;

        assert_eq!(result.unwrap_err().to_string(), "Aborted.");
        assert_the_mesh_runs_inside_the_agent_bracket(&events);
    }

    #[tokio::test]
    async fn create_input_refuses_an_image_for_a_non_vision_model() {
        let dir = env::temp_dir().join(format!("coyote-create-input-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("shot.png");
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(&shot, png.into_inner()).unwrap();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.model = Model::from_config("openai", &[ModelData::new("blind")]).remove(0);

        let result = create_input(
            &ctx,
            Some("hi".into()),
            &[shot.to_string_lossy().into_owned()],
            create_abort_signal(),
        )
        .await;
        let _ = fs::remove_dir_all(&dir);

        let err = result.expect_err("the image must be refused");
        assert!(err.to_string().contains("does not accept images"), "{err}");
    }

    #[tokio::test]
    async fn create_input_strips_a_typed_image_slot() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);

        let input = create_input(&ctx, Some("a\u{FFFC}b".into()), &[], create_abort_signal())
            .await
            .unwrap();

        assert_eq!(input.text(), "ab");
    }

    const AUTH_MCP_CONFIG: &str = r#"{"mcpServers": {
  "docs": {"type": "http", "url": "https://docs.example/mcp"},
  "github": {"type": "http", "url": "https://github.example/mcp",
             "headers": {"Authorization": "Bearer {{AUTH_MCP_ABSENT}}"}}
}}"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn auth_mcp_server_spec_reports_missing_secrets_for_a_blocked_target() {
        let _config = crate::testing::TestConfigDirGuard::new("auth-mcp-blocked");
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        let store = crate::testing::TempLocalVault::new("auth-mcp-blocked");

        let err = auth_mcp_server_spec(AUTH_MCP_CONFIG, &store.vault, "github").unwrap_err();

        assert_eq!(
            err.to_string(),
            McpMissingSecrets::new("github", &["AUTH_MCP_ABSENT".to_string()]).to_string()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn auth_mcp_server_spec_ignores_another_blocked_server() {
        let _config = crate::testing::TestConfigDirGuard::new("auth-mcp-other");
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        let store = crate::testing::TempLocalVault::new("auth-mcp-other");

        let spec = auth_mcp_server_spec(AUTH_MCP_CONFIG, &store.vault, "docs").unwrap();
        assert_eq!(spec.url.as_deref(), Some("https://docs.example/mcp"));

        let err = auth_mcp_server_spec(AUTH_MCP_CONFIG, &store.vault, "ghost").unwrap_err();
        assert_eq!(err.to_string(), "MCP server 'ghost' not found in mcp.json");
    }

    fn write_mcp_token_expiring_in(server: &str, secs: i64) {
        fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
        let expires_at = chrono::Utc::now().timestamp() + secs;
        fs::write(
            paths::token_file(&format!("mcp_{server}")),
            format!(r#"{{"access_token":"tok-{server}","expires_at":{expires_at}}}"#),
        )
        .unwrap();
    }

    fn resolve_mcp_oauth_token_blocking(server: &str) -> Result<String> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(resolve_mcp_oauth_token(server))
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_returns_a_token_with_ample_time_left() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            write_mcp_token_expiring_in("print-ample", 3600);

            let token = resolve_mcp_oauth_token_blocking("print-ample").unwrap();

            assert_eq!(token, "tok-print-ample");
        });
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_serves_the_current_token_when_refresh_fails_outside_the_sbx_window() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            write_mcp_token_expiring_in("print-fallback", 400);

            let token = resolve_mcp_oauth_token_blocking("print-fallback").unwrap();

            assert_eq!(token, "tok-print-fallback");
        });
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_fails_when_refresh_fails_inside_the_sbx_window() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            write_mcp_token_expiring_in("print-expiring", 100);

            let err = resolve_mcp_oauth_token_blocking("print-expiring")
                .unwrap_err()
                .to_string();

            assert!(err.contains("coyote --auth-mcp print-expiring"), "{err}");
            assert!(!err.contains("tok-print-expiring"), "{err}");
        });
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_names_the_auth_command_when_no_token_is_stored() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            let err = resolve_mcp_oauth_token_blocking("print-missing")
                .unwrap_err()
                .to_string();

            assert!(err.contains("coyote --auth-mcp print-missing"), "{err}");
        });
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_refuses_inside_a_sandbox() {
        let _sandbox = crate::testing::EnvVarGuard::set(crate::sandbox::SANDBOX_ENV_FLAG, "1");
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            write_mcp_token_expiring_in("print-sandboxed", 3600);

            let err = resolve_mcp_oauth_token_blocking("print-sandboxed")
                .unwrap_err()
                .to_string();

            assert!(err.contains("host only"), "{err}");
            assert!(!err.contains("tok-print-sandboxed"), "{err}");
        });
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_rejects_a_server_name_that_could_leave_the_token_dir() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        crate::mcp::oauth::test_support::with_temp_cache(|| {
            write_mcp_token_expiring_in("dots..name", 3600);

            for server in ["../oauth/mcp_x", "a/b", "a\\b", "dots..name"] {
                let err = resolve_mcp_oauth_token_blocking(server)
                    .unwrap_err()
                    .to_string();

                assert!(err.contains("Invalid MCP server name"), "{err}");
                assert!(!err.contains("tok-dots..name"), "{err}");
            }
        });
    }

    #[test]
    #[serial]
    fn only_the_exec_stage_marks_the_process_as_a_worker_run() {
        use crate::worker_run::protocol::WorkerRunStage;
        let _marker = crate::testing::AtomicFlagGuard::set(&WORKER_RUN_EXEC, false);

        mark_worker_run_stage(WorkerRunStage::Exec);
        assert!(worker_run_exec());
        for stage in [WorkerRunStage::Launch, WorkerRunStage::Probe] {
            mark_worker_run_stage(stage);
            assert!(!worker_run_exec(), "{}", stage.as_str());
        }
    }
}
