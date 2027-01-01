mod commands;
mod completer;
pub mod json_output;

use crate::cli::commands::CommandGroup;
pub(crate) use crate::cli::commands::add_prompt_quoting_tip;
use crate::cli::completer::{
    ShellCompletion, agent_completer, bundle_completer, macro_completer, mcp_any_server_completer,
    mcp_server_completer, model_completer, oauth_client_completer, rag_completer, role_completer,
    run_group_completer, run_id_completer, secrets_completer, session_completer,
    unfinished_run_id_completer,
};
use crate::config::paths;
use crate::config::{AssetCategory, InstallFilter, MemoryScope, MigrateScope};
use anyhow::{Context, Result};
use clap::{ArgGroup, ValueHint};
use clap::{CommandFactory, Parser, crate_authors, crate_description, crate_version};
use clap_complete::ArgValueCompleter;
use is_terminal::IsTerminal;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, stdin};
use std::path::PathBuf;

/// The help heading of every runs flag. Submitting reads it to tell the run
/// flags apart from the rest of the invocation.
pub(crate) const RUNS_HELP_HEADING: &str = "Runs";

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportArg {
    Stdio,
    Http,
    Sse,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpScopeArg {
    #[default]
    User,
    Workspace,
}

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
#[command(
	name = "coyote",
	author = crate_authors!(),
	version = crate_version!(),
	about = crate_description!(),
	args_conflicts_with_subcommands = true,
	disable_help_subcommand = true,
	help_template = "\
{before-help}{name} {version}
{author-with-newline}
{about-with-newline}
{usage-heading} {usage}

{all-args}{after-help}
",
	group(
		ArgGroup::new("mcp-action")
			.args(["mcp_add", "mcp_remove", "mcp_list", "mcp_get"])
			.multiple(false)
	),
	group(
		ArgGroup::new("runs-action")
			.args([
				"run", "list_runs", "list_run_groups", "run_show", "run_log", "run_follow",
				"run_wait", "run_start", "run_pause", "run_kill", "run_rerun", "run_remove",
				"run_stash", "run_enqueue", "run_clean", "run_group_add", "run_group_remove",
				"install_daemon", "uninstall_daemon",
			])
			.multiple(false)
	),
	group(
		ArgGroup::new("run-group-action")
			.args([
				"run", "list_runs", "run_wait", "run_start", "run_pause", "run_kill", "run_clean",
				"run_parallel",
			])
			.multiple(true)
	),
	group(
		ArgGroup::new("run-parallel-target")
			.args(["run_group_add", "run_group"])
			.multiple(false)
	),
	group(
		ArgGroup::new("ui-mode")
			.args(["tui", "repl", "worker"])
			.multiple(false)
			.conflicts_with_all(["headless", "acp_server", "execute", "file", "macro_name"])
	),
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<CommandGroup>,
    /// The flat arguments a subcommand was translated to, without the program name.
    #[arg(skip)]
    pub(crate) desugared_args: Option<Vec<String>>,

    /// Input text
    #[arg(allow_hyphen_values = true)]
    text: Vec<String>,

    /// Select a LLM model
    #[arg(short, long, add = ArgValueCompleter::new(model_completer))]
    pub model: Option<String>,
    /// Set a temporary role (an ad-hoc system prompt) for this invocation
    #[arg(long)]
    pub temp_role: Option<String>,
    /// Select a role
    #[arg(short, long, add = ArgValueCompleter::new(role_completer))]
    pub role: Option<String>,
    /// Execute commands in natural language
    #[arg(short = 'e', long)]
    pub execute: bool,
    /// Output code only
    #[arg(short = 'c', long)]
    pub code: bool,
    /// Include files, directories, or URLs
    #[arg(short = 'f', long, value_name = "FILE|URL", value_hint = ValueHint::AnyPath)]
    pub file: Vec<String>,
    /// Turn off stream mode
    #[arg(short = 'S', long)]
    pub no_stream: bool,
    /// Render markdown as raw text with syntax highlighting only (skip the rich markdown renderer)
    #[arg(long)]
    pub raw_markdown: bool,
    /// Display the message without sending it
    #[arg(long)]
    pub dry_run: bool,
    /// Print the reply and the run's usage as a single JSON object on stdout (requires a prompt)
    #[arg(
        long,
        conflicts_with_all = [
            "execute", "code", "dry_run", "raw_markdown", "macro_name", "acp_server",
            "completions", "tail_logs", "generate_models", "update", "list_bundles", "install",
            "install_builtins", "update_bundle", "uninstall", "mcp_add", "mcp_remove", "mcp_list",
            "mcp_get", "sync_models", "list_models", "list_roles", "list_agents", "list_rags",
            "list_macros", "list_skills", "build_tools", "list_sessions", "init_memory",
            "init_instructions", "info", "authenticate", "auth_mcp", "add_secret", "get_secret",
            "update_secret", "delete_secret", "list_secrets", "rebuild_rag", "add_client",
        ]
    )]
    pub json: bool,
    #[arg(long, help = no_workspace_mcp_help())]
    pub no_workspace_mcp: bool,
    #[arg(long, help = no_workspace_macros_help())]
    pub no_workspace_macros: bool,
    /// Disable memory for this invocation
    #[arg(long)]
    pub no_memory: bool,
    /// Disable loading workspace instructions (COYOTE.md/AGENTS.md/CLAUDE.md/etc.) for this invocation
    #[arg(long)]
    pub no_workspace_instructions: bool,
    /// Override the workspace instructions file chain for this invocation (repeatable, priority order)
    #[arg(long, value_name = "NAME")]
    pub workspace_instructions_file: Vec<String>,
    /// Skip permission prompts by setting AUTO_CONFIRM for all tools (dangerous!)
    #[arg(long)]
    pub dangerously_skip_permissions: bool,

    /// Start or join a session
    #[arg(short = 's', long, help_heading = "Session & Memory", add = ArgValueCompleter::new(session_completer))]
    pub session: Option<Option<String>>,
    /// Ensure the session is empty
    #[arg(long, help_heading = "Session & Memory")]
    pub empty_session: bool,
    /// Ensure the new conversation is saved to the session
    #[arg(long, help_heading = "Session & Memory")]
    pub save_session: bool,
    /// Bootstrap a memory marker so coyote begins loading memory next run
    #[arg(
        long,
        value_name = "SCOPE",
        value_enum,
        help_heading = "Session & Memory"
    )]
    pub init_memory: Option<MemoryScope>,
    /// Report what migrating the memory store to front-matter descriptions
    /// would change; add --apply to back it up and rewrite it
    #[arg(
        long,
        value_name = "SCOPE",
        value_enum,
        help_heading = "Session & Memory",
        conflicts_with_all = [
            "agent", "session", "role", "temp_role", "model", "empty_session", "save_session",
            "init_memory", "text", "file", "execute", "code", "dry_run",
            "completions", "tail_logs", "generate_models", "update", "list_bundles", "headless",
            "info", "list_models", "list_roles", "list_sessions", "list_agents", "list_rags",
            "list_macros", "list_skills", "list_secrets", "list_run_groups", "sync_models", "install",
            "install_builtins", "update_bundle", "uninstall", "mcp_add", "mcp_remove", "mcp_list",
            "mcp_get", "rag", "rebuild_rag", "macro_name", "skill", "build_tools",
            "init_instructions", "acp_server",
            "no_memory", "no_stream", "raw_markdown", "no_workspace_mcp", "no_workspace_macros",
            "no_workspace_instructions", "workspace_instructions_file",
            "dangerously_skip_permissions", "agent_variable", "git_host", "filter",
            "install_force", "yes", "force", "transport", "url", "scope", "env", "header", "cwd",
            "client_id", "client_secret", "callback_port", "redirect_host", "mcp_force",
            "disable_log_colors", "mcp_command", "tui", "repl", "worker", "no_mesh", "json",
            "add_client", "runs_daemon", "runs_exec", "runs_child_of",
            "run", "run_group", "run_label", "run_after", "run_delay", "run_stashed",
            "run_immediate", "run_env", "run_cwd", "run_priority", "list_runs", "run_all",
            "run_show", "run_log", "run_lines", "run_follow", "run_wait", "run_start",
            "run_pause", "run_kill", "run_rerun", "run_remove", "run_stash", "run_enqueue",
            "run_clean", "run_group_add", "run_group_remove", "run_parallel", "install_daemon",
            "uninstall_daemon",
        ]
    )]
    pub memory_migrate: Option<MigrateScope>,
    /// With --memory-migrate, back up each memory dir and write the changes
    #[arg(
        long,
        requires = "memory_migrate",
        conflicts_with = "dry_run",
        help_heading = "Session & Memory"
    )]
    pub apply: bool,
    /// Scaffold a COYOTE.md workspace instructions file in the current directory
    #[arg(long, help_heading = "Session & Memory")]
    pub init_instructions: bool,
    /// Pre-load an existing skill into the session (repeatable). If a single
    /// `--skill <NAME>` is given and the skill doesn't exist, opens $EDITOR
    /// with a scaffold to create it.
    #[arg(long, value_name = "NAME", help_heading = "Session & Memory")]
    pub skill: Vec<String>,

    /// Start an agent
    #[arg(short = 'a', long, help_heading = "Agents, RAG & Macros", add = ArgValueCompleter::new(agent_completer))]
    pub agent: Option<String>,
    /// Set agent variables
    #[arg(long, value_names = ["NAME", "VALUE"], num_args = 2, help_heading = "Agents, RAG & Macros")]
    pub agent_variable: Vec<String>,
    /// Start a RAG
    #[arg(long, help_heading = "Agents, RAG & Macros", add = ArgValueCompleter::new(rag_completer))]
    pub rag: Option<String>,
    /// Rebuild the RAG to sync document changes
    #[arg(long, help_heading = "Agents, RAG & Macros")]
    pub rebuild_rag: bool,
    /// Execute a macro
    #[arg(long = "macro", value_name = "MACRO", help_heading = "Agents, RAG & Macros", add = ArgValueCompleter::new(macro_completer))]
    pub macro_name: Option<String>,

    /// List all available chat models
    #[arg(long, help_heading = "List & Discovery")]
    pub list_models: bool,
    /// List all roles
    #[arg(long, help_heading = "List & Discovery")]
    pub list_roles: bool,
    /// List all sessions
    #[arg(long, help_heading = "List & Discovery")]
    pub list_sessions: bool,
    /// List all agents
    #[arg(long, help_heading = "List & Discovery")]
    pub list_agents: bool,
    /// List all RAGs
    #[arg(long, help_heading = "List & Discovery")]
    pub list_rags: bool,
    /// List all macros
    #[arg(long, help_heading = "List & Discovery")]
    pub list_macros: bool,
    /// List all installed skills
    #[arg(long, help_heading = "List & Discovery")]
    pub list_skills: bool,
    /// List installed bundles and their drift status
    #[arg(long, help_heading = "List & Discovery")]
    pub list_bundles: bool,

    /// List the runs by group; --run-group filters, --run-all includes old finished runs
    #[arg(long, help_heading = RUNS_HELP_HEADING)]
    pub list_runs: bool,
    /// List the run groups with their limits and run counts
    #[arg(long, help_heading = RUNS_HELP_HEADING)]
    pub list_run_groups: bool,
    /// Queue this invocation as a run instead of executing it
    #[arg(
        long,
        conflicts_with_all = ["headless", "acp_server", "tui", "repl", "worker"],
        help_heading = RUNS_HELP_HEADING
    )]
    pub run: bool,
    /// Group to submit to, or to list or act on (default: default)
    #[arg(
        long,
        value_name = "NAME",
        requires = "run-group-action",
        help_heading = RUNS_HELP_HEADING,
        add = ArgValueCompleter::new(run_group_completer)
    )]
    pub run_group: Option<String>,
    /// Free-text label for the run
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        requires = "run",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_label: Option<String>,
    /// Start the run only after these runs succeed
    #[arg(
        long,
        value_name = "ID[,ID...]",
        value_delimiter = ',',
        requires = "run",
        help_heading = RUNS_HELP_HEADING,
        add = ArgValueCompleter::new(run_id_completer)
    )]
    pub run_after: Vec<u64>,
    /// Hold the run until then: 10m, 2h, 22:00 or 2026-12-15T09:00
    #[arg(
        long,
        value_name = "DURATION|TIME",
        requires = "run",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_delay: Option<String>,
    /// Submit the run held; it starts only after --run-enqueue
    #[arg(long, requires = "run", help_heading = RUNS_HELP_HEADING)]
    pub run_stashed: bool,
    /// Start the run now, past its group's parallel limit
    #[arg(
        long,
        requires = "run",
        conflicts_with = "run_stashed",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_immediate: bool,
    /// Extra env for the run (repeatable); VALUE may be cmd:<shell> or vault:<NAME>, resolved when the run starts
    #[arg(
        long,
        value_name = "KEY=VALUE",
        requires = "run",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_env: Vec<String>,
    /// Working directory of the run (default: the current directory)
    #[arg(
        long,
        value_name = "DIR",
        value_hint = ValueHint::DirPath,
        requires = "run",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_cwd: Option<PathBuf>,
    /// Higher starts first within the group (default 0)
    #[arg(
        long,
        value_name = "N",
        allow_negative_numbers = true,
        requires = "run",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_priority: Option<i32>,
    /// With --list-runs, include every finished run
    #[arg(long, requires = "list_runs", help_heading = RUNS_HELP_HEADING)]
    pub run_all: bool,
    /// Show everything about one run
    #[arg(long, value_name = "ID", help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_id_completer))]
    pub run_show: Option<u64>,
    /// Print a run's log
    #[arg(long, value_name = "ID", help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_id_completer))]
    pub run_log: Option<u64>,
    /// With --run-log, print only the last N lines
    #[arg(
        long,
        value_name = "N",
        requires = "run_log",
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_lines: Option<usize>,
    /// Stream a run's log until it ends; Ctrl+C detaches and never kills
    #[arg(long, value_name = "ID", help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_id_completer))]
    pub run_follow: Option<u64>,
    /// Wait until these runs, or the whole --run-group, finish; exit 1 if any did not succeed
    #[arg(long, value_name = "ID", num_args = 0.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_wait: Option<Vec<u64>>,
    /// Resume paused runs and start queued ones; with --run-group, resume the group
    #[arg(long, value_name = "ID", num_args = 0.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_start: Option<Vec<u64>>,
    /// Freeze runs; with --run-group, stop the group starting new runs
    #[arg(long, value_name = "ID", num_args = 0.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_pause: Option<Vec<u64>>,
    /// Stop runs, or every run of --run-group, with SIGTERM and then SIGKILL after a grace period
    #[arg(long, value_name = "ID", num_args = 0.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_kill: Option<Vec<u64>>,
    /// Queue a fresh copy of each run
    #[arg(long, value_name = "ID", num_args = 1.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_id_completer))]
    pub run_rerun: Vec<u64>,
    /// Delete runs that are not running, with their logs
    #[arg(long, value_name = "ID", num_args = 1.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_id_completer))]
    pub run_remove: Vec<u64>,
    /// Hold queued runs
    #[arg(long, value_name = "ID", num_args = 1.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_stash: Vec<u64>,
    /// Release held or delayed runs
    #[arg(long, value_name = "ID", num_args = 1.., value_delimiter = ',', help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(unfinished_run_id_completer))]
    pub run_enqueue: Vec<u64>,
    /// Remove finished runs, of --run-group only when given
    #[arg(long, help_heading = RUNS_HELP_HEADING)]
    pub run_clean: bool,
    /// Create a run group (--run-parallel sets its limit, default 1)
    #[arg(long, value_name = "NAME", help_heading = RUNS_HELP_HEADING)]
    pub run_group_add: Option<String>,
    /// Delete an empty run group
    #[arg(long, value_name = "NAME", help_heading = RUNS_HELP_HEADING, add = ArgValueCompleter::new(run_group_completer))]
    pub run_group_remove: Option<String>,
    /// How many runs of --run-group start at once
    #[arg(
        long,
        value_name = "N",
        requires = "run-parallel-target",
        conflicts_with_all = [
            "run", "list_runs", "list_run_groups", "run_show", "run_log", "run_follow",
            "run_wait", "run_start", "run_pause", "run_kill", "run_rerun", "run_remove",
            "run_stash", "run_enqueue", "run_clean", "run_group_remove", "install_daemon",
            "uninstall_daemon",
        ],
        help_heading = RUNS_HELP_HEADING
    )]
    pub run_parallel: Option<usize>,
    /// Start the runs daemon at login, so queued and scheduled runs resume after a reboot
    #[arg(long, help_heading = RUNS_HELP_HEADING)]
    pub install_daemon: bool,
    /// Stop starting the runs daemon at login; a daemon with active runs keeps serving
    #[arg(long, help_heading = RUNS_HELP_HEADING)]
    pub uninstall_daemon: bool,

    /// Install assets from a remote git repository (a URL or <owner>/<repo> shorthand, optionally suffixed with #<ref>), or update an already-installed bundle by name
    #[arg(
        long,
        value_name = "GIT_URL|OWNER/REPO|NAME",
        conflicts_with_all = ["install_builtins", "update_bundle", "uninstall"],
        help_heading = "Installation & Updates"
    )]
    pub install: Option<String>,
    /// Git host used to expand <owner>/<repo> shorthand values passed to --install (also forces the value to be treated as a source when it matches an installed bundle name)
    #[arg(
        long,
        value_name = "HOST",
        requires = "install",
        conflicts_with_all = ["install_builtins", "update_bundle", "uninstall"],
        help_heading = "Installation & Updates"
    )]
    pub git_host: Option<String>,
    /// Reinstall bundled assets for a category (asks before overwriting your local changes unless --yes)
    #[arg(
        long,
        value_name = "CATEGORY",
        value_enum,
        group = "yes_scope",
        conflicts_with_all = ["update_bundle", "uninstall"],
        help_heading = "Installation & Updates"
    )]
    pub install_builtins: Option<AssetCategory>,
    /// Restrict a remote install to a single asset category
    #[arg(
        long,
        value_name = "CATEGORY",
        value_enum,
        requires = "install",
        conflicts_with_all = ["install_builtins", "update_bundle", "uninstall"],
        help_heading = "Installation & Updates"
    )]
    pub filter: Option<InstallFilter>,
    /// Overwrite all conflicts without prompting (remote installs only)
    #[arg(
        long,
        requires = "install",
        conflicts_with_all = ["install_builtins", "update_bundle", "uninstall"],
        help_heading = "Installation & Updates"
    )]
    pub install_force: bool,
    /// Update an installed bundle from its recorded source (NAME may be suffixed with #<ref> to move a pin)
    #[arg(
        long,
        value_name = "NAME",
        group = "yes_scope",
        conflicts_with_all = ["uninstall"],
        add = ArgValueCompleter::new(bundle_completer),
        help_heading = "Installation & Updates"
    )]
    pub update_bundle: Option<String>,
    /// Uninstall a bundle: delete its owned files and remove its mcp.json entries
    #[arg(
        long,
        value_name = "NAME",
        group = "yes_scope",
        help_heading = "Installation & Updates"
    )]
    pub uninstall: Option<String>,
    /// Proceed without questions: --uninstall/--update-bundle keep locally modified items, --install-builtins keeps edited hooks but reinstalls the other bundled categories
    #[arg(
        long,
        requires = "yes_scope",
        conflicts_with = "install",
        help_heading = "Installation & Updates"
    )]
    pub yes: bool,
    /// Sync models updates
    #[arg(long, help_heading = "Installation & Updates")]
    pub sync_models: bool,
    /// Regenerate the models catalog file from live API data
    #[arg(
        long,
        hide = true,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "models.yaml"
    )]
    pub generate_models: Option<PathBuf>,
    /// Serve the runs queue; main handles it before parsing, as the first argument only
    #[arg(long, hide = true)]
    pub runs_daemon: bool,
    /// Run one queued run as the wrapper of its child; main handles it before parsing, as the first argument only
    #[arg(long, hide = true)]
    pub runs_exec: bool,
    /// Marks the process as the child of the queued run with this id
    #[arg(long, hide = true, value_name = "ID")]
    pub runs_child_of: Option<u64>,
    /// Update Coyote to the latest release, or to a specific version
    #[arg(long, value_name = "VERSION", help_heading = "Installation & Updates")]
    pub update: Option<Option<String>>,
    /// With --update, update even if Coyote was installed via a package manager
    #[arg(long, requires = "update", help_heading = "Installation & Updates")]
    pub force: bool,
    /// Add a model provider client to config.yaml interactively (`.client add` in the REPL does the same); a config.yaml that fails to load must be fixed first
    #[arg(long, exclusive = true, help_heading = "Configuration")]
    pub add_client: bool,

    /// Add a secret to the Coyote vault
    #[arg(
        long,
        value_name = "SECRET_NAME",
        exclusive = true,
        help_heading = "Vault & Secrets"
    )]
    pub add_secret: Option<String>,
    /// Decrypt a secret from the Coyote vault and print the plaintext
    #[arg(long, value_name = "SECRET_NAME", exclusive = true, help_heading = "Vault & Secrets", add = ArgValueCompleter::new(secrets_completer))]
    pub get_secret: Option<String>,
    /// Update an existing secret in the Coyote vault
    #[arg(long, value_name = "SECRET_NAME", exclusive = true, help_heading = "Vault & Secrets", add = ArgValueCompleter::new(secrets_completer))]
    pub update_secret: Option<String>,
    /// Delete a secret from the Coyote vault
    #[arg(long, value_name = "SECRET_NAME", exclusive = true, help_heading = "Vault & Secrets", add = ArgValueCompleter::new(secrets_completer))]
    pub delete_secret: Option<String>,
    /// List all secrets stored in the Coyote vault
    #[arg(long, exclusive = true, help_heading = "Vault & Secrets")]
    pub list_secrets: bool,
    /// Print a stored MCP OAuth access token, refreshing it first if needed
    #[arg(long, hide = true, exclusive = true, value_name = "SERVER_NAME")]
    pub mcp_oauth_token: Option<String>,

    /// Authenticate with an LLM provider using OAuth (e.g., --authenticate client_name)
    #[arg(
        long,
        exclusive = true,
        value_name = "CLIENT_NAME",
        help_heading = "Authentication",
        add = ArgValueCompleter::new(oauth_client_completer)
    )]
    pub authenticate: Option<Option<String>>,
    /// Authenticate with an OAuth-protected remote MCP server (e.g., --auth-mcp server_name)
    #[arg(long, exclusive = true, value_name = "SERVER_NAME", help_heading = "Authentication", add = ArgValueCompleter::new(mcp_server_completer))]
    pub auth_mcp: Option<String>,

    /// Add an MCP server. Use `-- <cmd> [args...]` for stdio, or `--url <URL>` for http/sse.
    #[arg(long, value_name = "NAME", help_heading = "MCP Servers")]
    pub mcp_add: Option<String>,
    /// Remove an MCP server by name
    #[arg(long, value_name = "NAME", help_heading = "MCP Servers", add = ArgValueCompleter::new(mcp_any_server_completer))]
    pub mcp_remove: Option<String>,
    /// List all configured MCP servers (user + workspace scopes)
    #[arg(long, help_heading = "MCP Servers")]
    pub mcp_list: bool,
    /// Show the JSON config for one MCP server
    #[arg(long, value_name = "NAME", help_heading = "MCP Servers", add = ArgValueCompleter::new(mcp_any_server_completer))]
    pub mcp_get: Option<String>,
    /// Transport for --mcp-add: stdio (default when `--` present), http, or sse
    #[arg(
        long,
        value_enum,
        value_name = "TRANSPORT",
        help_heading = "MCP Servers"
    )]
    pub transport: Option<McpTransportArg>,
    /// URL for http/sse MCP server (used with --mcp-add)
    #[arg(long, value_name = "URL", help_heading = "MCP Servers")]
    pub url: Option<String>,
    #[arg(
        long,
        value_enum,
        value_name = "SCOPE",
        help_heading = "MCP Servers",
        help = mcp_scope_help()
    )]
    pub scope: Option<McpScopeArg>,
    /// Environment variable for stdio MCP server (repeatable): --env KEY=VALUE
    #[arg(long, value_name = "KEY=VALUE", help_heading = "MCP Servers")]
    pub env: Vec<String>,
    /// HTTP header for http/sse MCP server (repeatable): --header "Name: Value"
    #[arg(long, value_name = "HEADER", help_heading = "MCP Servers")]
    pub header: Vec<String>,
    /// Working directory for stdio MCP server
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath, help_heading = "MCP Servers")]
    pub cwd: Option<String>,
    /// OAuth client ID for http/sse MCP server
    #[arg(long, value_name = "ID", help_heading = "MCP Servers")]
    pub client_id: Option<String>,
    /// OAuth client secret for http/sse MCP server (use {{NAME}} to reference a vault secret)
    #[arg(long, value_name = "SECRET", help_heading = "MCP Servers")]
    pub client_secret: Option<String>,
    /// OAuth callback port for http/sse MCP server
    #[arg(long, value_name = "PORT", help_heading = "MCP Servers")]
    pub callback_port: Option<u16>,
    /// OAuth redirect host for http/sse MCP server
    #[arg(long, value_name = "HOST", help_heading = "MCP Servers")]
    pub redirect_host: Option<String>,
    /// Overwrite an existing MCP server (with --mcp-add) or skip confirmation (with --mcp-remove)
    #[arg(long, help_heading = "MCP Servers")]
    pub mcp_force: bool,

    /// Launch Coyote inside a Docker sandbox (via `sbx`), forwarding every other argument to it
    #[arg(long, help_heading = "Sandbox")]
    pub sandbox: bool,
    /// Name of the sandbox to create or re-attach; defaults to the current directory basename
    #[arg(
        long,
        value_name = "NAME",
        requires = "sandbox",
        help_heading = "Sandbox"
    )]
    pub sandbox_name: Option<String>,
    /// Start the sandbox with a clean slate. No copied config or tokens; LLM credentials injected via sbx proxy
    #[arg(long, requires = "sandbox", help_heading = "Sandbox")]
    pub fresh: bool,
    /// Declare that no human is present. All user-interaction tools return structured JSON instead of
    /// prompting. Implies --dangerously-skip-permissions. Incompatible with REPL mode (requires a prompt).
    #[arg(long, help_heading = "Sandbox")]
    pub headless: bool,
    /// Run as an ACP agent server over stdio (JSON-RPC 2.0). Every stdout byte must be valid JSON-RPC.
    /// Implies --headless. Single session per process.
    #[arg(long, help_heading = "Sandbox")]
    pub acp_server: bool,
    /// Display information
    #[arg(long, help_heading = "Diagnostics & Tools")]
    pub info: bool,
    /// Build all configured Bash tool scripts
    #[arg(long, help_heading = "Diagnostics & Tools")]
    pub build_tools: bool,
    /// Tail logs
    #[arg(long, help_heading = "Diagnostics & Tools")]
    pub tail_logs: bool,
    /// Disable colored log output
    #[arg(long, requires = "tail_logs", help_heading = "Diagnostics & Tools")]
    pub disable_log_colors: bool,

    /// Generate static shell completion scripts
    #[arg(long, value_name = "SHELL", value_enum, help_heading = "Shell")]
    pub completions: Option<ShellCompletion>,
    /// Start the full-screen UI for this interactive run (the default when stdin and stdout are terminals and `ui` is unset)
    #[arg(long, help_heading = "Shell")]
    pub tui: bool,
    /// Start the plain line-editor REPL instead of the full-screen UI for this interactive run
    #[arg(long, help_heading = "Shell")]
    pub repl: bool,
    /// Run a headless mesh node with no REPL, UI or envoy until SIGTERM or Ctrl-C; peer messages wait in its inbox. Example: `coyote --worker`
    #[arg(
        long,
        conflicts_with_all = [
            "text", "json", "agent", "role", "session", "dry_run", "dangerously_skip_permissions",
            "model", "temp_role", "execute", "code", "file", "no_stream", "raw_markdown",
            "no_memory", "no_workspace_instructions", "workspace_instructions_file",
            "empty_session", "save_session", "init_memory", "apply", "init_instructions", "skill",
            "agent_variable", "rag", "rebuild_rag", "macro_name", "list_models", "list_roles",
            "list_sessions", "list_agents", "list_rags", "list_macros", "list_skills",
            "list_bundles", "list_runs", "list_run_groups", "run_group", "run_label", "run_after",
            "run_delay", "run_stashed", "run_immediate", "run_env", "run_cwd", "run_priority",
            "run_all", "run_show", "run_log", "run_lines", "run_follow", "run_wait", "run_start",
            "run_pause", "run_kill", "run_rerun", "run_remove", "run_stash", "run_enqueue",
            "run_clean", "run_group_add", "run_group_remove", "run_parallel", "install_daemon",
            "uninstall_daemon", "install", "git_host", "install_builtins", "filter",
            "install_force", "update_bundle", "uninstall", "yes", "sync_models",
            "generate_models", "runs_daemon", "runs_exec", "runs_child_of", "update", "force",
            "mcp_add", "mcp_remove", "mcp_list", "mcp_get", "transport", "url", "scope", "env",
            "header", "cwd", "client_id", "client_secret", "callback_port", "redirect_host",
            "mcp_force", "sandbox", "sandbox_name", "fresh", "headless", "acp_server", "info",
            "build_tools", "tail_logs", "disable_log_colors", "completions", "mcp_command",
            "no_mesh",
        ],
        help_heading = "Mesh"
    )]
    pub worker: bool,
    /// Do not start the mesh node automatically for this run; `.mesh on` still joins
    #[arg(long, help_heading = "Shell")]
    pub no_mesh: bool,

    /// Stdio command for --mcp-add: everything after `--` is passed to the server verbatim
    #[arg(
        last = true,
        allow_hyphen_values = true,
        value_name = "CMD",
        help_heading = "MCP Servers"
    )]
    pub mcp_command: Vec<String>,
}

fn no_workspace_mcp_help() -> String {
    let dir = paths::workspace_config_dir_name();
    format!(
        "Disable loading workspace MCP servers from {dir}/mcp.json, {dir}/.mcp.json, or .mcp.json"
    )
}

fn no_workspace_macros_help() -> String {
    format!(
        "Disable loading workspace macros from {}/macros",
        paths::workspace_config_dir_name()
    )
}

fn mcp_scope_help() -> String {
    format!(
        "Scope for MCP config: user (~/.config/coyote/mcp.json) or workspace ({}/mcp.json). Default: user",
        paths::workspace_config_dir_name()
    )
}

/// The REPL's `.mcp add` line, without the stdio command after `--`. Its
/// flags are the `--mcp-add` flags of the same names, except `--force`
/// for `--mcp-force`.
#[derive(Parser, Debug)]
#[command(
    name = ".mcp add",
    no_binary_name = true,
    disable_help_flag = true,
    override_usage = ".mcp add <name> [--transport <stdio|http|sse>] [--url <url>] \
                      [--scope <user|workspace>] [--env <KEY=VALUE>]... [--header <'Name: Value'>]... \
                      [--cwd <path>] [--client-id <id>] [--client-secret <secret>] \
                      [--callback-port <port>] [--redirect-host <host>] [--force] \
                      [-- <cmd> [args]...]"
)]
pub struct McpAddLine {
    pub name: String,
    #[arg(long, value_enum)]
    pub transport: Option<McpTransportArg>,
    #[arg(long)]
    pub url: Option<String>,
    #[arg(long, value_enum)]
    pub scope: Option<McpScopeArg>,
    #[arg(long)]
    pub env: Vec<String>,
    #[arg(long)]
    pub header: Vec<String>,
    #[arg(long)]
    pub cwd: Option<String>,
    #[arg(long)]
    pub client_id: Option<String>,
    #[arg(long)]
    pub client_secret: Option<String>,
    #[arg(long)]
    pub callback_port: Option<u16>,
    #[arg(long)]
    pub redirect_host: Option<String>,
    #[arg(long)]
    pub force: bool,
}

impl McpAddLine {
    pub fn usage() -> String {
        Self::command().render_usage().to_string()
    }

    /// Parses the words before `--`; an error is clap's one-line reason.
    pub fn parse_words(words: &[String]) -> Result<Self, String> {
        Self::try_parse_from(words).map_err(|err| {
            if err.kind() == clap::error::ErrorKind::MissingRequiredArgument {
                return "missing server name".to_string();
            }
            let rendered = err.to_string();
            let reason = rendered.lines().next().unwrap_or_default();
            reason.trim_start_matches("error: ").to_string()
        })
    }
}

impl Cli {
    pub fn skills(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(self.skill.len());
        for name in &self.skill {
            if seen.insert(name.clone()) {
                out.push(name.clone());
            }
        }

        out
    }

    /// The prompt as typed, without anything read from stdin.
    pub(crate) fn prompt_args(&self) -> &[String] {
        &self.text
    }

    /// `desugar_command_as` for callers with no command line of their own,
    /// such as the REPL: help and errors name the binary `coyote`.
    pub(crate) fn desugar_command(self) -> Result<Cli, clap::Error> {
        self.desugar_command_as(OsStr::new("coyote"))
    }

    /// Re-parses a subcommand as the flat flags it stands for, so every flag
    /// rule and handler applies to it unchanged. `program` is the argv[0] of
    /// the first parse: clap names the binary after it in help and errors.
    pub(crate) fn desugar_command_as(self, program: &OsStr) -> Result<Cli, clap::Error> {
        let Some(command) = &self.command else {
            commands::refuse_queued_worker_run(&self, program)?;
            return Ok(self);
        };
        let flat_args = command.flat_args();
        let mut cli = Cli::try_parse_from(
            std::iter::once(program.to_os_string()).chain(flat_args.iter().map(OsString::from)),
        )?;
        if matches!(command, CommandGroup::Runs(_)) {
            commands::refuse_queued_sandbox(&cli, program)?;
            commands::refuse_queued_worker_run(&cli, program)?;
        }
        cli.desugared_args = Some(flat_args);

        Ok(cli)
    }

    pub fn text(&self) -> Result<Option<String>> {
        let mut stdin_text = String::new();
        if !stdin().is_terminal() {
            let _ = stdin()
                .read_to_string(&mut stdin_text)
                .context("Invalid stdin pipe")?;
        };
        match self.text.is_empty() {
            true => {
                if stdin_text.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(stdin_text))
                }
            }
            false => {
                if self.macro_name.is_some() {
                    let text = self
                        .text
                        .iter()
                        .map(|v| shell_words::quote(v))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if stdin_text.is_empty() {
                        Ok(Some(text))
                    } else {
                        Ok(Some(format!("{text} -- {stdin_text}")))
                    }
                } else {
                    let text = self.text.join(" ");
                    if stdin_text.is_empty() {
                        Ok(Some(text))
                    } else {
                        Ok(Some(format!("{text}\n{stdin_text}")))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    fn parse(args: &[&str]) -> Cli {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap()
    }

    fn desugar(args: &[&str]) -> Cli {
        parse(args).desugar_command().unwrap()
    }

    #[test]
    fn the_command_definition_passes_clap_debug_asserts() {
        Cli::command().debug_assert();
    }

    #[test]
    fn help_as_the_first_word_is_a_prompt() {
        let cli = parse(&["help", "me", "out"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.prompt_args(), ["help", "me", "out"]);

        let help = Cli::command().render_help().to_string();
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with("help ")),
            "{help}"
        );
    }

    #[test]
    fn a_command_word_after_another_argument_or_inside_one_token_is_a_prompt() {
        let words = parse(&["hello", "world"]);
        assert_eq!(words.prompt_args(), ["hello", "world"]);

        let after_flag = parse(&["-m", "x", "vault", "is", "cool"]);
        assert!(after_flag.command.is_none());
        assert_eq!(after_flag.prompt_args(), ["vault", "is", "cool"]);

        let quoted = parse(&["vault is cool"]);
        assert!(quoted.command.is_none());
        assert_eq!(quoted.prompt_args(), ["vault is cool"]);
    }

    #[test]
    fn without_a_subcommand_desugaring_changes_nothing() {
        let cli = desugar(&["-m", "x", "hello"]);
        assert_eq!(cli.model.as_deref(), Some("x"));
        assert_eq!(cli.prompt_args(), ["hello"]);
        assert!(cli.desugared_args.is_none());
    }

    #[test]
    fn a_secret_name_starting_with_a_dash_survives_desugaring() {
        let desugared = desugar(&["vault", "get", "--", "-x"]);
        assert_eq!(desugared.get_secret.as_deref(), Some("-x"));
    }

    #[test]
    fn parse_no_args_defaults() {
        let cli = parse(&[]);
        assert!(cli.model.is_none());
        assert!(cli.role.is_none());
        assert!(cli.session.is_none());
        assert!(cli.agent.is_none());
        assert!(!cli.execute);
        assert!(!cli.code);
        assert!(!cli.no_stream);
        assert!(!cli.dry_run);
        assert!(!cli.info);
        assert!(!cli.build_tools);
        assert!(cli.file.is_empty());
        assert!(cli.text.is_empty());
    }

    #[test]
    fn parse_model_flag() {
        let cli = parse(&["--model", "gpt-4o"]);
        assert_eq!(cli.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn parse_model_short_flag() {
        let cli = parse(&["-m", "gpt-4o"]);
        assert_eq!(cli.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn parse_role_flag() {
        let cli = parse(&["--role", "coder"]);
        assert_eq!(cli.role, Some("coder".to_string()));
    }

    #[test]
    fn parse_session_with_name() {
        let cli = parse(&["--session", "my-session"]);
        assert_eq!(cli.session, Some(Some("my-session".to_string())));
    }

    #[test]
    fn parse_agent_flag() {
        let cli = parse(&["--agent", "sisyphus"]);
        assert_eq!(cli.agent, Some("sisyphus".to_string()));
    }

    #[test]
    fn parse_agent_short_flag() {
        let cli = parse(&["-a", "sisyphus"]);
        assert_eq!(cli.agent, Some("sisyphus".to_string()));
    }

    #[test]
    fn parse_execute_flag() {
        let cli = parse(&["-e", "list files"]);
        assert!(cli.execute);
    }

    #[test]
    fn parse_code_flag() {
        let cli = parse(&["-c", "hello world"]);
        assert!(cli.code);
    }

    #[test]
    fn parse_no_stream_flag() {
        let cli = parse(&["-S", "test"]);
        assert!(cli.no_stream);
    }

    #[test]
    fn parse_dry_run_flag() {
        let cli = parse(&["--dry-run", "test"]);
        assert!(cli.dry_run);
    }

    #[test]
    fn parse_info_flag() {
        let cli = parse(&["--info"]);
        assert!(cli.info);
    }

    #[test]
    fn parse_list_flags() {
        assert!(parse(&["--list-models"]).list_models);
        assert!(parse(&["--list-roles"]).list_roles);
        assert!(parse(&["--list-sessions"]).list_sessions);
        assert!(parse(&["--list-agents"]).list_agents);
        assert!(parse(&["--list-rags"]).list_rags);
        assert!(parse(&["--list-macros"]).list_macros);
        assert!(parse(&["--list-skills"]).list_skills);
        assert!(parse(&["--list-bundles"]).list_bundles);
        assert!(parse(&["--list-run-groups"]).list_run_groups);
    }

    #[test]
    fn list_run_groups_takes_json() {
        let cli = parse(&["--list-run-groups", "--json"]);
        assert!(cli.list_run_groups);
        assert!(cli.json);
    }

    #[test]
    fn parse_skill_flag_takes_name() {
        assert_eq!(parse(&["--skill", "git-master"]).skill, vec!["git-master"]);
        assert!(parse(&[]).skill.is_empty());
    }

    #[test]
    fn parse_update_bundle_flag_takes_name() {
        assert_eq!(
            parse(&["--update-bundle", "foo"]).update_bundle.as_deref(),
            Some("foo")
        );
    }

    #[test]
    fn parse_uninstall_flag_takes_name() {
        assert_eq!(
            parse(&["--uninstall", "foo"]).uninstall.as_deref(),
            Some("foo")
        );
        assert!(!parse(&["--uninstall", "foo"]).yes);
    }

    #[test]
    fn parse_yes_flag_requires_uninstall_update_bundle_or_install_builtins() {
        assert!(parse(&["--uninstall", "foo", "--yes"]).yes);
        assert!(parse(&["--update-bundle", "foo", "--yes"]).yes);
        assert!(parse(&["--install-builtins", "macros", "--yes"]).yes);
        assert!(Cli::try_parse_from(["coyote", "--yes"]).is_err());
    }

    #[test]
    fn yes_is_rejected_next_to_install() {
        assert!(Cli::try_parse_from(["coyote", "--install", "x", "--yes"]).is_err());
    }

    #[test]
    fn parse_mcp_oauth_token_flag_takes_a_server_name() {
        let cli = parse(&[crate::mcp::oauth::MCP_OAUTH_TOKEN_FLAG, "x"]);
        assert_eq!(cli.mcp_oauth_token, Some("x".to_string()));
    }

    #[test]
    fn mcp_oauth_token_is_rejected_next_to_another_flag() {
        let err = Cli::try_parse_from([
            "coyote",
            crate::mcp::oauth::MCP_OAUTH_TOKEN_FLAG,
            "x",
            "--model",
            "m",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(
            Cli::try_parse_from([
                "coyote",
                crate::mcp::oauth::MCP_OAUTH_TOKEN_FLAG,
                "x",
                "--list-secrets"
            ])
            .is_err()
        );
    }

    #[test]
    fn mcp_oauth_token_is_hidden_from_help() {
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("mcp-oauth-token"), "{help}");
    }

    #[test]
    fn parse_install_flag_takes_url_or_name() {
        assert_eq!(
            parse(&["--install", "https://github.com/x/y"])
                .install
                .as_deref(),
            Some("https://github.com/x/y")
        );
    }

    #[test]
    fn parse_install_builtins_flag_takes_category() {
        assert_eq!(
            parse(&["--install-builtins", "agents"]).install_builtins,
            Some(AssetCategory::Agents)
        );
        assert_eq!(
            parse(&["--install-builtins", "mcp-config"]).install_builtins,
            Some(AssetCategory::McpConfig)
        );
        assert_eq!(
            parse(&["--install-builtins", "mcp_config"]).install_builtins,
            Some(AssetCategory::McpConfig)
        );
        assert_eq!(
            parse(&["--install-builtins", "hooks"]).install_builtins,
            Some(AssetCategory::Hooks)
        );
    }

    #[test]
    fn mcp_config_canonical_value_is_kebab_case() {
        use clap::ValueEnum;

        let category = AssetCategory::McpConfig.to_possible_value().unwrap();
        assert_eq!(category.get_name(), "mcp-config");
        assert!(category.get_name_and_aliases().any(|n| n == "mcp_config"));
        assert!(AssetCategory::NAMES.contains(&"mcp-config"));
        assert!(!AssetCategory::NAMES.contains(&"mcp_config"));
        assert!(AssetCategory::NAMES.contains(&"hooks"));

        let filter = InstallFilter::McpConfig.to_possible_value().unwrap();
        assert_eq!(filter.get_name(), "mcp-config");
        assert!(filter.get_name_and_aliases().any(|n| n == "mcp_config"));
        assert!(InstallFilter::NAMES.contains(&"mcp-config"));
        assert!(!InstallFilter::NAMES.contains(&"mcp_config"));
        assert!(InstallFilter::NAMES.contains(&"hooks"));
    }

    #[test]
    fn parse_install_builtins_conflicts_with_install() {
        assert!(
            Cli::try_parse_from(["coyote", "--install-builtins", "agents", "--install", "x"])
                .is_err()
        );
    }

    #[test]
    fn parse_memory_migrate_takes_a_scope_and_an_optional_apply() {
        let cli = parse(&["--memory-migrate", "all"]);
        assert_eq!(cli.memory_migrate, Some(MigrateScope::All));
        assert!(!cli.apply);
        assert_eq!(
            parse(&["--memory-migrate", "global", "--apply"]).memory_migrate,
            Some(MigrateScope::Global)
        );
        assert!(parse(&["--memory-migrate", "workspace", "--apply"]).apply);
        assert!(parse(&[]).memory_migrate.is_none());
        assert!(Cli::try_parse_from(["coyote", "--apply"]).is_err());
        assert!(Cli::try_parse_from(["coyote", "--memory-migrate"]).is_err());
        assert!(Cli::try_parse_from(["coyote", "--memory-migrate", "both"]).is_err());
        assert!(Cli::try_parse_from(["coyote", "--init-memory", "all"]).is_err());
        assert!(
            Cli::try_parse_from([
                "coyote",
                "--init-memory",
                "global",
                "--memory-migrate",
                "all"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["coyote", "--apply", "--dry-run"]).is_err());
        assert!(
            Cli::try_parse_from(["coyote", "--memory-migrate", "all", "--apply", "--dry-run"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["coyote", "--memory-migrate", "all", "some", "prompt"]).is_err()
        );
        assert_eq!(
            Cli::try_parse_from(["coyote", "--memory-migrate", "all", "--", "x"])
                .err()
                .map(|err| err.kind()),
            Some(clap::error::ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn memory_migrate_conflicts_with_every_other_flag() {
        use clap::CommandFactory;

        const ALLOWED_WITH_MIGRATE: &[&str] = &[
            // The migration's own write switch.
            "apply",
            // Sandbox flags are split off before clap parses; the rest is forwarded.
            "sandbox",
            "sandbox_name",
            "fresh",
        ];

        let command = Cli::command();
        let mut accepted = Vec::new();
        for arg in command.get_arguments() {
            let id = arg.get_id().as_str();
            if arg.is_positional() || id == "memory_migrate" || ALLOWED_WITH_MIGRATE.contains(&id) {
                continue;
            }
            let flag = match (arg.get_long(), arg.get_short()) {
                (Some(long), _) => format!("--{long}"),
                (None, Some(short)) => format!("-{short}"),
                (None, None) => panic!("{id} is neither positional nor named"),
            };
            let mut args = vec![
                "coyote".to_string(),
                "--memory-migrate".into(),
                "all".into(),
                flag,
            ];
            if arg.get_action().takes_values() {
                let value = arg
                    .get_possible_values()
                    .first()
                    .map(|v| v.get_name().to_string())
                    .unwrap_or_else(|| "1".into());
                let count = arg
                    .get_num_args()
                    .map_or(1, |range| range.min_values().max(1));
                args.extend(std::iter::repeat_n(value, count));
            }
            match Cli::try_parse_from(&args) {
                Err(err) if err.kind() == clap::error::ErrorKind::ArgumentConflict => {}
                Err(err) => accepted.push(format!("{id}: failed with ErrorKind::{:?}", err.kind())),
                Ok(_) => accepted.push(format!("{id}: parsed without an error")),
            }
        }
        assert!(
            accepted.is_empty(),
            "expected ErrorKind::ArgumentConflict next to --memory-migrate: {accepted:#?}"
        );
    }

    #[test]
    fn migrate_scope_value_names_are_pinned() {
        use clap::ValueEnum;

        let names: Vec<String> = MigrateScope::value_variants()
            .iter()
            .map(|v| v.to_possible_value().unwrap().get_name().to_string())
            .collect();
        assert_eq!(names, ["global", "workspace", "all"]);
    }

    #[test]
    fn json_conflicts_with_modes_that_cannot_emit_one_object() {
        let rivals: &[&[&str]] = &[
            &["-e"],
            &["-c"],
            &["--dry-run"],
            &["--raw-markdown"],
            &["--macro", "x"],
            &["--acp-server"],
            &["--memory-migrate", "all"],
            &["--list-models"],
            &["--info"],
            &["--list-sessions"],
            &["--build-tools"],
            &["--init-instructions"],
            &["--completions", "bash"],
            &["--tail-logs"],
            &["--list-secrets"],
            &["--auth-mcp", "x"],
            &["--rebuild-rag"],
        ];
        for rival in rivals {
            let mut args = vec!["coyote", "--json"];
            args.extend_from_slice(rival);
            args.push("hi");
            assert_eq!(
                Cli::try_parse_from(&args).err().map(|err| err.kind()),
                Some(clap::error::ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }
    }

    #[test]
    fn json_accepts_no_stream_headless_and_a_session() {
        let cli = parse(&["--json", "-S", "--headless", "--session", "s", "hi"]);

        assert!(cli.json);
        assert!(cli.no_stream);
        assert!(cli.headless);
        assert_eq!(cli.session, Some(Some("s".to_string())));
    }

    #[test]
    fn parse_add_client_stands_alone() {
        assert!(parse(&["--add-client"]).add_client);
        assert!(!parse(&[]).add_client);
        for rival in [
            &["--json", "hi"][..],
            &["--memory-migrate", "all"],
            &["--add-secret", "X"],
            &["--model", "openai:gpt-4o"],
            &["hi"],
        ] {
            let mut args = vec!["coyote", "--add-client"];
            args.extend_from_slice(rival);
            assert_eq!(
                Cli::try_parse_from(&args).err().map(|err| err.kind()),
                Some(clap::error::ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }
    }

    #[test]
    fn add_client_help_points_at_the_repl_command_under_configuration() {
        use clap::CommandFactory;

        let command = Cli::command();
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_id() == "add_client")
            .unwrap();
        assert!(arg.get_help().unwrap().to_string().contains(".client add"));
        assert_eq!(arg.get_help_heading(), Some("Configuration"));
    }

    #[test]
    fn parse_lifecycle_flags_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["coyote", "--install", "x", "--uninstall", "y"]).is_err());
        assert!(
            Cli::try_parse_from(["coyote", "--update-bundle", "x", "--uninstall", "y"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["coyote", "--install-builtins", "agents", "--uninstall", "y"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["coyote", "--install", "x", "--update-bundle", "y"]).is_err());
    }

    #[test]
    fn parse_companion_flags_conflict_with_other_lifecycle_actions() {
        assert!(
            Cli::try_parse_from(["coyote", "--update-bundle", "x", "--filter", "agents"]).is_err()
        );
        assert!(Cli::try_parse_from(["coyote", "--uninstall", "x", "--install-force"]).is_err());
        assert!(Cli::try_parse_from(["coyote", "--install", "x", "--yes"]).is_err());
    }

    #[test]
    fn parse_filter_requires_install() {
        assert!(Cli::try_parse_from(["coyote", "--filter", "agents"]).is_err());
        assert_eq!(
            parse(&["--install", "https://github.com/x/y", "--filter", "agents"]).filter,
            Some(InstallFilter::Agents)
        );
        assert_eq!(
            parse(&[
                "--install",
                "https://github.com/x/y",
                "--filter",
                "mcp-config"
            ])
            .filter,
            Some(InstallFilter::McpConfig)
        );
        assert_eq!(
            parse(&[
                "--install",
                "https://github.com/x/y",
                "--filter",
                "mcp_config"
            ])
            .filter,
            Some(InstallFilter::McpConfig)
        );
        assert_eq!(
            parse(&["--install", "https://github.com/x/y", "--filter", "hooks"]).filter,
            Some(InstallFilter::Hooks)
        );
    }

    #[test]
    fn parse_install_force_requires_install() {
        assert!(Cli::try_parse_from(["coyote", "--install-force"]).is_err());
        assert!(parse(&["--install", "https://github.com/x/y", "--install-force"]).install_force);
    }

    #[test]
    fn parse_git_host_requires_install() {
        assert!(Cli::try_parse_from(["coyote", "--git-host", "git.x.com"]).is_err());
        assert!(
            Cli::try_parse_from(["coyote", "--git-host", "gitlab.com", "--update-bundle", "x"])
                .is_err()
        );
        assert_eq!(
            parse(&["--install", "someuser/omc", "--git-host", "git.x.com"])
                .git_host
                .as_deref(),
            Some("git.x.com")
        );
    }

    #[test]
    fn help_shows_install_builtins() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("--install-builtins"));
    }

    #[test]
    fn parse_multiple_skill_flags_preserves_order() {
        assert_eq!(
            parse(&["--skill", "alpha", "--skill", "beta", "--skill", "gamma"]).skill,
            vec!["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn skills_method_dedupes_preserving_first_occurrence() {
        let cli = parse(&[
            "--skill", "alpha", "--skill", "beta", "--skill", "alpha", "--skill", "gamma",
            "--skill", "beta",
        ]);

        assert_eq!(cli.skills(), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn skills_method_returns_empty_when_no_flags() {
        assert!(parse(&[]).skills().is_empty());
    }

    #[test]
    fn parse_file_flag_single() {
        let cli = parse(&["-f", "file.txt", "question"]);
        assert_eq!(cli.file, vec!["file.txt"]);
    }

    #[test]
    fn parse_file_flag_multiple() {
        let cli = parse(&["-f", "a.txt", "-f", "b.txt", "question"]);
        assert_eq!(cli.file, vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn parse_trailing_text() {
        let cli = parse(&["hello", "world"]);
        assert_eq!(cli.text, vec!["hello", "world"]);
    }

    #[test]
    fn parse_temp_role_flag() {
        let cli = parse(&["--temp-role", "be a pirate"]);
        assert_eq!(cli.temp_role, Some("be a pirate".to_string()));
    }

    #[test]
    fn parse_empty_session_flag() {
        let cli = parse(&["--session", "s", "--empty-session"]);
        assert!(cli.empty_session);
    }

    #[test]
    fn parse_save_session_flag() {
        let cli = parse(&["--session", "s", "--save-session"]);
        assert!(cli.save_session);
    }

    #[test]
    fn parse_build_tools_flag() {
        let cli = parse(&["--build-tools"]);
        assert!(cli.build_tools);
    }

    #[test]
    fn parse_dangerously_skip_permissions_flag() {
        let cli = parse(&["--dangerously-skip-permissions"]);
        assert!(cli.dangerously_skip_permissions);
    }

    #[test]
    fn parse_dangerously_skip_permissions_default_off() {
        let cli = parse(&[]);
        assert!(!cli.dangerously_skip_permissions);
    }

    #[test]
    fn parse_headless_flag() {
        let cli = parse(&["--headless", "do something"]);
        assert!(cli.headless);
    }

    #[test]
    fn parse_headless_default_off() {
        assert!(!parse(&[]).headless);
    }

    #[test]
    fn parse_acp_server_flag() {
        let cli = parse(&["--acp-server"]);
        assert!(cli.acp_server);
    }

    #[test]
    fn parse_acp_server_default_off() {
        assert!(!parse(&[]).acp_server);
    }

    #[test]
    fn parse_sync_models_flag() {
        let cli = parse(&["--sync-models"]);
        assert!(cli.sync_models);
    }

    #[test]
    fn parse_generate_models_flag() {
        assert_eq!(parse(&[]).generate_models, None);
        assert_eq!(
            parse(&["--generate-models"]).generate_models,
            Some(PathBuf::from("models.yaml"))
        );
        assert_eq!(
            parse(&["--generate-models", "out.yaml"]).generate_models,
            Some(PathBuf::from("out.yaml"))
        );
    }

    #[test]
    fn parse_model_with_role() {
        let cli = parse(&["-m", "gpt-4o", "-r", "coder"]);
        assert_eq!(cli.model, Some("gpt-4o".to_string()));
        assert_eq!(cli.role, Some("coder".to_string()));
    }

    #[test]
    fn parse_agent_with_file_and_text() {
        let cli = parse(&["-a", "sisyphus", "-f", "code.rs", "explain", "this"]);
        assert_eq!(cli.agent, Some("sisyphus".to_string()));
        assert_eq!(cli.file, vec!["code.rs"]);
        assert_eq!(cli.text, vec!["explain", "this"]);
    }

    #[test]
    fn parse_role_with_session() {
        let cli = parse(&["-r", "coder", "-s", "dev-session"]);
        assert_eq!(cli.role, Some("coder".to_string()));
        assert_eq!(cli.session, Some(Some("dev-session".to_string())));
    }

    #[test]
    fn cli_text_returns_none_when_no_text_no_stdin() {
        let cli = parse(&[]);
        assert!(cli.text().unwrap().is_none());
    }

    #[test]
    fn cli_text_joins_trailing_args() {
        let cli = parse(&["hello", "world"]);
        assert_eq!(cli.text().unwrap(), Some("hello world".to_string()));
    }

    #[test]
    fn parse_add_secret_flag() {
        let cli = parse(&["--add-secret", "MY_KEY"]);
        assert_eq!(cli.add_secret, Some("MY_KEY".to_string()));
    }

    #[test]
    fn parse_get_secret_flag() {
        let cli = parse(&["--get-secret", "MY_KEY"]);
        assert_eq!(cli.get_secret, Some("MY_KEY".to_string()));
    }

    #[test]
    fn parse_list_secrets_flag() {
        let cli = parse(&["--list-secrets"]);
        assert!(cli.list_secrets);
    }

    #[test]
    fn parse_rag_flag() {
        let cli = parse(&["--rag", "my-rag"]);
        assert_eq!(cli.rag, Some("my-rag".to_string()));
    }

    #[test]
    fn parse_macro_flag() {
        let cli = parse(&["--macro", "my-macro"]);
        assert_eq!(cli.macro_name, Some("my-macro".to_string()));
    }

    #[test]
    fn parse_update_flag_no_value() {
        let cli = parse(&["--update"]);

        assert_eq!(cli.update, Some(None));
    }

    #[test]
    fn parse_update_flag_with_version() {
        let cli = parse(&["--update", "v0.4.0"]);

        assert_eq!(cli.update, Some(Some("v0.4.0".to_string())));
    }

    #[test]
    fn parse_update_with_force() {
        let cli = parse(&["--update", "--force"]);

        assert_eq!(cli.update, Some(None));
        assert!(cli.force);
    }

    #[test]
    fn parse_force_without_update_fails() {
        assert!(Cli::try_parse_from(["coyote", "--force"]).is_err());
    }

    #[test]
    fn parse_sandbox_flag_takes_no_value() {
        let cli = parse(&["--sandbox"]);
        assert!(cli.sandbox);
        assert_eq!(cli.sandbox_name, None);
        assert!(Cli::try_parse_from(["coyote", "--sandbox=my-box"]).is_err());
    }

    #[test]
    fn parse_sandbox_name_flag() {
        let cli = parse(&["--sandbox", "--sandbox-name", "my-box"]);
        assert!(cli.sandbox);
        assert_eq!(cli.sandbox_name.as_deref(), Some("my-box"));
    }

    #[test]
    fn parse_sandbox_companions_require_sandbox() {
        assert!(Cli::try_parse_from(["coyote", "--sandbox-name", "my-box"]).is_err());
        assert!(Cli::try_parse_from(["coyote", "--fresh"]).is_err());
        assert!(parse(&["--sandbox", "--fresh"]).fresh);
    }

    #[test]
    fn parse_sandbox_combines_with_other_flags() {
        let cli = parse(&["--sandbox", "--agent", "foo", "do x"]);
        assert!(cli.sandbox);
        assert_eq!(cli.agent.as_deref(), Some("foo"));
    }

    #[test]
    fn parse_mcp_add_stdio_with_trailing_command() {
        let cli = parse(&[
            "--mcp-add",
            "myserver",
            "--",
            "npx",
            "some-server",
            "--flag",
            "arg1",
        ]);
        assert_eq!(cli.mcp_add, Some("myserver".to_string()));
        assert_eq!(
            cli.mcp_command,
            vec!["npx", "some-server", "--flag", "arg1"]
        );
        assert!(cli.text.is_empty());
    }

    #[test]
    fn parse_mcp_add_stdio_with_env_and_command() {
        let cli = parse(&[
            "--mcp-add",
            "s",
            "--env",
            "API_KEY={{API_KEY}}",
            "--env",
            "MODE=dev",
            "--",
            "npx",
            "srv",
        ]);
        assert_eq!(cli.mcp_add, Some("s".to_string()));
        assert_eq!(cli.env, vec!["API_KEY={{API_KEY}}", "MODE=dev"]);
        assert_eq!(cli.mcp_command, vec!["npx", "srv"]);
    }

    #[test]
    fn parse_mcp_add_http_with_header() {
        let cli = parse(&[
            "--mcp-add",
            "notion",
            "--transport",
            "http",
            "--url",
            "https://mcp.notion.com/mcp",
            "--header",
            "Authorization: Bearer {{NOTION_TOKEN}}",
        ]);
        assert_eq!(cli.mcp_add, Some("notion".to_string()));
        assert!(matches!(cli.transport, Some(McpTransportArg::Http)));
        assert_eq!(cli.url, Some("https://mcp.notion.com/mcp".to_string()));
        assert_eq!(cli.header, vec!["Authorization: Bearer {{NOTION_TOKEN}}"]);
        assert!(cli.mcp_command.is_empty());
    }

    #[test]
    fn parse_mcp_list_flag() {
        let cli = parse(&["--mcp-list"]);
        assert!(cli.mcp_list);
    }

    #[test]
    fn parse_mcp_scope_workspace() {
        let cli = parse(&["--mcp-list", "--scope", "workspace"]);
        assert!(cli.mcp_list);
        assert!(matches!(cli.scope, Some(McpScopeArg::Workspace)));
    }

    #[test]
    fn parse_mcp_action_group_is_exclusive() {
        assert!(Cli::try_parse_from(["coyote", "--mcp-list", "--mcp-get", "foo"]).is_err());
    }

    #[test]
    fn every_mcp_add_line_flag_is_a_cli_flag_of_the_same_name() {
        let cli = Cli::command();
        let line = McpAddLine::command();
        let longs: Vec<&str> = line.get_arguments().filter_map(|a| a.get_long()).collect();
        assert!(longs.contains(&"force"), "{longs:?}");
        for long in longs {
            let cli_long = if long == "force" { "mcp-force" } else { long };
            assert!(
                cli.get_arguments().any(|a| a.get_long() == Some(cli_long)),
                "--{long} has no --{cli_long} on the command line"
            );
        }
    }

    #[test]
    fn mcp_add_line_parses_without_a_binary_name() {
        let words: Vec<String> = ["notes", "--scope", "workspace", "--env", "A=1", "--force"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let line = McpAddLine::parse_words(&words).unwrap();
        assert_eq!(line.name, "notes");
        assert_eq!(line.scope, Some(McpScopeArg::Workspace));
        assert_eq!(line.env, vec!["A=1"]);
        assert!(line.force);

        let words = vec!["notes".to_string(), "--mcp-force".to_string()];
        assert_eq!(
            McpAddLine::parse_words(&words).unwrap_err(),
            "unexpected argument '--mcp-force' found"
        );
    }

    #[test]
    fn mcp_add_line_without_a_name_says_the_name_is_missing() {
        let words = vec!["--force".to_string()];
        assert_eq!(
            McpAddLine::parse_words(&words).unwrap_err(),
            "missing server name"
        );
    }

    #[test]
    fn parse_trailing_text_unchanged_without_dash_dash() {
        let cli = parse(&["hello", "world"]);
        assert_eq!(cli.text, vec!["hello", "world"]);
        assert!(cli.mcp_command.is_empty());
    }

    #[test]
    fn parse_ui_mode_flags() {
        let cli = parse(&[]);
        assert!(!cli.tui);
        assert!(!cli.repl);
        assert!(parse(&["--tui"]).tui);
        assert!(parse(&["--repl"]).repl);
    }

    #[test]
    fn ui_mode_flags_conflict_with_each_other_and_with_every_prompt_path() {
        fn conflict(args: &[&str]) -> Option<clap::error::ErrorKind> {
            let mut full_args = vec!["coyote"];
            full_args.extend_from_slice(args);
            Cli::try_parse_from(full_args).err().map(|err| err.kind())
        }
        let conflicting = Some(clap::error::ErrorKind::ArgumentConflict);

        assert_eq!(conflict(&["--tui", "--repl"]), conflicting);
        for flag in ["--tui", "--repl"] {
            for other in [
                &["--headless"][..],
                &["--acp-server"],
                &["-e"],
                &["-f", "x"],
                &["--macro", "m"],
            ] {
                let mut args = vec![flag];
                args.extend_from_slice(other);
                assert_eq!(conflict(&args), conflicting, "{args:?}");
            }
            for sandbox in [&["--sandbox"][..], &["--sandbox", "--fresh"]] {
                let mut args: Vec<std::ffi::OsString> =
                    sandbox.iter().copied().map(Into::into).collect();
                args.push(flag.into());
                let invocation = crate::sandbox::split_sandbox_args(&args)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{args:?} did not take the sandbox relaunch"));
                assert_eq!(invocation.forwarded, [flag], "{args:?}");
            }
        }
    }

    #[test]
    fn worker_parses_alone() {
        assert!(parse(&["--worker"]).worker);
        assert!(!parse(&[]).worker);
    }

    #[test]
    fn worker_conflicts_with_every_other_mode_and_names_both_flags() {
        for (other, named) in [
            (&["--headless"][..], "--headless"),
            (&["--acp-server"], "--acp-server"),
            (&["--macro", "m"], "--macro"),
            (&["--tui"], "--tui"),
            (&["--repl"], "--repl"),
            (&["--run"], "--run"),
            (&["hello"], "[TEXT]"),
            (&["--json"], "--json"),
            (&["--agent", "a"], "--agent"),
            (&["--role", "r"], "--role"),
            (&["--session", "s"], "--session"),
            (&["--dry-run"], "--dry-run"),
            (
                &["--dangerously-skip-permissions"],
                "--dangerously-skip-permissions",
            ),
            (&["--model", "x"], "--model"),
            (&["--temp-role", "x"], "--temp-role"),
            (&["--execute"], "--execute"),
            (&["--code"], "--code"),
            (&["--file", "f"], "--file"),
            (&["--no-stream"], "--no-stream"),
            (&["--raw-markdown"], "--raw-markdown"),
            (&["--no-memory"], "--no-memory"),
            (
                &["--no-workspace-instructions"],
                "--no-workspace-instructions",
            ),
            (
                &["--workspace-instructions-file", "x"],
                "--workspace-instructions-file",
            ),
            (&["--empty-session"], "--empty-session"),
            (&["--save-session"], "--save-session"),
            (&["--init-memory", "global"], "--init-memory"),
            (&["--memory-migrate", "global"], "--memory-migrate"),
            (&["--apply"], "--apply"),
            (&["--init-instructions"], "--init-instructions"),
            (&["--skill", "x"], "--skill"),
            (&["--agent-variable", "k", "v"], "--agent-variable"),
            (&["--rag", "r"], "--rag"),
            (&["--rebuild-rag"], "--rebuild-rag"),
            (&["--list-models"], "--list-models"),
            (&["--list-roles"], "--list-roles"),
            (&["--list-sessions"], "--list-sessions"),
            (&["--list-agents"], "--list-agents"),
            (&["--list-rags"], "--list-rags"),
            (&["--list-macros"], "--list-macros"),
            (&["--list-skills"], "--list-skills"),
            (&["--list-bundles"], "--list-bundles"),
            (&["--list-runs"], "--list-runs"),
            (&["--list-run-groups"], "--list-run-groups"),
            (&["--run-group", "g"], "--run-group"),
            (&["--run-label", "x"], "--run-label"),
            (&["--run-after", "1"], "--run-after"),
            (&["--run-delay", "10m"], "--run-delay"),
            (&["--run-stashed"], "--run-stashed"),
            (&["--run-immediate"], "--run-immediate"),
            (&["--run-env", "K=V"], "--run-env"),
            (&["--run-cwd", "d"], "--run-cwd"),
            (&["--run-priority", "1"], "--run-priority"),
            (&["--run-all"], "--run-all"),
            (&["--run-show", "1"], "--run-show"),
            (&["--run-log", "1"], "--run-log"),
            (&["--run-lines", "1"], "--run-lines"),
            (&["--run-follow", "1"], "--run-follow"),
            (&["--run-wait"], "--run-wait"),
            (&["--run-start"], "--run-start"),
            (&["--run-pause"], "--run-pause"),
            (&["--run-kill"], "--run-kill"),
            (&["--run-rerun", "1"], "--run-rerun"),
            (&["--run-remove", "1"], "--run-remove"),
            (&["--run-stash", "1"], "--run-stash"),
            (&["--run-enqueue", "1"], "--run-enqueue"),
            (&["--run-clean"], "--run-clean"),
            (&["--run-group-add", "g"], "--run-group-add"),
            (&["--run-group-remove", "g"], "--run-group-remove"),
            (&["--run-parallel", "1"], "--run-parallel"),
            (&["--install-daemon"], "--install-daemon"),
            (&["--uninstall-daemon"], "--uninstall-daemon"),
            (&["--install", "x"], "--install"),
            (&["--git-host", "x"], "--git-host"),
            (&["--install-builtins", "agents"], "--install-builtins"),
            (&["--filter", "agents"], "--filter"),
            (&["--install-force"], "--install-force"),
            (&["--update-bundle", "x"], "--update-bundle"),
            (&["--uninstall", "x"], "--uninstall"),
            (&["--yes"], "--yes"),
            (&["--sync-models"], "--sync-models"),
            (&["--generate-models", "x"], "--generate-models"),
            (&["--runs-daemon"], "--runs-daemon"),
            (&["--runs-exec"], "--runs-exec"),
            (&["--runs-child-of", "1"], "--runs-child-of"),
            (&["--update"], "--update"),
            (&["--force"], "--force"),
            (&["--mcp-add", "x"], "--mcp-add"),
            (&["--mcp-remove", "x"], "--mcp-remove"),
            (&["--mcp-list"], "--mcp-list"),
            (&["--mcp-get", "x"], "--mcp-get"),
            (&["--transport", "stdio"], "--transport"),
            (&["--url", "x"], "--url"),
            (&["--scope", "user"], "--scope"),
            (&["--env", "K=V"], "--env"),
            (&["--header", "x"], "--header"),
            (&["--cwd", "x"], "--cwd"),
            (&["--client-id", "x"], "--client-id"),
            (&["--client-secret", "x"], "--client-secret"),
            (&["--callback-port", "1"], "--callback-port"),
            (&["--redirect-host", "x"], "--redirect-host"),
            (&["--mcp-force"], "--mcp-force"),
            (&["--sandbox"], "--sandbox"),
            (&["--sandbox-name", "x"], "--sandbox-name"),
            (&["--fresh"], "--fresh"),
            (&["--info"], "--info"),
            (&["--build-tools"], "--build-tools"),
            (&["--tail-logs"], "--tail-logs"),
            (&["--disable-log-colors"], "--disable-log-colors"),
            (&["--completions", "bash"], "--completions"),
            (&["--no-mesh"], "--no-mesh"),
            (&["--", "cmd"], "[CMD]"),
        ] {
            let mut args = vec!["coyote", "--worker"];
            args.extend_from_slice(other);
            let err = Cli::try_parse_from(&args).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
            let rendered = err.to_string();
            assert!(
                rendered.contains("'--worker'") && rendered.contains(named),
                "{args:?}: {rendered}"
            );
            assert_eq!(err.exit_code(), 2, "{args:?}");
        }
    }

    /// A top-level flag the worker path never reads would be silently ignored beside
    /// `--worker`, so each one must be refused by clap or be on this list.
    #[test]
    fn every_top_level_flag_is_refused_beside_worker_or_read_by_it() {
        // help and version print and exit before the worker starts; main reads both
        // workspace switches into the AppConfig the worker is bootstrapped from.
        const READ_BY_WORKER: &[&str] = &[
            "worker",
            "help",
            "version",
            "no_workspace_mcp",
            "no_workspace_macros",
        ];
        let mut cmd = Cli::command();
        cmd.build();
        let worker = cmd
            .get_arguments()
            .find(|arg| arg.get_id() == "worker")
            .unwrap();
        let refused_by_worker = cmd.get_arg_conflicts_with(worker);
        let in_a_group_with_worker = |arg: &clap::Arg| {
            cmd.get_groups().any(|group| {
                !group.clone().is_multiple()
                    && group.get_args().any(|id| id == "worker")
                    && group.get_args().any(|id| id == arg.get_id())
            })
        };

        let ignored: Vec<_> = cmd
            .get_arguments()
            .filter(|arg| !READ_BY_WORKER.contains(&arg.get_id().as_str()))
            .filter(|arg| !arg.is_exclusive_set())
            .filter(|arg| {
                !refused_by_worker
                    .iter()
                    .any(|other| other.get_id() == arg.get_id())
            })
            .filter(|arg| {
                !cmd.get_arg_conflicts_with(arg)
                    .iter()
                    .any(|other| other.get_id() == "worker")
            })
            .filter(|arg| !in_a_group_with_worker(arg))
            .map(|arg| arg.get_id().as_str())
            .collect();

        assert!(ignored.is_empty(), "{ignored:?}");
    }

    #[test]
    fn help_lists_worker_with_an_example() {
        let help = Cli::command().render_help().to_string();
        let words = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("--worker Run a headless mesh node"),
            "{help}"
        );
        assert!(words.contains("Example: `coyote --worker`"), "{help}");
    }

    #[test]
    fn no_mesh_parses_with_every_mode_flag() {
        assert!(!parse(&[]).no_mesh);
        for mode in [
            &[][..],
            &["--tui"],
            &["--repl"],
            &["--headless", "hi"],
            &["--acp-server"],
            &["hi"],
            &["-f", "x"],
            &["--macro", "m"],
            &["-e", "hi"],
            &["--json", "hi"],
            &["--session", "s", "hi"],
            &["--agent", "a"],
        ] {
            let mut args = vec!["coyote", "--no-mesh"];
            args.extend_from_slice(mode);
            let cli =
                Cli::try_parse_from(&args).unwrap_or_else(|err| panic!("{args:?}: {}", err.kind()));
            assert!(cli.no_mesh, "{args:?}");
        }
    }
}
