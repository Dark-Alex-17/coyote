mod completer;
mod highlighter;
pub(crate) mod idle;
pub(crate) mod mesh;
#[cfg(test)]
pub(crate) mod mesh_share_vectors;
mod placeholder_edit;
mod printer;
mod prompt;
pub(crate) mod replay;
pub(crate) mod runs;

pub(crate) use self::completer::{ReplCompleter, command_candidates, macro_candidates, split_line};
pub(crate) use self::highlighter::{CommandSpan, classify_command};
use self::highlighter::{MacroNames, ReplHighlighter};
use self::idle::{DeferredSteers, SteerWatch};
use self::placeholder_edit::{
    DraftView, PlaceholderAwareEditMode, PlaceholderDelete, SharedLineSnapshot,
};
pub(crate) use self::placeholder_edit::{
    placeholder_ending_at, placeholder_starting_at, recorded_placeholder_indices,
    strip_recorded_placeholders,
};
#[cfg(not(test))]
use self::printer::PromptPrinter;
#[cfg(test)]
pub(crate) use self::printer::{PROMPT_PRINTER_CAPACITY, PromptPrinter};
use self::prompt::ReplPrompt;

use crate::client::native_format::with_native_format_fallback;
use crate::client::{
    Client, Message, MessageRole, Model, ModelType, ProviderRefusal, call_chat_completions,
    call_chat_completions_streaming, call_chat_completions_streaming_quiet, init_client, oauth,
    refusal_category_label,
};
use crate::config::add_client::{
    AddClientDispatch, SANDBOX_REFUSAL, add_client_dispatch, add_client_interactive,
    added_client_message,
};
use crate::config::mesh_host::MeshHost;
use crate::config::remove_client::remove_client;
use crate::config::todo_state::TodoState;
use crate::config::{
    AgentVariables, AppConfig, AssertState, CommandPrefix, Input, LastMessage, MacroState,
    RequestContext, SessionScope, StateFlags, SteerTurn, begin_steer_turn, flatten_prompt_messages,
    macro_execute, publish_mesh_snapshot, resolve_prompt_args, sanitize_display_text,
    vision_unsupported_message,
};
use crate::config::{AssetCategory, paths};
use crate::events::Origin;
use crate::graph::llm::{CompletionFuture, CompletionRunner};
use crate::graph::route::Branch;
use crate::hooks::{self, HookEvent};
use crate::mesh::notify::{MeshVerbError, NotificationSink};
use crate::mesh::snapshot::TurnState;
use crate::prompt::PromptAction;
use crate::render::{render_command_error, render_error};
use crate::supervisor::Supervisor;
use crate::turn::driver::{PreflightError, autoname_with_notice, emit_pause_banner};
use crate::turn::steer::{self, run_steer_turn};
use crate::turn::{TurnDriver, TurnMode};
use crate::utils::{
    AbortSignal, ClipboardContent, IMAGE_SLOT, IS_STDOUT_TERMINAL, LineEditorGuard, SHELL,
    UserInterrupt, abortable_run_with_spinner, abortable_run_with_spinner_on, create_abort_signal,
    dimmed_text, drain_stale_tty_input, hex_encode, image_marker, is_supported_image_path,
    read_for_paste, resolve_home_dir, resync_cursor_queries, run_command, run_shell_captured,
    set_text, sniff_supported_image, strip_image_slots, temp_file,
};
use crate::worker::notices::WorkWatch;

use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::{config, graph, mcp, resolve_oauth_client};
use anyhow::{Context, Error, Result, bail};
use crossterm::cursor::SetCursorStyle;
use fancy_regex::Regex;
use log::warn;
use parking_lot::RwLock;
use reedline::CursorConfig;
use reedline::{
    ColumnarMenu, EditCommand, EditMode, Emacs, FileBackedHistory, History, HistoryItem,
    HistoryItemId, HistorySessionId, KeyCode, KeyModifiers, Keybindings, Reedline, ReedlineEvent,
    ReedlineMenu, SearchQuery, ValidationResult, Validator, Vi, default_emacs_keybindings,
    default_vi_insert_keybindings, default_vi_normal_keybindings, default_vi_visual_keybindings,
};
use reedline::{MenuBuilder, Signal};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};
use std::{env, process, sync::Arc};
use tokio::task;

const MENU_NAME: &str = "completion_menu";

const PASTE_IMAGE_HOST_COMMAND: &str = "coyote-paste-image";

const MAX_IMAGES_PER_LINE: usize = 10;

const MAX_IMAGE_RUN_TOKENS: usize = 16;

/// Bounded wait applied at process-exit seams (REPL teardown, headless and
/// shell-execute exits) so already-fired exit hooks — `session.ended`, the
/// final `turn.*` / `agent.*` events — finish spawning before the process
/// tears down. Never used mid-session.
pub(crate) const EXIT_HOOK_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Ceiling on how long an exiting session waits for its cancelled background
/// agents to finish writing their status before the session itself settles.
pub(crate) const EXIT_CANCEL_WAIT: Duration = Duration::from_secs(5);

const CANCELLED_TASKS_HINT: &str =
    "Cancelled the background task(s) left running by the interrupted turn.";

pub(crate) const WELCOME_INTERRUPT_HINT: &str = "\
Tip: Press Ctrl-C as the model works to interrupt the turn and send another prompt.
In a session, press it again at the idle prompt to cancel background work.";

/// Spelled with the dot prefix; `render_hints` swaps in the active one.
pub(crate) const WELCOME_HELP_HINT: &str = r#"Type ".help" for additional help."#;

/// Printed for a bare `.set` or `.reasoning`, with the dot prefix that
/// `render_hints` swaps for the active one.
pub(crate) const SET_USAGE: &str = "Usage: .set <key> <value>...";
/// What `.redraw session` says under the full-screen UI, whose transcript
/// already shows the session's history.
pub(crate) const TUI_REDRAW_SESSION_NOTE: &str = "The transcript already shows this session's history: scroll up, or press Ctrl+T for the transcript view.";
pub(crate) const REASONING_USAGE: &str = "Usage: .reasoning <level>";
const AUTHENTICATE_USAGE: &str = "Usage: .authenticate [<client>]";
const MODEL_USAGE: &str = "Usage: .model <name> (add a provider with .client add)";
const MCP_USAGE: &str = r#"Usage:
    .mcp add <name> -- <cmd> [args] # Add a stdio MCP server to mcp.json
    .mcp add <name> --url <url>     # Add an http MCP server to mcp.json
    .mcp auth <server_name>         # Authenticate with an MCP server via OAuth
    .mcp enable <server_name>       # Enable a single MCP server in the current context
    .mcp disable <server_name>      # Disable a single MCP server in the current context"#;
const TOOL_USAGE: &str = r#"Usage:
    .tool enable <name>             # Enable a single tool in the current context
    .tool disable <name>            # Disable a single tool in the current context"#;
const ROLE_USAGE: &str = r#"Usage:
    .role <name>                    # If the role exists, switch to it; otherwise, create a new role
    .role <name> [text]...          # Temporarily switch to the role, send the text, and switch back"#;
const SKILL_USAGE: &str = r#"Usage:
    .skill loaded                   # List currently-loaded skills
    .skill load <name>              # Load a skill into the current context
    .skill unload <name>            # Unload a loaded skill
    .skill <name>                   # Open the skill in $EDITOR; create with a scaffold if missing
                                    # (Use `.edit skill <name>` to edit an existing skill without the create-if-missing behavior.)"#;
const SESSION_USAGE: &str = r#"Usage:
    .session                        # Start a temporary session
    .session <name>                 # If the session exists, open it; otherwise, create a new session"#;
const RAG_USAGE: &str = r#"Usage:
    .rag                            # Start a temporary RAG
    .rag <name>                     # If the RAG exists, use it; otherwise, create a new RAG
    .rag attach <name>              # Attach to a pre-existing external RAG"#;
const AGENT_USAGE: &str = "Usage: .agent <agent-name> [session-name] [key=value]...";
const VAULT_USAGE: &str = "Usage: .vault <add|get|update|delete|list> [name]";
const CLIENT_USAGE: &str = r#"Usage:
    .client add                     # Add a model provider client to the config
    .client remove <name>           # Remove a client from the config"#;

/// Brackets one user-visible turn at an outer boundary (`ask`,
/// `start_directive`, `shell_execute`): `enter` fires `turn.started`, and
/// `finish` fires exactly one of `turn.completed` / `turn.interrupted` /
/// `turn.failed`. The interrupted-vs-failed discrimination lives here and
/// nowhere else: a ctrl-c abort wins over the result, then an error means
/// failed (carrying `COYOTE_ERROR`), otherwise completed. The finishing
/// event carries `COYOTE_GRAPH_BRANCH` / `COYOTE_GRAPH_ROUTE` when the turn
/// was routed through a graph agent's session block; `turn.started` fires
/// before classification and cannot. A chat branch under a graph agent
/// engaged with a `chat.agent` adds `COYOTE_GRAPH_CHAT_AGENT` naming that
/// agent, the one `chat_agent()` answers with for the block, whether or not
/// the request was delegated to it; the turn events themselves stay the
/// graph agent's, which is back in the agent slot by the time they fire.
/// Tool rounds, auto-continue, and compression retries run inside one
/// bracket and never re-fire turn events.
pub(crate) struct TurnBracket(());

impl TurnBracket {
    #[must_use]
    pub(crate) fn enter(ctx: &RequestContext) -> Self {
        hooks::fire(HookEvent::TurnStarted, ctx, &hooks::role_extras(ctx), None);
        Self(())
    }

    pub(crate) fn finish<T>(
        self,
        ctx: &RequestContext,
        abort_signal: &AbortSignal,
        result: Result<T>,
    ) -> Result<T> {
        let mut extras = hooks::role_extras(ctx);
        if let Some((branch, forced)) = ctx.last_graph_branch {
            let branch_name = match branch {
                Branch::Run => "run",
                Branch::Chat => "chat",
            };
            let route = if forced { "forced" } else { "classified" };
            extras.push(("COYOTE_GRAPH_BRANCH", branch_name.to_string()));
            extras.push(("COYOTE_GRAPH_ROUTE", route.to_string()));
            if branch == Branch::Chat
                && let Some(delegate) = ctx.delegate.as_ref()
            {
                extras.push(("COYOTE_GRAPH_CHAT_AGENT", delegate.name.clone()));
            }
        }
        if abort_signal.aborted_ctrlc() {
            hooks::fire(HookEvent::TurnInterrupted, ctx, &extras, None);
        } else {
            match &result {
                Ok(_) => hooks::fire(HookEvent::TurnCompleted, ctx, &extras, None),
                Err(err) => {
                    extras.push(("COYOTE_ERROR", format!("{err:#}")));
                    hooks::fire(HookEvent::TurnFailed, ctx, &extras, None);
                }
            }
        }
        result
    }
}

static REPL_COMMANDS: LazyLock<[ReplCommand; 92]> = LazyLock::new(|| {
    [
        ReplCommand::new(".help", "Show this help guide", AssertState::pass()),
        ReplCommand::new(".info", "Show system info", AssertState::pass()),
        ReplCommand::new(
            ".cost",
            "Show cost: this session, its children, per model",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".info tools",
            "Show the list of enabled tools to be passed to the LLM",
            AssertState::True(StateFlags::FUNCTION_CALLING),
        ),
        ReplCommand::new(
            ".info mcp-server",
            "Show an MCP server's tool filters and effective catalog",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".authenticate",
            "Authenticate a client via OAuth: the current model's, or the one named",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mcp add",
            "Add an MCP server to the MCP config",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mcp auth",
            "Authenticate with an MCP server via OAuth",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mcp enable",
            "Enable a single MCP server in the current context",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mcp disable",
            "Disable a single MCP server in the current context",
            AssertState::pass(),
        ),
        ReplCommand::new(".mesh", mesh::OVERVIEW_SUMMARY, AssertState::pass()),
        ReplCommand::new(
            ".mesh setup",
            "Answer a few questions and write the `mesh:` block of config.yaml",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh on",
            "Join the mesh for this session only; config.yaml is not changed",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh off",
            "Leave the mesh and drop the mesh__* tools",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh connect",
            "Use an invite code someone sent you: trust them and get a reply code to send back",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh status",
            "Show your session's status card or set its objective",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh session",
            "Give one session the label you call it, or clear it; the user's name is `.mesh people name`",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh doctor",
            "Check this session's mesh, or what stands between you and one session",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh help",
            "List the mesh commands by group",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh people",
            "See the users and sessions you have seen on the mesh, and what one session is doing",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh access",
            "Decide whom you trust, block or forget, and answer requests to be trusted",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh invite",
            "Make invite codes for people you want to trust, accept the codes they send back, and see or cancel the open ones",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh network",
            "Find, list and remove public entries that connect this machine to sessions beyond this network",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh steering",
            "Let a user you trust steer your working model, and keep chosen sessions of theirs out",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh messaging",
            "Send to people's sessions, read your inbox and follow up on what you asked",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh envoy",
            "Shape what your envoy tells other sessions and handle what it escalates to you",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh files",
            "Share files, decide requests for them and fetch other sessions' files",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh work",
            "Let other users' sessions run tasks on this machine, and see and cancel what is queued",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh task",
            "Send tasks to other users' workers, follow them and cancel them",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".mesh config",
            "Show your mesh settings and replace your user ID",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".runs",
            "List the runs commands: show, follow and control the queued runs",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".tool enable",
            "Enable a single tool in the current context",
            AssertState::True(StateFlags::FUNCTION_CALLING),
        ),
        ReplCommand::new(
            ".tool disable",
            "Disable a single tool in the current context",
            AssertState::True(StateFlags::FUNCTION_CALLING),
        ),
        ReplCommand::new(
            ".edit config",
            "Modify configuration file",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".edit mcp-config",
            "Modify the MCP servers configuration file",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(".model", "Switch LLM model", AssertState::pass()),
        ReplCommand::new(
            ".client",
            "Manage model provider clients",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".client remove",
            "Remove a model provider client from the config",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".prompt",
            "Invoke an MCP prompt and submit the result as chat input",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".temp-role",
            "Set a temporary role using a prompt",
            AssertState::False(StateFlags::SESSION | StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".role",
            "Create or switch to a role",
            AssertState::False(StateFlags::SESSION | StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".info role",
            "Show role info",
            AssertState::True(StateFlags::ROLE),
        ),
        ReplCommand::new(
            ".edit role",
            "Modify current role",
            AssertState::TrueFalse(StateFlags::ROLE, StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".save role",
            "Save current role to file",
            AssertState::TrueFalse(
                StateFlags::ROLE,
                StateFlags::SESSION_EMPTY | StateFlags::SESSION,
            ),
        ),
        ReplCommand::new(
            ".exit role",
            "Exit active role",
            AssertState::TrueFalse(StateFlags::ROLE, StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".session",
            "Start or switch to a session",
            AssertState::False(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".empty session",
            "Clear session messages",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".undo",
            "Undo the last exchange and restore the prompt",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".compress session",
            "Compress session messages (optional: upper bound on trailing messages to keep)",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".info session",
            "Show session info",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".edit session",
            "Modify current session",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".save session",
            "Save current session to file",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".exit session",
            "Exit active session",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".fork",
            "Fork the active session into a new named copy",
            AssertState::True(StateFlags::SESSION),
        ),
        ReplCommand::new(".agent", "Use an agent", AssertState::bare()),
        ReplCommand::new(
            ".starter",
            "Use a conversation starter",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".edit agent-config",
            "Modify agent configuration file",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".info agent",
            "Show agent info",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".exit agent",
            "Leave agent",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".clear todo",
            "Clear the todo list and stop auto-continuation",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".clear images",
            "Clear pending image attachments",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".info todo",
            "Show the current todo list driving auto-continuation",
            AssertState::True(StateFlags::AUTO_CONTINUE),
        ),
        ReplCommand::new(
            ".rag",
            "Initialize or access RAG",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".rag attach",
            "Attach to a pre-existing external RAG",
            AssertState::False(StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".edit rag-docs",
            "Add or remove documents from an existing RAG",
            AssertState::TrueFalse(StateFlags::RAG, StateFlags::AGENT),
        ),
        ReplCommand::new(
            ".rebuild rag",
            "Rebuild RAG for document changes",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".sources rag",
            "Show citation sources used in last query",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".info rag",
            "Show RAG info",
            AssertState::True(StateFlags::RAG),
        ),
        ReplCommand::new(
            ".exit rag",
            "Leave RAG",
            AssertState::TrueFalse(StateFlags::RAG, StateFlags::AGENT),
        ),
        ReplCommand::new(".macro", "Execute a macro", AssertState::pass()),
        ReplCommand::new(
            ".skill",
            "Create a new skill",
            AssertState::True(StateFlags::SKILLS_ENABLED),
        ),
        ReplCommand::new(
            ".skill load",
            "Load a skill into the current context",
            AssertState::True(StateFlags::SKILLS_ENABLED),
        ),
        ReplCommand::new(
            ".skill loaded",
            "List currently-loaded skills",
            AssertState::True(StateFlags::SKILLS_ENABLED),
        ),
        ReplCommand::new(
            ".skill unload",
            "Unload a skill from the current context",
            AssertState::True(StateFlags::SKILLS_ENABLED),
        ),
        ReplCommand::new(
            ".edit skill",
            "Modify an existing skill by name",
            AssertState::True(StateFlags::SKILLS_ENABLED),
        ),
        ReplCommand::new(
            ".file",
            "Include files, directories, URLs or commands",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".continue",
            "Continue previous response",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".recover",
            "Recover interrupted session after API error or Ctrl+C",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(
            ".regenerate",
            "Regenerate last response",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".run",
            "Run the graph with this prompt, skipping intent routing",
            AssertState::True(StateFlags::AGENT),
        ),
        ReplCommand::new(".copy", "Copy last response", AssertState::pass()),
        ReplCommand::new(
            ".redraw",
            "Clear the screen and reprint the last conversation turn",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".redraw session",
            "Clear the screen and replay the whole session",
            AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION),
        ),
        ReplCommand::new(".set", "Modify runtime settings", AssertState::pass()),
        ReplCommand::new(
            ".reasoning",
            "Set the reasoning effort level for the current model",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".delete",
            "Delete roles, sessions, RAGs, or agents",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".list",
            "List roles, sessions, agents, RAGs, macros, skills, prompts, tools, MCP servers, bundles, runs, or the todo list",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".vault",
            "View or modify the Coyote vault",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".install",
            "Reinstall bundled assets, install a bundle from a git repo, or update an installed bundle",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".uninstall",
            "Uninstall an installed bundle (delete its owned files and MCP entries)",
            AssertState::pass(),
        ),
        ReplCommand::new(
            ".update",
            "Update Coyote to the latest release (or a specified version)",
            AssertState::pass(),
        ),
        ReplCommand::new(".exit", "Exit REPL", AssertState::pass()),
    ]
});
static COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([./]\S*)\s*").unwrap());
static MULTILINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*:::\s*(.*)\s*:::\s*$").unwrap());
static IMAGE_PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[Image #(\d+)\]").unwrap());

pub struct Repl {
    ctx: Arc<RwLock<RequestContext>>,
    editor: Reedline,
    prompt: ReplPrompt,
    abort_signal: AbortSignal,
    deferred_steers: DeferredSteers,
    /// The epoch gate the idle driver's steer watch polls through.
    steers: Arc<parking_lot::Mutex<steer::SteerWatch>>,
    mesh_host: MeshHost,
    /// Shows the worker's task notices when this config runs one in another process.
    _work_watch: Option<WorkWatch>,
    macro_names: MacroNames,
}

/// What a turn starts from: a line the owner entered, or a steer the idle driver found
/// ready at an empty prompt.
enum TurnStart {
    Line(String),
    Steer(SteerTurn),
}

impl Repl {
    pub fn init(ctx: RequestContext) -> Result<Self> {
        let app = Arc::clone(&ctx.app.config);
        publish_mesh_snapshot(&ctx, TurnState::idle_now());
        let mesh_host = MeshHost::install(&ctx.app);
        let command_prefix = ctx.app.mesh.command_prefix().clone();
        let printer = Arc::new(PromptPrinter::new(command_prefix));
        ctx.app
            .mesh
            .set_notifier(Arc::clone(&printer) as Arc<dyn NotificationSink>);
        let ctx = Arc::new(RwLock::new(ctx));
        let macro_names = MacroNames::default();
        let steer_break = Arc::new(AtomicBool::new(false));
        let snapshot = SharedLineSnapshot::default();
        let editor = Self::create_editor(
            Arc::clone(&ctx),
            app.as_ref(),
            &printer,
            macro_names.clone(),
            Arc::clone(&steer_break),
            Arc::clone(&snapshot),
        )?;
        let prompt = ReplPrompt::new(Arc::clone(&ctx));
        let abort_signal = create_abort_signal();
        let deferred_steers = DeferredSteers::default();
        let steer_watch = SteerWatch::new(
            Arc::clone(&ctx),
            steer_break,
            deferred_steers.clone(),
            DraftView::new(snapshot),
        );
        let steers = steer_watch.steers();
        // Last, so a failed editor set-up leaves no loop task behind.
        let work_watch = WorkWatch::for_session(&app.mesh, Arc::clone(&ctx.read().app.mesh));
        let mesh_host = mesh_host.start_workers_with_steering(Arc::clone(&ctx), steer_watch);

        Ok(Self {
            ctx,
            editor,
            prompt,
            abort_signal,
            deferred_steers,
            steers,
            mesh_host,
            _work_watch: work_watch,
            macro_names,
        })
    }

    fn command_prefix(&self) -> CommandPrefix {
        self.ctx.read().app.mesh.command_prefix().load()
    }

    /// Runs one turn between the snapshot's working and idle marks, and points the
    /// envoy, the hooks and the digest at the context the turn may have replaced.
    /// Ends the turn on the steer watch, since a typed line can make a steer ready
    /// without moving the steer epoch. Returns whether the REPL should exit.
    async fn bracketed_turn(&self, ctx: &mut RequestContext, start: TurnStart) -> Result<bool> {
        publish_mesh_snapshot(ctx, TurnState::working_now());
        let result = match start {
            TurnStart::Line(line) => run_repl_command(ctx, self.abort_signal.clone(), &line).await,
            TurnStart::Steer(turn) => run_steer_turn(
                ctx,
                self.abort_signal.clone(),
                turn,
                &mut repl_completion_runner(),
            )
            .await
            .map(|()| {
                println!();
                false
            }),
        };
        self.steers.lock().turn_ended();
        self.mesh_host.refresh(&ctx.app);
        self.mesh_host.digest.lock().observe_session(ctx);
        publish_mesh_snapshot(ctx, TurnState::idle_now());
        result
    }

    /// Returns whether the REPL should exit.
    fn after_turn(&mut self, result: Result<bool>) -> bool {
        // An exiting turn, or one Ctrl-D cut short, spawns nothing: shutdown
        // would only abort it.
        if !matches!(result, Ok(true)) && !self.abort_signal.aborted_ctrld() {
            self.mesh_host.digest.lock().maybe_refresh(&self.ctx);
        }
        match result {
            Ok(exit) => {
                if exit {
                    return true;
                }
                let prefill = take_undo_prefill(&mut self.ctx.write());
                if let Some(text) = prefill {
                    self.editor
                        .run_edit_commands(&[EditCommand::InsertString(text)]);
                }
            }
            Err(err) => {
                render_turn_error(err, self.command_prefix());
                println!()
            }
        }
        false
    }

    #[allow(clippy::await_holding_lock)]
    pub async fn run(&mut self) -> Result<()> {
        if AssertState::False(StateFlags::AGENT | StateFlags::RAG).assert(self.ctx.read().state()) {
            print!(
                "Welcome to {} {}\n{}\n\n{}\n",
                env!("CARGO_CRATE_NAME"),
                env!("CARGO_PKG_VERSION"),
                self.ctx.read().render_hints(WELCOME_HELP_HINT),
                dimmed_text(WELCOME_INTERRUPT_HINT)
            );
            if env::var_os(SANDBOX_ENV_FLAG).is_some() {
                eprintln!(
                    "Sandbox mode is enabled. All changes made to the Coyote config will not persist to the host machine."
                );
            }
        }

        {
            let (compressed, active) = {
                let ctx = self.ctx.read();
                match &ctx.session {
                    Some(session) => replay::snapshot(session),
                    None => (Vec::new(), Vec::new()),
                }
            };
            if !compressed.is_empty() || !active.is_empty() {
                let app = Arc::clone(&self.ctx.read().app.config);
                // Replaying history is best-effort: a render failure must not skip shutdown.
                if let Err(err) = replay::render(app.as_ref(), &compressed, &active) {
                    render_error(err);
                }
                let last_msgs: &[Message] = if !active.is_empty() {
                    &active
                } else {
                    &compressed
                };
                let assistant_text = last_msgs
                    .iter()
                    .rev()
                    .find(|m| m.role == MessageRole::Assistant)
                    .and_then(|m| m.content.as_text())
                    .map(str::to_string);
                if let Some(output) = assistant_text {
                    let user_text = last_msgs
                        .iter()
                        .rev()
                        .find(|m| m.role == MessageRole::User)
                        .and_then(|m| m.content.as_text())
                        .unwrap_or("")
                        .to_string();
                    let ctx = self.ctx.read();
                    if let Ok(input) = Input::from_str(&ctx, &user_text, None) {
                        drop(ctx);
                        self.ctx.write().last_message = Some(LastMessage::new(input, output));
                    }
                }
            }
        }

        // Discard any stray terminal-query reply bytes (e.g. late colorsaurus
        // OSC 11 / DA1 responses) so they don't get injected into the prompt.
        drain_stale_tty_input();

        if mesh::autostart_wanted(&self.ctx.read()) {
            // The digest is observed and refreshed at turn boundaries and progress points
            // only, so the brief is assembled at the first one, exactly as after a
            // `.mesh on` typed in a turn.
            let result = {
                let mut ctx = self.ctx.write();
                publish_mesh_snapshot(&ctx, TurnState::working_now());
                let result = mesh::autostart(&mut ctx).await;
                self.mesh_host.refresh(&ctx.app);
                publish_mesh_snapshot(&ctx, TurnState::idle_now());
                result
            };
            if let Err(err) = result {
                render_command_error(MeshVerbError::wrap(err), self.command_prefix());
                println!()
            }
        }

        // Without a seed the first turn's progress points would find no boundary
        // fingerprint and skip the digest. No delegate is parked between turns, so this
        // is the session the first turn starts in.
        let digest = &self.mesh_host.digest;
        digest.lock().observe_session(&self.ctx.read());

        emit_pause_banner(&self.ctx.read());

        loop {
            if self.abort_signal.aborted_ctrld() {
                break;
            }
            // Drain stale ESC[6n replies so reedline anchors the prompt on the real row.
            resync_cursor_queries();
            self.macro_names.refresh(&self.ctx.read());
            let sig = {
                let _keyboard = LineEditorGuard::hold();
                self.editor.read_line(&self.prompt)
            };
            match sig {
                Ok(Signal::Success(line)) => {
                    self.abort_signal.reset();
                    self.deferred_steers.clear();
                    let result = {
                        let mut ctx = self.ctx.write();
                        self.bracketed_turn(&mut ctx, TurnStart::Line(line)).await
                    };
                    if self.after_turn(result) {
                        break;
                    }
                }
                // reedline keeps the buffer and cursor on a break as on a host command,
                // so a draft needs nothing put back.
                Ok(Signal::ExternalBreak(draft)) => {
                    let Some(turn) =
                        steer_turn_at_break(&self.ctx.read(), &draft, &self.deferred_steers)
                    else {
                        continue;
                    };
                    // The cursor still sits on the prompt line.
                    print!("\r\n");
                    println!("{}", steer_turn_banner(&turn));
                    self.abort_signal.reset();
                    let result = {
                        let mut ctx = self.ctx.write();
                        self.bracketed_turn(&mut ctx, TurnStart::Steer(turn)).await
                    };
                    if self.after_turn(result) {
                        break;
                    }
                }
                Ok(Signal::CtrlC) => {
                    self.ctx.write().pasted_images.clear();
                    let cancelled_tasks =
                        self.ctx
                            .read()
                            .supervisor
                            .clone()
                            .is_some_and(|supervisor| {
                                latch_prompt_interrupt(&self.abort_signal, &supervisor)
                            });
                    if cancelled_tasks {
                        println!("{}", self.ctx.read().render_hints(CANCELLED_TASKS_HINT));
                    }
                    println!(
                        "{}\n",
                        self.ctx
                            .read()
                            .render_hints("(To exit, press Ctrl+D or enter \".exit\")")
                    );
                }
                Ok(Signal::CtrlD) => {
                    self.abort_signal.set_ctrld();
                    break;
                }
                // reedline keeps the buffer on a host command, so the next
                // read_line resumes with the typed text intact.
                Ok(Signal::HostCommand(cmd)) if cmd == PASTE_IMAGE_HOST_COMMAND => {
                    let outcome = match read_for_paste() {
                        Ok(content) => handle_clipboard_paste(&mut self.ctx.write(), content),
                        Err(err) => PasteOutcome::Error(format!("Clipboard unavailable: {err:#}")),
                    };
                    match outcome {
                        PasteOutcome::InsertText(text) => {
                            self.editor
                                .run_edit_commands(&[EditCommand::InsertString(text)]);
                        }
                        PasteOutcome::Nothing => {}
                        // The cursor still sits on the input line, so start a
                        // fresh one before printing.
                        PasteOutcome::Error(message) => {
                            print!("\r\n");
                            render_error(Error::msg(message));
                        }
                    }
                }
                Ok(Signal::HostCommand(cmd)) => {
                    if let Some(delete) = PlaceholderDelete::from_host_command(&cmd) {
                        let pasted = self.ctx.read().pasted_images.len();
                        delete_placeholder(&mut self.editor, delete, pasted);
                    }
                }
                _ => {}
            }
        }

        // Notifier first: lines from children and the envoy winding down under `stop`
        // then reach stderr instead of a printer the loop above no longer drains.
        self.ctx.read().app.mesh.clear_notifier();
        self.ctx.read().app.mesh.clear_digest_hook();
        let digest_shutdown = self.mesh_host.digest.lock().shutdown();
        digest_shutdown.await;
        if let Some(idle) = self.mesh_host.take_idle() {
            idle.stop().await;
        }
        // Cloned so the context guard is not held across the await.
        let mesh = Arc::clone(&self.ctx.read().app.mesh);
        self.mesh_host.stop_envoy_and_node(mesh).await;

        {
            // Holding the context guard across the wait follows the turn loop,
            // which holds the write guard across run_repl_command; the
            // supervisor guard itself is released inside the callee.
            let ctx = self.ctx.read();
            ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
        }

        let exit_result = self.ctx.write().exit_session();
        self.ctx
            .write()
            .top_level_agent_finished(exit_result.as_ref().err(), Some(&self.abort_signal));
        hooks::drain_pending(EXIT_HOOK_DRAIN_TIMEOUT).await;
        exit_result
    }

    fn create_editor(
        ctx: Arc<RwLock<RequestContext>>,
        app: &AppConfig,
        printer: &PromptPrinter,
        macro_names: MacroNames,
        steer_break: Arc<AtomicBool>,
        snapshot: SharedLineSnapshot,
    ) -> Result<Reedline> {
        let completer = ReplCompleter::new(Arc::clone(&ctx));
        let highlighter =
            ReplHighlighter::new(Arc::clone(&ctx), macro_names, Arc::clone(&snapshot));
        let menu = Self::create_menu();
        let edit_mode = Self::create_edit_mode(app, snapshot);
        let cursor_config = CursorConfig {
            vi_insert: Some(SetCursorStyle::BlinkingBar),
            vi_normal: Some(SetCursorStyle::SteadyBlock),
            ..CursorConfig::default()
        };
        let mut editor = Reedline::create()
            .with_completer(Box::new(completer))
            .with_highlighter(Box::new(highlighter))
            .with_menu(menu)
            .with_edit_mode(edit_mode)
            .with_cursor_config(cursor_config)
            .with_external_printer(printer.attach())
            .with_break_signal(steer_break)
            .with_quick_completions(true)
            .with_partial_completions(true)
            .use_bracketed_paste(true)
            .with_validator(Box::new(ReplValidator))
            .with_ansi_colors(true);

        if let Ok(cmd) = app.editor() {
            let temp_file = temp_file("-repl-", ".md");
            let command = process::Command::new(cmd);
            editor = editor.with_buffer_editor(command, temp_file);
        }

        if app.save_shell_history {
            let ctx = ctx.read();
            let history_path = paths::repl_history_file(&ctx.session);
            if let Ok(history) = FileBackedHistory::with_file(1000, history_path) {
                editor = editor.with_history(Box::new(SecretFilteringHistory(history)));
            }
        }

        Ok(editor)
    }

    fn extra_keybindings(keybindings: &mut Keybindings) {
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(MENU_NAME.to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
        keybindings.add_binding(
            KeyModifiers::SHIFT,
            KeyCode::BackTab,
            ReedlineEvent::MenuPrevious,
        );
        keybindings.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Enter,
            ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
        );
        keybindings.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('j'),
            ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
        );
        keybindings.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('v'),
            ReedlineEvent::ExecuteHostCommand(PASTE_IMAGE_HOST_COMMAND.into()),
        );
        // Windows terminals usually claim Ctrl+V for their own paste.
        #[cfg(windows)]
        keybindings.add_binding(
            KeyModifiers::ALT,
            KeyCode::Char('v'),
            ReedlineEvent::ExecuteHostCommand(PASTE_IMAGE_HOST_COMMAND.into()),
        );
    }

    fn create_edit_mode(app: &AppConfig, snapshot: SharedLineSnapshot) -> Box<dyn EditMode> {
        let edit_mode: Box<dyn EditMode> = if app.keybindings == "vi" {
            let mut insert_keybindings = default_vi_insert_keybindings();
            Self::extra_keybindings(&mut insert_keybindings);
            Box::new(Vi::new(
                insert_keybindings,
                default_vi_normal_keybindings(),
                default_vi_visual_keybindings(),
            ))
        } else {
            let mut keybindings = default_emacs_keybindings();
            Self::extra_keybindings(&mut keybindings);
            Box::new(Emacs::new(keybindings))
        };
        Box::new(PlaceholderAwareEditMode::new(edit_mode, snapshot))
    }

    fn create_menu() -> ReedlineMenu {
        let completion_menu = ColumnarMenu::default().with_name(MENU_NAME);
        ReedlineMenu::EngineCompleter(Box::new(completion_menu))
    }
}

#[cfg(test)]
mod exit_stop_error_tests {
    use crate::source_scan;
    use std::path::Path;

    /// The node's stop on the way out is a `.mesh` error like autostart's: its hints
    /// follow the prefix the human typed in.
    #[test]
    fn the_exit_time_stop_error_renders_as_a_mesh_verb_error() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let production = |path: &Path| strip(&source_scan::production_code(path).join("\n"));
        let repl = production(&src.join("repl").join("mod.rs"));
        let host = production(&src.join("config").join("mesh_host.rs"));
        let stops = strip(&["self.mesh_host.stop_envoy_and_", "node(mesh).await;"].concat());
        assert_eq!(repl.matches(&stops).count(), 1);
        let surfaced = strip(
            &[
                "if let Err(err) = mesh.",
                "stop().await { render_command_",
                "error(MeshVerbError::wrap(err), mesh.command_prefix().load()); }",
            ]
            .concat(),
        );
        assert_eq!(host.matches(&surfaced).count(), 1);
    }
}

#[derive(Debug, Clone)]
pub struct ReplCommand {
    name: &'static str,
    description: &'static str,
    state: AssertState,
}

impl ReplCommand {
    fn new(name: &'static str, desc: &'static str, state: AssertState) -> Self {
        Self {
            name,
            description: desc,
            state,
        }
    }

    fn is_valid(&self, flags: StateFlags) -> bool {
        self.state.assert(flags)
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn description(&self) -> &'static str {
        self.description
    }
}

/// A default validator which checks for mismatched quotes and brackets
struct ReplValidator;

impl Validator for ReplValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        let line = line.trim();
        if line.starts_with(r#":::"#) && !line[3..].ends_with(r#":::"#) {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

/// Keeps `.mcp add` lines that hold a literal secret out of the history.
struct SecretFilteringHistory(FileBackedHistory);

impl History for SecretFilteringHistory {
    /// A skipped line comes back without an id, as `FileBackedHistory` returns
    /// an immediate repeat, so reedline never updates or loads it by id.
    fn save(&mut self, item: HistoryItem) -> reedline::Result<HistoryItem> {
        if mcp::manage::line_holds_literal_secret(&item.command_line) {
            return Ok(HistoryItem { id: None, ..item });
        }
        self.0.save(item)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.0.load(id)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.0.count(query)
    }

    fn count_all(&self) -> reedline::Result<i64> {
        self.0.count_all()
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.0.search(query)
    }

    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> reedline::Result<()> {
        self.0.update(id, updater)
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.0.clear()
    }

    fn delete(&mut self, id: HistoryItemId) -> reedline::Result<()> {
        self.0.delete(id)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.0.sync()
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.0.session()
    }
}

pub async fn run_repl_command(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    line: &str,
) -> Result<bool> {
    let prefix = ctx.command_prefix();
    run_repl_command_with_prefix(ctx, abort_signal, line, prefix).await
}

pub async fn run_repl_command_with_prefix(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    line: &str,
    prefix: CommandPrefix,
) -> Result<bool> {
    // Boxed: the dispatch future is large, and a macro step re-enters this
    // function, so keeping it inline stacks one copy per nesting level.
    let result = Box::pin(dispatch_repl_line(ctx, abort_signal, line, prefix)).await;
    // Placeholders belong to the line just submitted; a later line that
    // types `[Image #1]` must not pick up a stale image.
    ctx.pasted_images.clear();
    result
}

async fn dispatch_repl_line(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    line: &str,
    prefix: CommandPrefix,
) -> Result<bool> {
    ctx.pending_tasks_guardrail_count = 0;
    let line = unfence(line);
    // A dragged absolute path under the slash prefix, or `./shot.png` under
    // the dot prefix, would otherwise parse as an unknown command.
    if starts_with_image_path(line)
        && let Some(route) = route_image_line(ctx, line)
    {
        handle_image_route(ctx, abort_signal, route).await?;
        if !ctx.macro_flag {
            println!();
        }
        return Ok(false);
    }
    match parse_command(line, prefix) {
        Some((cmd, args)) => match cmd.as_ref() {
            name if let Some(usage) = help_usage(ctx, name, args) => {
                // `io::stdout()` instead of `println!`: libtest diverts only the
                // print macros, so a test capturing fd 1 sees this line.
                writeln!(io::stdout(), "{}", ctx.render_hints(usage))?;
            }
            ".help" => {
                dump_repl_help(ctx.command_prefix());
            }
            ".info" => {
                let info = info_output(ctx, args).await?;
                print!("{info}");
            }
            ".cost" => print!("{}", ctx.cost_report()),
            ".model" => match args {
                Some(name) => {
                    let app = Arc::clone(&ctx.app.config);
                    ctx.set_model_on_role_like(app.as_ref(), name)?;
                }
                None => println!("{}", ctx.render_hints(MODEL_USAGE)),
            },
            ".authenticate" => {
                let mut words = args.unwrap_or_default().split_whitespace();
                let named = words.next();
                if words.next().is_some() {
                    bail!("{}", ctx.render_hints(AUTHENTICATE_USAGE));
                }
                let clients = ctx.app.config.clients.clone();
                let (client_name, provider) = match named {
                    Some(name) => {
                        resolve_oauth_client(Some(name), &clients, ctx.prompter.as_ref())?
                    }
                    None => {
                        let current_model = ctx.current_model().clone();
                        let app = Arc::clone(&ctx.app.config);
                        let client = init_client(&app, current_model)?;
                        if !client.supports_oauth() {
                            bail!(
                                "Client '{}' doesn't either support OAuth or isn't configured to use it (i.e. uses an API key instead)",
                                client.name()
                            );
                        }
                        resolve_oauth_client(Some(client.name()), &clients, ctx.prompter.as_ref())?
                    }
                };
                oauth::run_oauth_flow(
                    &*provider,
                    &client_name,
                    ctx.prompter.as_ref(),
                    &Origin::from(&*ctx),
                    &abort_signal,
                )
                .await?;
            }
            ".mcp" => match args {
                Some(args) => {
                    let mut parts = args.splitn(2, char::is_whitespace);
                    let sub = parts.next().unwrap_or("").trim();
                    let rest = parts.next().map(str::trim).unwrap_or("");
                    match sub {
                        "add" => {
                            let usage = crate::cli::McpAddLine::usage();
                            let (words, command) = split_args_text(rest, cfg!(windows));
                            if rest.is_empty() || words.iter().any(|w| w == "-h" || w == "--help") {
                                println!("{}", ctx.render_hints(&usage));
                            } else {
                                let line = match crate::cli::McpAddLine::parse_words(&words) {
                                    Ok(line) => line,
                                    Err(reason) => {
                                        bail!("{reason}\n{}", ctx.render_hints(&usage))
                                    }
                                };
                                let (mut command, mut tail) =
                                    split_args_text(command, cfg!(windows));
                                while !tail.is_empty() {
                                    let (words, next) = split_args_text(tail, cfg!(windows));
                                    command.push("--".to_string());
                                    command.extend(words);
                                    tail = next;
                                }
                                let spec = mcp::manage::McpAddSpec::from_line(line, command);
                                let outcome = mcp::manage::add_server(
                                    &spec,
                                    &ctx.app.vault,
                                    ctx.prompter.as_ref(),
                                )
                                .map_err(|e| {
                                    anyhow::anyhow!("{}", ctx.render_hints(&format!("{e:#}")))
                                })?;
                                println!("{}", mcp_add_outcome_message(&spec.name, &outcome));
                            }
                        }
                        "auth" => {
                            if rest.is_empty() {
                                println!("{}", ctx.render_hints("Usage: .mcp auth <server_name>"));
                            } else {
                                let server_name = unquote_word(rest);
                                let spec = mcp_auth_server_spec(ctx, server_name)?;
                                if !spec.is_remote() {
                                    bail!(
                                        "MCP server '{}' uses stdio transport; \
                                         OAuth is only supported for http/sse servers.",
                                        server_name
                                    );
                                }
                                let url =
                                    spec.url.as_deref().expect("validated: remote spec has url");
                                mcp::oauth::run_mcp_oauth_flow(
                                    server_name,
                                    url,
                                    spec.oauth.as_ref(),
                                    ctx.prompter.as_ref(),
                                    &Origin::from(&*ctx),
                                    &abort_signal,
                                )
                                .await?;
                                println!("Authentication saved.");
                                if ctx.app.config.mcp_server_support {
                                    let app = Arc::clone(&ctx.app.config);
                                    ctx.bootstrap_tools(app.as_ref(), true, abort_signal.clone())
                                        .await?;
                                    if ctx.tool_scope.mcp_runtime.get(server_name).is_some() {
                                        println!(
                                            "✓ MCP server '{server_name}' started and attached to the current context."
                                        );
                                    } else {
                                        println!(
                                            "MCP server '{server_name}' is not enabled in the current context. \
                                             Run `{} {server_name}` to attach it.",
                                            ctx.render_hints(".mcp enable")
                                        );
                                    }
                                }
                            }
                        }
                        "enable" | "disable" => {
                            if rest.is_empty() {
                                println!("Usage: {} {sub} <server_name>", ctx.render_hints(".mcp"));
                            } else {
                                ctx.toggle_mcp_server(sub, rest, abort_signal.clone())
                                    .await?;
                            }
                        }
                        _ => unknown_command(ctx)?,
                    }
                }
                None => println!("{}", ctx.render_hints(MCP_USAGE)),
            },
            ".tool" => match args {
                Some(args) => {
                    let mut parts = args.splitn(2, char::is_whitespace);
                    let sub = parts.next().unwrap_or("").trim();
                    let rest = parts.next().map(str::trim).unwrap_or("");
                    match sub {
                        "enable" | "disable" => {
                            if rest.is_empty() {
                                println!("Usage: {} {sub} <name>", ctx.render_hints(".tool"));
                            } else {
                                ctx.toggle_tool(sub, rest)?;
                            }
                        }
                        _ => unknown_command(ctx)?,
                    }
                }
                None => println!("{}", ctx.render_hints(TOOL_USAGE)),
            },
            ".prompt" => {
                let (words, _) = split_args_text(args.unwrap_or_default(), cfg!(windows));
                match words.as_slice() {
                    [server, name, rest @ ..] => {
                        let provided = parse_prompt_call_args(rest)?;
                        let prompts = ctx.tool_scope.mcp_runtime.list_prompts(server).await?;
                        let declared = prompts
                            .into_iter()
                            .find(|prompt| prompt.name == *name)
                            .with_context(|| {
                                format!("Prompt '{name}' not found on MCP server '{server}'")
                            })?
                            .arguments
                            .unwrap_or_default();
                        let (mut arguments, missing) = resolve_prompt_args(&declared, provided);
                        arguments.extend(prompt_missing_args(ctx, server, name, missing)?);
                        let result = ctx
                            .tool_scope
                            .mcp_runtime
                            .prompt(server, name, arguments)
                            .await?;
                        let flattened = flatten_prompt_messages(&result.messages);
                        let input = Input::from_str(ctx, &flattened, None)?;
                        ask(ctx, abort_signal.clone(), input, true).await?;
                    }
                    _ => println!(
                        "{}",
                        ctx.render_hints("Usage: .prompt <server> <name> [key=value ...]")
                    ),
                }
            }
            ".temp-role" => match args {
                Some(text) => {
                    let app = Arc::clone(&ctx.app.config);
                    ctx.use_temp_role(app.as_ref(), text)?;
                }
                None => println!("{}", ctx.render_hints("Usage: .temp-role <text>...")),
            },
            ".role" => match args {
                Some(args) => match args.split_once(['\n', ' ']) {
                    Some((name, text)) => {
                        let app = Arc::clone(&ctx.app.config);
                        let role = ctx.retrieve_role(app.as_ref(), name.trim())?;
                        let input = Input::from_str(ctx, text, Some(role))?;
                        ask(ctx, abort_signal.clone(), input, false).await?;
                    }
                    None => {
                        let name = args;
                        let app = Arc::clone(&ctx.app.config);
                        if !paths::has_role(name) {
                            ctx.new_role(app.as_ref(), name)?;
                        }

                        ctx.use_role(app.as_ref(), name, abort_signal.clone())
                            .await?;
                    }
                },
                None => println!("{}", ctx.render_hints(ROLE_USAGE)),
            },
            ".skill" => {
                let trimmed = args.map(str::trim).unwrap_or("");
                let mut parts = trimmed.splitn(2, char::is_whitespace);
                let first = parts.next().unwrap_or("");
                let rest = parts.next().map(str::trim).unwrap_or("");
                match first {
                    "" => println!("{}", ctx.render_hints(SKILL_USAGE)),
                    "loaded" => print!("{}", ctx.loaded_skills_listing()),
                    "load" => {
                        if rest.is_empty() {
                            println!("{}", ctx.render_hints("Usage: .skill load <name>"));
                        } else {
                            ctx.load_skill_repl(rest, abort_signal.clone()).await?;
                        }
                    }
                    "unload" => {
                        if rest.is_empty() {
                            println!("{}", ctx.render_hints("Usage: .skill unload <name>"));
                        } else {
                            ctx.unload_skill_repl(rest, abort_signal.clone()).await?;
                        }
                    }
                    name => {
                        let app = Arc::clone(&ctx.app.config);
                        print!("{}", ctx.upsert_skill(app.as_ref(), name)?);
                    }
                }
            }
            ".session" => {
                if let Some(name) = graph::active_agent_graph_name(ctx)
                    && !graph::graph_supports_sessions(&name)
                {
                    bail!("{}", graph::no_session_block_text(&name));
                }
                let app = Arc::clone(&ctx.app.config);
                // A root resolved while sessionless is settled when the
                // session attaches; children still running under it
                // would be writing into the directory that removes. With
                // a session attached the attach is refused, so a cached
                // uid root is left alone.
                if ctx.session.is_none() && ctx.child_session_root.is_some() {
                    ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
                }
                ctx.use_session(app.as_ref(), args, abort_signal.clone())
                    .await?;
                autoname_with_notice(ctx, app.as_ref()).await;
                if let Some(session) = &ctx.session {
                    let (compressed, active) = replay::snapshot(session);
                    replay::render(app.as_ref(), &compressed, &active)?;
                }
                // Entering a session is the other moment `mesh.enabled: true` joins; the
                // notice lands after the replay.
                mesh::after_session_entered(ctx).await;
                emit_pause_banner(ctx);
            }
            ".install" => match parse_repl_install(args) {
                ReplInstallDispatch::Builtins(category) => {
                    config::install_assets(category, ctx.prompter.as_ref(), false, ".")?
                }
                ReplInstallDispatch::Unified(value) => {
                    config::install_or_update_from_repl_args(
                        value,
                        config::InstallIo {
                            prefix: ctx.command_prefix(),
                            prompter: ctx.prompter.as_ref(),
                            remedy: config::REPL_CONFLICT_REMEDY,
                            force_flag: "--force",
                        },
                    )?;
                }
                ReplInstallDispatch::Help => {
                    println!("{}", ctx.render_hints(&repl_install_help()))
                }
                ReplInstallDispatch::Usage => println!(
                    "{}",
                    ctx.render_hints(&format!(
                        "Usage: .install <{}> | .install <git-url|owner/repo|installed-bundle> \
                         [--git-host <host>] [--filter <cat>] [--force] (see `.install --help`)",
                        AssetCategory::NAMES.join("|")
                    ))
                ),
            },
            ".update" => {
                if ctx.macro_flag {
                    bail!("Cannot perform this operation because you are in a macro")
                }
                let version = args.map(|s| s.trim().to_string());
                let prompter = Arc::clone(&ctx.prompter);
                task::spawn_blocking(move || {
                    config::run_self_update(version, false, prompter.as_ref(), ".")
                })
                .await??;
            }
            ".rag" => match split_first_arg(args) {
                Some(("attach", rest)) => match rest {
                    Some(name) if !name.trim().is_empty() => {
                        ctx.attach_rag(name.trim(), abort_signal.clone()).await?;
                    }
                    _ => println!("{}", ctx.render_hints("Usage: .rag attach <name>")),
                },
                _ => {
                    ctx.use_rag(args, abort_signal.clone()).await?;
                }
            },
            ".agent" => match split_first_arg(args) {
                Some((agent_name, args)) => {
                    let (new_args, _) = split_args_text(args.unwrap_or_default(), cfg!(windows));
                    let (session_name, variable_pairs) = match new_args.first() {
                        Some(name) if name.contains('=') => (None, new_args.as_slice()),
                        Some(name) => (Some(name.as_str()), &new_args[1..]),
                        None => (None, &[] as &[String]),
                    };
                    let variables: AgentVariables = variable_pairs
                        .iter()
                        .filter_map(|v| v.split_once('='))
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect();
                    if variables.len() != variable_pairs.len() {
                        bail!("Some variable values are not key=value pairs");
                    }
                    let was_engaged = ctx.agent.is_some();
                    let previous = std::mem::replace(
                        &mut ctx.agent_variables,
                        (!variables.is_empty()).then_some(variables),
                    );
                    let app = Arc::clone(&ctx.app.config);
                    if let Err(err) = ctx
                        .use_agent(app.as_ref(), agent_name, session_name, abort_signal.clone())
                        .await
                    {
                        // A refused `.agent` leaves the running agent, if
                        // any, with the values its children inherit; an
                        // agent left engaged by a failed seating keeps the
                        // values it was started with.
                        if was_engaged || ctx.agent.is_none() {
                            ctx.agent_variables = previous;
                        }
                        return Err(err);
                    }
                    ctx.top_level_agent_started();
                    if let Some(session) = &ctx.session {
                        let (compressed, active) = replay::snapshot(session);
                        replay::render(app.as_ref(), &compressed, &active)?;
                    }
                    // `use_agent` refuses a held session, so a session here was entered by
                    // it (named here or the agent's default) and joins like a `.session`.
                    mesh::after_session_entered(ctx).await;
                    if ctx.session.is_some() {
                        emit_pause_banner(ctx);
                    }
                }
                None => {
                    println!("{}", ctx.render_hints(AGENT_USAGE))
                }
            },
            ".starter" => match args {
                Some(id) => {
                    let mut text = None;
                    if let Some(agent) = ctx.agent.as_ref() {
                        for (i, value) in agent.conversation_starters().iter().enumerate() {
                            if (i + 1).to_string() == id {
                                text = Some(value.clone());
                            }
                        }
                    }
                    match text {
                        Some(text) => {
                            println!("{}", dimmed_text(&format!(">> {text}")));
                            let input = Input::from_str(ctx, &text, None)?;
                            ask(ctx, abort_signal.clone(), input, true).await?;
                        }
                        None => {
                            bail!("Invalid starter value");
                        }
                    }
                }
                None => {
                    let banner = ctx.agent_banner()?;
                    ctx.app.config.print_markdown(&banner)?;
                }
            },
            ".fork" => {
                // The session switch comes last and cannot fail, so a refused rekey never
                // leaves the context in the fork while the node still serves the original.
                let pending = ctx.prepare_fork(args)?;
                match ctx.app.mesh.rekey(pending.rekey.clone()).await {
                    Ok(()) => {
                        let forked = ctx.commit_fork(pending);
                        ctx.app.mesh.rename_session(&forked.to);
                        println!("Forked '{}' into '{}'", forked.from, forked.to);
                    }
                    Err(err) => {
                        let (from, to) = (pending.from.clone(), pending.to.clone());
                        ctx.abandon_fork(pending);
                        return Err(err.context(format!(
                            "Could not fork '{from}' into '{to}': the mesh node could not be re-keyed onto the fork, so you are still in '{from}' and the node still serves it; the fork file was removed"
                        )));
                    }
                }
            }
            ".save" => match split_first_arg(args) {
                Some(("role", name)) => {
                    ctx.save_role(name)?;
                }
                Some(("session", rest)) => match parse_repl_save_session(rest) {
                    ReplSaveSessionDispatch::Run { name, scope } => {
                        ctx.save_session(name.as_deref(), scope)?;
                    }
                    ReplSaveSessionDispatch::Help => {
                        println!("{}", ctx.render_hints(&repl_save_session_help()))
                    }
                    ReplSaveSessionDispatch::Conflict => {
                        println!("--workspace and --global are mutually exclusive")
                    }
                    ReplSaveSessionDispatch::Usage => {
                        println!(
                            "{}",
                            ctx.render_hints(
                                "Usage: .save session [name] [--workspace|--global] (see `.save session --help`)"
                            )
                        )
                    }
                },
                _ => {
                    println!(
                        "{}",
                        ctx.render_hints(
                            "Usage: .save role [name] | .save session [name] [--workspace|--global]"
                        )
                    )
                }
            },
            ".edit" => {
                if ctx.macro_flag {
                    bail!("Cannot perform this operation because you are in a macro")
                }
                match args {
                    Some("config") => {
                        print!("{}", ctx.edit_config()?);
                    }
                    Some("role") => {
                        let app = Arc::clone(&ctx.app.config);
                        ctx.edit_role(app.as_ref(), abort_signal.clone()).await?;
                    }
                    Some("session") => {
                        let app = Arc::clone(&ctx.app.config);
                        ctx.edit_session(app.as_ref())?;
                    }
                    Some("rag-docs") => {
                        ctx.edit_rag_docs(abort_signal.clone()).await?;
                    }
                    Some("agent-config") => {
                        let app = Arc::clone(&ctx.app.config);
                        print!("{}", ctx.edit_agent_config(app.as_ref())?);
                    }
                    Some("mcp-config") => {
                        print!("{}", ctx.edit_mcp_config()?);
                    }
                    Some(s) if s == "skill" || s.starts_with("skill ") => {
                        print!("{}", edit_skill_output(ctx, s)?);
                    }
                    _ => {
                        println!(
                            "{}",
                            ctx.render_hints(
                                "Usage: .edit <config|mcp-config|role|session|rag-docs|agent-config|skill <name>>"
                            )
                        )
                    }
                }
            }
            ".compress" => {
                let parts: Vec<&str> = args
                    .map(|v| v.split_whitespace().collect())
                    .unwrap_or_default();
                let keep_last = match parts.as_slice() {
                    ["session"] => Some(None),
                    ["session", value] => value.parse::<usize>().ok().map(Some),
                    _ => None,
                };
                match keep_last {
                    Some(keep_last) => {
                        abortable_run_with_spinner(
                            ctx.compress_session_with(keep_last),
                            "Compressing",
                            abort_signal.clone(),
                            UserInterrupt::Owned,
                        )
                        .await?;
                        hooks::fire(
                            HookEvent::SessionCompressed,
                            ctx,
                            &hooks::role_extras(ctx),
                            None,
                        );
                        println!("✓ Successfully compressed the session.");
                    }
                    None => println!(
                        "{}",
                        ctx.render_hints("Usage: .compress session [keep_last]")
                    ),
                }
            }
            ".empty" => match args {
                Some("session") => {
                    // The empty removes the session's uid directory;
                    // children still running would be writing under it.
                    if ctx.session.is_some() {
                        ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
                    }
                    ctx.empty_session()?;
                }
                _ => {
                    println!("{}", ctx.render_hints("Usage: .empty session"))
                }
            },
            ".undo" => {
                if let Some(name) = graph::active_agent_graph_name(ctx)
                    && !graph::graph_supports_sessions(&name)
                {
                    bail!("{}", graph::no_session_block_text(&name));
                }
                ctx.undo_last_exchange()?;
            }
            ".rebuild" => match args {
                Some("rag") => {
                    ctx.rebuild_rag(abort_signal.clone()).await?;
                }
                _ => {
                    println!("{}", ctx.render_hints("Usage: .rebuild rag"))
                }
            },
            ".sources" => match args {
                Some("rag") => {
                    let output = ctx.rag_sources()?;
                    println!("{output}");
                }
                _ => {
                    println!("{}", ctx.render_hints("Usage: .sources rag"))
                }
            },
            ".macro" => match split_first_arg(args) {
                Some((sub @ ("enable" | "disable"), rest)) => {
                    match rest.and_then(|v| v.split_whitespace().next()) {
                        Some(name) => ctx.macro_toggle(name, sub == "enable")?,
                        None => println!("Usage: {} {sub} <name>", ctx.render_hints(".macro")),
                    }
                }
                Some((name, extra)) => {
                    let policy = ctx.macro_policy();
                    match policy.find(name).map(|row| &row.state) {
                        Some(state) if state.is_invocable() => {
                            run_macro_from_prompt(ctx, name, extra, abort_signal.clone()).await?;
                        }
                        Some(MacroState::DisabledRuntime) => bail!(
                            r#"Macro '{name}' is disabled. Re-enable it with "{} {name}""#,
                            ctx.render_hints(".macro enable")
                        ),
                        Some(MacroState::Locked { level }) => bail!(
                            "Macro '{name}' is restricted by {} enabled_macros",
                            ctx.macro_lock_owner(*level)
                        ),
                        Some(MacroState::Invalid { reason }) => {
                            bail!("Macro '{name}' is invalid: {reason}")
                        }
                        Some(_) | None => {
                            if extra.is_none() {
                                let app = Arc::clone(&ctx.app.config);
                                ctx.new_macro(app.as_ref(), name)?;
                            } else {
                                run_macro_from_prompt(ctx, name, extra, abort_signal.clone())
                                    .await?;
                            }
                        }
                    }
                }
                None => println!(
                    "{}",
                    ctx.render_hints(
                        r#"Usage:
    .macro <name> [text]...         # Execute a macro
    .macro enable <name>            # Re-enable a runtime-disabled macro
    .macro disable <name>           # Disable a macro for the rest of this process"#
                    )
                ),
            },
            ".file" => match args {
                Some(args) => {
                    let (files, text) = split_args_text(args, cfg!(windows));
                    let input = Input::from_files_with_spinner(
                        ctx,
                        text,
                        files,
                        None,
                        abort_signal.clone(),
                    )
                    .await?;
                    ask(ctx, abort_signal.clone(), input, true).await?;
                }
                None => println!(
                    "{}",
                    ctx.render_hints(
                        r#"Usage: .file <file|dir|url|cmd|loader:resource|%%>... [-- <text>...]

.file /tmp/file.txt
.file src/ Cargo.toml -- analyze
.file https://example.com/file.txt -- summarize
.file https://example.com/image.png -- recognize text
.file `git diff` -- Generate git commit message
.file jina:https://example.com
.file %% -- translate last reply to english"#
                    )
                ),
            },
            ".continue" => {
                let LastMessage {
                    mut input, output, ..
                } = match ctx
                    .last_message
                    .as_ref()
                    .filter(|v| v.continuous && !v.output.is_empty())
                    .cloned()
                {
                    Some(v) => v,
                    None => bail!("Unable to continue the response"),
                };
                input.set_continue_output(&output);
                ask(ctx, abort_signal.clone(), input, true).await?;
            }
            ".recover" => {
                if !ctx.has_recoverable_interruption() {
                    bail!("Unable to recover: no interrupted session response to recover from");
                }
                let recovery_text = args
                    .unwrap_or("Please continue from where you left off.")
                    .to_string();
                let recovery_input = Input::from_str(ctx, &recovery_text, None)?;
                ask(ctx, abort_signal.clone(), recovery_input, false).await?;
            }
            ".regenerate" => {
                let LastMessage { mut input, .. } =
                    match ctx.last_message.as_ref().filter(|v| v.continuous).cloned() {
                        Some(v) => v,
                        None => bail!("Unable to regenerate the response"),
                    };
                let app = Arc::clone(&ctx.app.config);
                input.set_regenerate(ctx.extract_role(&app)?);
                ask(ctx, abort_signal.clone(), input, true).await?;
            }
            ".run" => {
                if graph::active_agent_graph_name(ctx).is_none() {
                    match ctx.agent.as_ref().map(|a| a.name()) {
                        Some(name) => bail!(
                            "{} only applies to graph-based agents; '{name}' is a config agent",
                            ctx.render_hints(".run")
                        ),
                        None => bail!("No agent"),
                    }
                }
                match args {
                    Some(prompt) => {
                        ctx.edit_todos(TodoState::user_turn);
                        let input = Input::from_str(ctx, prompt, None)?;
                        ask_with_branch(ctx, abort_signal.clone(), input, true, Some(Branch::Run))
                            .await?;
                    }
                    None => {
                        println!("{}", ctx.render_hints("Usage: .run <prompt>"))
                    }
                }
            }
            ".set" => match args {
                Some(args) => {
                    ctx.update(args, abort_signal).await?;
                }
                _ => {
                    println!("{}", ctx.render_hints(SET_USAGE))
                }
            },
            ".reasoning" => match args {
                Some(level) => {
                    let set_args = format!("reasoning_effort {level}");
                    ctx.update(&set_args, abort_signal).await?;
                }
                None => {
                    println!("{}", ctx.render_hints(REASONING_USAGE))
                }
            },
            ".delete" => match args {
                Some(args) => {
                    ctx.delete(args)?;
                }
                _ => {
                    println!(
                        "{}",
                        ctx.render_hints(
                            "Usage: .delete <role|session|rag|macro|skill|agent-data>"
                        )
                    )
                }
            },
            ".uninstall" => match parse_repl_uninstall(args) {
                ReplUninstallDispatch::Run(name, assume_yes) => {
                    config::uninstall_bundle(&name, assume_yes, ctx.prompter.as_ref())?
                }
                ReplUninstallDispatch::Help => {
                    println!("{}", ctx.render_hints(&repl_uninstall_help()))
                }
                ReplUninstallDispatch::Usage => {
                    println!(
                        "{}",
                        ctx.render_hints(
                            "Usage: .uninstall <bundle-name> [--yes] (see `.uninstall --help`)"
                        )
                    )
                }
            },
            ".list" => {
                let listing = list_output(ctx, args).await?;
                print!("{listing}");
            }
            ".copy" => {
                let output = ctx
                    .last_message
                    .as_ref()
                    .filter(|v| !v.output.is_empty())
                    .map(|v| v.output.clone())
                    .or_else(|| {
                        ctx.session.as_ref().and_then(|s| {
                            s.messages()
                                .iter()
                                .rev()
                                .chain(s.compressed_messages().iter().rev())
                                .find(|m| m.role == MessageRole::Assistant)
                                .and_then(|m| m.content.as_text())
                                .map(str::to_string)
                        })
                    });
                match output {
                    Some(v) if !v.is_empty() => {
                        // Under the TUI fd 1 is the turn's capture pipe,
                        // so an OSC 52 fallback written here would never
                        // reach the terminal.
                        if !crate::tui::request_copy(&v) {
                            set_text(&v).context("Failed to copy the last chat response")?;
                        }
                    }
                    _ => bail!("No chat response to copy"),
                }
            }
            ".redraw" => match args {
                None => {
                    let messages = ctx
                        .session
                        .as_ref()
                        .and_then(|session| {
                            let (compressed, active) = replay::snapshot(session);
                            replay::last_turn(&compressed, &active)
                        })
                        .or_else(|| {
                            ctx.last_message
                                .as_ref()
                                .filter(|v| !v.output.is_empty())
                                .map(replay::synthesize)
                        });
                    let Some(messages) = messages else {
                        bail!("Nothing to redraw yet");
                    };
                    let app = Arc::clone(&ctx.app.config);
                    replay::clear_viewport()?;
                    replay::render_messages(app.as_ref(), &messages)?;
                    println!("{}", dimmed_text("─── ↑ redrawn ↑ ───"));
                    println!();
                    io::stdout().flush()?;
                    emit_pause_banner(ctx);
                }
                Some("session") => {
                    let Some(session) = &ctx.session else {
                        bail!(
                            "{}",
                            ctx.render_hints(
                                "No active session to redraw (use \".redraw\" for the last conversation turn)"
                            )
                        );
                    };
                    let (compressed, active) = replay::snapshot(session);
                    if compressed.is_empty() && active.is_empty() {
                        println!("Session is empty.");
                    } else if crate::tui::active() {
                        // The transcript already holds the history as rows;
                        // replaying it would add a second copy.
                        println!("{TUI_REDRAW_SESSION_NOTE}");
                    } else {
                        let app = Arc::clone(&ctx.app.config);
                        replay::clear_viewport()?;
                        replay::render(app.as_ref(), &compressed, &active)?;
                        io::stdout().flush()?;
                        emit_pause_banner(ctx);
                    }
                }
                _ => unknown_command(ctx)?,
            },
            ".exit" => match args {
                Some("role") => {
                    ctx.exit_role()?;
                    let app = Arc::clone(&ctx.app.config);
                    ctx.bootstrap_tools(app.as_ref(), true, abort_signal.clone())
                        .await?;
                }
                Some("session") => {
                    // The node's instance id belongs to the session being exited; the
                    // session goes even when the node refuses to stop, and that refusal
                    // is reported once the exit is done.
                    let left = mesh::before_session_left(ctx).await;
                    // With nothing to settle this is a no-op, not a sweep of
                    // every job and agent the user left running.
                    if ctx.session.is_some() || ctx.child_session_root.is_some() {
                        ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
                    }
                    if ctx.agent.is_some() {
                        ctx.exit_agent_session()?;
                    } else {
                        ctx.exit_session()?;
                    }
                    let app = Arc::clone(&ctx.app.config);
                    ctx.bootstrap_tools(app.as_ref(), true, abort_signal.clone())
                        .await?;
                    left?;
                }
                Some("rag") => {
                    ctx.exit_rag()?;
                }
                Some("agent") => {
                    // The agent's session, when it holds one, goes with the agent, so the
                    // mesh is left first exactly as on `.exit session`.
                    let left = mesh::before_session_left(ctx).await;
                    // `exit_agent` settles the session's child directory
                    // before it tears the agent's children down.
                    if ctx.session.is_some() || ctx.child_session_root.is_some() {
                        ctx.cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;
                    }
                    let app = Arc::clone(&ctx.app.config);
                    ctx.exit_agent(app.as_ref())?;
                    ctx.bootstrap_tools(app.as_ref(), true, abort_signal.clone())
                        .await?;
                    left?;
                }
                Some(_) => unknown_command(ctx)?,
                None => {
                    return Ok(true);
                }
            },
            ".clear" => match args {
                Some("messages") => {
                    bail!("Use '{}' instead", ctx.render_hints(".empty session"));
                }
                Some("todo") => {
                    let config = ctx.auto_continue_config();
                    if !config.enabled {
                        bail!(
                            "Auto-continue is not enabled. Set 'auto_continue: true' in your config to enable it."
                        );
                    }
                    // `io::stdout()` for the same reason as the help usage above.
                    if ctx.todo().list().is_empty() {
                        writeln!(io::stdout(), "Todo list is already empty.")?;
                    } else {
                        ctx.edit_todos(TodoState::clear);
                        writeln!(io::stdout(), "Todo list cleared.")?;
                    }
                }
                Some("images") => {
                    println!("{}", clear_pending_images(ctx));
                }
                _ => unknown_command(ctx)?,
            },
            ".vault" => match split_first_arg(args) {
                Some(("add", name)) => {
                    if let Some(name) = name {
                        ctx.app.vault.add_secret(name, ctx.prompter.as_ref())?;
                    } else {
                        println!("{}", ctx.render_hints("Usage: .vault add <name>"));
                    }
                }
                Some(("get", name)) => {
                    if let Some(name) = name {
                        ctx.app.vault.get_secret(name, true)?;
                    } else {
                        println!("{}", ctx.render_hints("Usage: .vault get <name>"));
                    }
                }
                Some(("update", name)) => {
                    if let Some(name) = name {
                        ctx.app.vault.update_secret(name, ctx.prompter.as_ref())?;
                    } else {
                        println!("{}", ctx.render_hints("Usage: .vault update <name>"));
                    }
                }
                Some(("delete", name)) => {
                    if let Some(name) = name {
                        ctx.app.vault.delete_secret(name)?;
                    } else {
                        println!("{}", ctx.render_hints("Usage: .vault delete <name>"));
                    }
                }
                Some(("list", _)) => {
                    ctx.app.vault.list_secrets(true)?;
                }
                None | Some(_) => {
                    println!("{}", ctx.render_hints(VAULT_USAGE))
                }
            },
            ".mesh" => {
                if ctx.macro_flag {
                    bail!("Cannot perform this operation because you are in a macro")
                }
                let ran = mesh::run(ctx, abort_signal.clone(), args).await;
                mesh::record_verb_outcome(*ran.as_ref().unwrap_or(&mesh::VerbOutcome::Failed));
                ran.map_err(MeshVerbError::wrap)?;
            }
            ".runs" => {
                if ctx.macro_flag {
                    bail!("Cannot perform this operation because you are in a macro")
                }
                runs::run(args).await;
            }
            ".client" => match split_first_arg(args) {
                Some(("add", None)) => add_client(ctx, &mut |line| println!("{line}")).await?,
                Some(("remove", Some(name))) if !name.contains(char::is_whitespace) => {
                    let message =
                        remove_client(&paths::config_file(), name, Some(ctx.prompter.as_ref()))?;
                    println!("{}", ctx.render_hints(&message));
                }
                _ => println!("{}", ctx.render_hints(CLIENT_USAGE)),
            },
            _ => {
                let name = cmd.strip_prefix('.').unwrap_or(&cmd);
                let policy = ctx.macro_policy();
                match policy.find(name).map(|row| &row.state) {
                    Some(MacroState::Enabled) => {
                        run_macro_from_prompt(ctx, name, args, abort_signal.clone()).await?;
                    }
                    Some(MacroState::DisabledRuntime) => bail!(
                        r#"Macro '{name}' is disabled. Re-enable it with "{} {name}""#,
                        ctx.render_hints(".macro enable")
                    ),
                    Some(MacroState::Locked { level }) => bail!(
                        "Macro '{name}' is restricted by {} enabled_macros",
                        ctx.macro_lock_owner(*level)
                    ),
                    Some(MacroState::Invalid { reason }) => {
                        bail!("Macro '{name}' is invalid: {reason}")
                    }
                    _ => unknown_command(ctx)?,
                }
            }
        },
        None => {
            if let Some(cmd) = try_extract_shell_command(line) {
                handle_shell_passthrough(cmd, &abort_signal).await?;
            } else if let Some(route) = route_image_line(ctx, line) {
                handle_image_route(ctx, abort_signal.clone(), route).await?;
            } else {
                ctx.edit_todos(TodoState::user_turn);
                let input = Input::from_str(ctx, line, None)?;
                ask(ctx, abort_signal.clone(), input, true).await?;
            }
        }
    }

    if !ctx.macro_flag {
        println!();
    }

    Ok(false)
}

fn mcp_add_outcome_message(name: &str, outcome: &mcp::manage::AddOutcome) -> String {
    match outcome {
        mcp::manage::AddOutcome::Added(path) => format!(
            "✓ Added MCP server '{name}' to {}\nRestart coyote to load it.",
            path.display()
        ),
        mcp::manage::AddOutcome::Declined => {
            "Aborted. Use --force to overwrite without prompting.".to_string()
        }
    }
}

fn mcp_auth_server_spec(ctx: &RequestContext, server_name: &str) -> Result<mcp::McpServer> {
    let mcp_config = ctx.app.mcp_config.as_ref();
    if let Some(spec) = mcp_config.and_then(|c| c.mcp_servers.get(server_name)) {
        return Ok(spec.clone());
    }
    if let Some(secrets) = mcp_config.and_then(|c| c.blocked.get(server_name)) {
        bail!("{}", ctx.mcp_missing_secrets_message(server_name, secrets));
    }
    bail!("MCP server '{}' not found in mcp.json.", server_name)
}

enum Transport {
    Quiet,
    Streaming,
    Plain,
}

/// The route classifier's detached call prints nothing; every other call
/// keeps the REPL's streaming/plain split.
fn select_transport(input: &Input) -> Transport {
    if input.role().name() == graph::route::ROUTE_ROLE_NAME {
        Transport::Quiet
    } else if input.stream() {
        Transport::Streaming
    } else {
        Transport::Plain
    }
}

/// One model call as the REPL makes it: build the client, run the
/// before-hook, then the transport `select_transport` picks. The same
/// runner serves the route classifier and the turn's own completion, so a
/// test can drive a whole turn with a canned closure. A `create_client`
/// or `guard_images` failure is wrapped in `PreflightError`: nothing was
/// sent, so neither the compress-and-retry nor the INTERRUPTED bookkeeping
/// applies to it.
pub(crate) fn repl_completion_runner()
-> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
{
    repl_completion_runner_with(repl_transport)
}

fn repl_transport<'a>(
    input: &'a Input,
    client: &'a dyn Client,
    ctx: &'a mut RequestContext,
    abort: AbortSignal,
) -> CompletionFuture<'a> {
    Box::pin(async move {
        match select_transport(input) {
            Transport::Quiet => {
                call_chat_completions_streaming_quiet(input, client, ctx, abort).await
            }
            Transport::Streaming => {
                call_chat_completions_streaming(input, client, ctx, abort).await
            }
            Transport::Plain => call_chat_completions(input, true, false, client, ctx, abort).await,
        }
    })
}

/// The REPL runner over `transport`. A native-format rejection is retried
/// once without the format, on the same client. The before-hook runs once
/// per runner invocation and not again before that format-less retry.
fn repl_completion_runner_with<T>(
    transport: T,
) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
where
    T: for<'b> Fn(
            &'b Input,
            &'b dyn Client,
            &'b mut RequestContext,
            AbortSignal,
        ) -> CompletionFuture<'b>
        + Send
        + Sync
        + 'static,
{
    let transport = Arc::new(transport);
    move |input, ctx, abort| {
        let transport = Arc::clone(&transport);
        Box::pin(async move {
            let client = input
                .create_client()
                .map_err(|err| anyhow::Error::new(PreflightError(err)))?;
            input
                .guard_images()
                .map_err(|err| anyhow::Error::new(PreflightError(err)))?;
            ctx.before_chat_completion(input)?;
            with_native_format_fallback(input, client.as_ref(), ctx, |i, cl, c| {
                transport(i, cl, c, abort.clone())
            })
            .await
        })
    }
}

pub(crate) async fn ask(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    input: Input,
    with_embeddings: bool,
) -> Result<()> {
    ask_with_branch(ctx, abort_signal, input, with_embeddings, None).await
}

/// The turn a break from the idle driver opens. A draft the owner has started holds
/// back every steer ready now and opens none; an empty prompt claims the newest, and
/// the draft that held steers back is gone, so they are held back no more.
fn steer_turn_at_break(
    ctx: &RequestContext,
    draft: &str,
    deferred: &DeferredSteers,
) -> Option<SteerTurn> {
    let now = SystemTime::now();
    if !draft.is_empty() {
        deferred.defer_claimable(ctx, now);
        return None;
    }
    deferred.clear();
    begin_steer_turn(ctx, now)
}

/// The line a steer turn opens with in place of the owner's `You:` prompt.
fn steer_turn_banner(turn: &SteerTurn) -> String {
    dimmed_text(&turn.header)
}

pub(crate) fn provider_refusal(err: &anyhow::Error) -> Option<&ProviderRefusal> {
    err.chain()
        .find_map(|c| c.downcast_ref::<ProviderRefusal>())
}

/// A turn the provider refused shows one plain line instead of the error chain.
fn render_turn_error(err: anyhow::Error, prefix: CommandPrefix) {
    match provider_refusal_line(&err) {
        Some(line) => eprintln!("{}", prefix.render_hints(&line)),
        None => render_command_error(err, prefix),
    }
}

fn provider_refusal_line(err: &anyhow::Error) -> Option<String> {
    provider_refusal(err).map(|refusal| {
        format!(
            "The model declined to answer (provider refusal: {}). Rephrase the request or switch with .model <name>.",
            refusal_category_label(refusal.category.as_deref())
        )
    })
}

/// `forced` bypasses the route classifier on a graph agent with a session
/// block; `None` lets the classifier decide.
async fn ask_with_branch(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    input: Input,
    with_embeddings: bool,
    forced: Option<Branch>,
) -> Result<()> {
    ask_with_branch_with_runner(
        ctx,
        abort_signal,
        input,
        with_embeddings,
        forced,
        &mut repl_completion_runner(),
    )
    .await
}

pub(crate) async fn ask_with_branch_with_runner(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    input: Input,
    with_embeddings: bool,
    forced: Option<Branch>,
    runner: &mut CompletionRunner<'_>,
) -> Result<()> {
    restore_graph_agent_if_left_swapped_in(ctx);
    let bracket = TurnBracket::enter(ctx);
    let mut driver = TurnDriver {
        runner,
        mode: TurnMode::Repl,
    };
    let result = ask_inner(
        ctx,
        abort_signal.clone(),
        input,
        with_embeddings,
        forced,
        &mut driver,
    )
    .await;
    bracket.finish(ctx, &abort_signal, result)
}

/// The REPL cannot hand undone images back, because `.file` places images
/// after the text rather than at the placeholders, so it drops them and
/// their placeholders from the prefilled line.
fn take_undo_prefill(ctx: &mut RequestContext) -> Option<String> {
    let images = std::mem::take(&mut ctx.pending_prefill_images);
    ctx.pending_prefill
        .take()
        .map(|text| strip_recorded_placeholders(&text, images.len()))
}

/// Puts the graph agent back in the agent slot when a chat agent is somehow
/// still swapped in from an earlier turn, with a warning. Runs before the
/// turn's `turn.started` so every event of the turn, that one included,
/// names the graph agent.
fn restore_graph_agent_if_left_swapped_in(ctx: &mut RequestContext) {
    if ctx.delegate.as_ref().is_none_or(|d| d.parked.is_none()) {
        return;
    }
    let chat_agent = ctx
        .agent
        .as_ref()
        .map(|a| a.name().to_string())
        .unwrap_or_default();
    let graph_agent = ctx
        .delegate
        .as_ref()
        .map(|d| d.agent.name().to_string())
        .unwrap_or_default();
    warn!(
        "Chat agent '{chat_agent}' was still swapped in for graph agent '{graph_agent}' at the start of a turn; restoring the graph agent"
    );
    ctx.leave_delegate_turn();
}

/// Runs the turn and puts the graph agent back in the agent slot on every
/// way out: a delegated chat turn swaps the block's `chat.agent` in inside
/// `run_graph_turn` and relies on this single exit to swap it out.
async fn ask_inner(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    input: Input,
    with_embeddings: bool,
    forced: Option<Branch>,
    driver: &mut TurnDriver<'_>,
) -> Result<()> {
    let result = driver
        .run_turn(ctx, abort_signal, input, with_embeddings, forced)
        .await
        // The outcome is not needed here: the REPL derives interrupt state
        // from `abort_signal` via `TurnBracket::finish`.
        .map(|_| ());
    ctx.leave_delegate_turn();
    result
}

/// Returns whether any background task was still running and got cancelled.
pub(crate) fn latch_prompt_interrupt(
    abort_signal: &AbortSignal,
    supervisor: &RwLock<Supervisor>,
) -> bool {
    let supervisor = supervisor.read();
    let had_active_tasks = supervisor.has_active_tasks();
    if had_active_tasks {
        abort_signal.set_ctrlc();
    }
    supervisor.cancel_recursive();
    had_active_tasks
}

/// A macro run from the prompt (`.macro <name>`, or the macro's own name as a command).
/// Its steps run under the macro flag, so a `.session` or `.agent` step does not join
/// by itself; once the macro is done and the flag is back to the REPL's, a session it
/// left entered joins by the usual gate. The one-shot `--macro` run reaches
/// `macro_execute` from main.rs, never through here, so it keeps never joining. A
/// failed step still joins the session the earlier steps entered, and is then reported.
async fn run_macro_from_prompt(
    ctx: &mut RequestContext,
    name: &str,
    args: Option<&str>,
    abort_signal: AbortSignal,
) -> Result<()> {
    // macro_execute recurses back into run_repl_command; boxing here keeps its future
    // out of that already-huge state machine.
    let result = Box::pin(macro_execute(ctx, name, args, abort_signal)).await;
    mesh::after_session_entered(ctx).await;
    result
}

pub(crate) fn unknown_command(ctx: &RequestContext) -> Result<()> {
    bail!(
        "{}",
        ctx.render_hints(r#"Unknown command. Type ".help" for additional help."#)
    );
}

/// What `.info [args]` prints.
pub(crate) async fn info_output(ctx: &RequestContext, args: Option<&str>) -> Result<String> {
    match args {
        Some("role") => ctx.role_info(),
        Some("session") => ctx.session_info(&ctx.app.config),
        Some("rag") => ctx.rag_info(),
        Some("agent") => ctx.agent_info(),
        Some("tools") => ctx.tools_info(),
        Some("todo") => ctx.todo_info(),
        Some(arg) if arg.starts_with("mcp-server") => {
            let mut parts = arg.splitn(2, char::is_whitespace);
            parts.next();
            let name = parts.next().map(str::trim).unwrap_or("");
            if name.is_empty() {
                bail!("{}", ctx.render_hints("Usage: .info mcp-server <server>"));
            }
            ctx.mcp_server_info(name).await
        }
        Some(_) => unknown_command(ctx).map(|()| String::new()),
        None => ctx.sysinfo(&ctx.app.config),
    }
}

/// What `.list [kind]` prints.
pub(crate) async fn list_output(ctx: &RequestContext, args: Option<&str>) -> Result<String> {
    match args.map(str::trim) {
        Some("prompts") => Ok(ctx.mcp_prompts_listing().await),
        Some("todo") => ctx.todo_markdown(),
        Some("runs") => runs::list_output(None).await,
        Some(kind) if kind.starts_with("runs ") => {
            runs::list_output(Some(kind["runs ".len()..].trim())).await
        }
        Some(kind) => ctx.assets_listing(kind),
        None => Ok(format!(
            "{}\n",
            ctx.render_hints(
                "Usage: .list <roles|sessions|agents|rags|macros|skills|prompts|tools|mcp-servers|bundles|todo|runs [GROUP]>"
            )
        )),
    }
}

/// What `.edit skill [name]` prints, `args` starting at `skill`. Unlike
/// `.skill <name>` it never creates the skill.
pub(crate) fn edit_skill_output(ctx: &RequestContext, args: &str) -> Result<String> {
    let name = args.strip_prefix("skill").unwrap_or("").trim();
    if name.is_empty() {
        return Ok(format!(
            "{}\n",
            ctx.render_hints("Usage: .edit skill <name>")
        ));
    }
    if let Err(e) = paths::validate_skill_name(name) {
        bail!(e);
    }
    if !paths::has_skill(name) {
        bail!(
            "Skill '{name}' is not installed (expected at {})",
            paths::skill_file(name).display()
        );
    }
    ctx.upsert_skill(&ctx.app.config, name)
}

#[derive(Debug, PartialEq)]
enum ReplInstallDispatch<'a> {
    Builtins(AssetCategory),
    Unified(&'a str),
    Help,
    Usage,
}

fn parse_repl_install(args: Option<&str>) -> ReplInstallDispatch<'_> {
    let trimmed = args.map(str::trim).unwrap_or("");
    if trimmed
        .split_whitespace()
        .any(|token| token == "--help" || token == "-h")
    {
        return ReplInstallDispatch::Help;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    match parts.next() {
        Some(name) if !name.is_empty() => {
            let rest = parts.next().map(str::trim).unwrap_or("");
            match AssetCategory::parse(name) {
                Some(category) if rest.is_empty() => ReplInstallDispatch::Builtins(category),
                Some(_) => ReplInstallDispatch::Usage,
                None => ReplInstallDispatch::Unified(trimmed),
            }
        }
        _ => ReplInstallDispatch::Usage,
    }
}

fn repl_install_help() -> String {
    format!(
        r#"Install built-in assets, install a bundle from a Git source, or update an installed bundle.

Usage:
  .install <category>                  Reinstall built-in assets ({categories})
  .install <owner/repo>[#ref]          Install a bundle from {default_host} (change the host with --git-host)
  .install <git-url>[#ref]             Install a bundle from any Git URL, scp-style path, or local path
  .install <installed-bundle>[#ref]    Update an installed bundle from its recorded source

Flags:
  --git-host <host>   Host the <owner/repo> shorthand expands against (default {default_host})
  --filter <cat>      Restrict a remote install to one category ({filters})
  --force             Overwrite all conflicts without prompting (remote installs only)

Suffix #<ref> to pin a branch, tag, or commit. List installed bundles with
`.list bundles`; remove one with `.uninstall <name>`."#,
        categories = AssetCategory::NAMES.join("|"),
        default_host = config::DEFAULT_GIT_HOST,
        filters = config::InstallFilter::NAMES.join("|"),
    )
}

fn repl_uninstall_help() -> String {
    r#"Remove an installed bundle: delete the files it owns and the mcp.json entries it added.

Usage:
  .uninstall <bundle-name> [--yes]

Flags:
  --yes, -y   Skip the confirmation prompt

Files you modified after install are prompted for individually and kept by
default; --yes never deletes modified files. List installed bundles with
`.list bundles`."#
        .to_string()
}

#[derive(Debug, PartialEq)]
enum ReplUninstallDispatch {
    Run(String, bool),
    Help,
    Usage,
}

fn parse_repl_uninstall(args: Option<&str>) -> ReplUninstallDispatch {
    let mut assume_yes = false;
    let mut names = Vec::new();
    for token in args.unwrap_or("").split_whitespace() {
        match token {
            "--help" | "-h" => return ReplUninstallDispatch::Help,
            "--yes" | "-y" => assume_yes = true,
            other if other.starts_with('-') => return ReplUninstallDispatch::Usage,
            other => names.push(other),
        }
    }
    match names.as_slice() {
        [name] => ReplUninstallDispatch::Run(name.to_string(), assume_yes),
        _ => ReplUninstallDispatch::Usage,
    }
}

fn repl_save_session_help() -> String {
    format!(
        r#"Save the current session to a file.

Usage:
  .save session [name] [--workspace|--global]

Flags:
  --workspace   Save under {}/ in the current workspace
  --global      Save under the global config dir

Without a flag the session is re-saved wherever it currently lives; a brand-new
session lives in the global scope. Re-homing a session never deletes the old file."#,
        paths::workspace_config_dir_name()
    )
}

#[derive(Debug, PartialEq)]
enum ReplSaveSessionDispatch {
    Run {
        name: Option<String>,
        scope: Option<SessionScope>,
    },
    Help,
    Conflict,
    Usage,
}

fn parse_repl_save_session(args: Option<&str>) -> ReplSaveSessionDispatch {
    let tokens: Vec<&str> = args.unwrap_or("").split_whitespace().collect();
    if tokens
        .iter()
        .any(|token| *token == "--help" || *token == "-h")
    {
        return ReplSaveSessionDispatch::Help;
    }
    let mut scope = None;
    let mut names = Vec::new();
    for token in tokens {
        let requested = match token {
            "--workspace" => SessionScope::Workspace,
            "--global" => SessionScope::Global,
            other if other.starts_with('-') => return ReplSaveSessionDispatch::Usage,
            other => {
                names.push(other);
                continue;
            }
        };
        if scope.is_some_and(|current| current != requested) {
            return ReplSaveSessionDispatch::Conflict;
        }
        scope = Some(requested);
    }
    let name = (!names.is_empty()).then(|| names.join(" "));
    ReplSaveSessionDispatch::Run { name, scope }
}

pub fn builtin_command_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = REPL_COMMANDS
        .iter()
        .filter_map(|cmd| cmd.name.split_whitespace().next())
        .filter_map(|name| name.strip_prefix('.'))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

#[cfg(test)]
pub(crate) fn repl_command_names() -> impl Iterator<Item = &'static str> {
    REPL_COMMANDS.iter().map(ReplCommand::name)
}

/// Whether the command named exactly `name` in the help table may run under
/// `flags`; `false` for a name the table does not list.
pub(crate) fn command_allowed(name: &str, flags: StateFlags) -> bool {
    REPL_COMMANDS
        .iter()
        .find(|cmd| cmd.name == name)
        .is_some_and(|cmd| cmd.is_valid(flags))
}

fn dump_repl_help(prefix: CommandPrefix) {
    println!("{}", repl_help_text(prefix));
}

pub(crate) fn repl_help_text(prefix: CommandPrefix) -> String {
    help_text_for(prefix, crate::tui::active())
}

/// The help text, with the TUI-only guidance when `tui` is set.
fn help_text_for(prefix: CommandPrefix, tui: bool) -> String {
    let head = REPL_COMMANDS
        .iter()
        .map(|cmd| format!("{:<24} {}", cmd.name, cmd.description))
        .collect::<Vec<String>>()
        .join("\n");
    let suspend = if tui {
        "\nFor an interactive program in the TUI, press Ctrl+Z to suspend to your shell."
    } else {
        ""
    };
    let text = format!(
        r###"{head}
{:<24} Run a shell command (Ctrl+C interrupts; in the TUI the output shows in the transcript){suspend}

Custom commands (macros): macros are coyote's custom commands. An enabled
macro <name> runs top-level as .<name> [args...], equivalent to ".macro <name>".
List them with ".list macros"; toggle them with ".macro enable|disable <name>".

Type ::: to start multi-line editing, type ::: to finish it.
Press Ctrl+O to open an editor for editing the input buffer.
Press Ctrl+L to clear the screen; type ".redraw" to clear it and bring the last conversation turn back.
Press Ctrl+C while the model is working to interrupt the turn; in a session, press it again at the idle prompt to cancel background work it left running (without a session, the first press cancels it). Press Ctrl+D to exit the REPL."###,
        "!<command>",
    );
    prefix.render_hints(&text).into_owned()
}

pub(crate) fn parse_command(
    line: &str,
    prefix: CommandPrefix,
) -> Option<(Cow<'_, str>, Option<&str>)> {
    match COMMAND_RE.captures(line) {
        Ok(Some(captures)) => {
            let cmd = prefix.normalize(captures.get(1)?.as_str())?;
            let args = line[captures[0].len()..].trim();
            let args = if args.is_empty() { None } else { Some(args) };
            Some((cmd, args))
        }
        _ => None,
    }
}

/// The text inside a `::: ... :::` multi-line fence, or the line itself
/// when it has none. Every surface classifies a submitted line through
/// this, so a fenced command runs and is shown as a command everywhere.
pub(crate) fn unfence(line: &str) -> &str {
    match MULTILINE_RE.captures(line) {
        Ok(Some(captures)) => captures.get(1).map_or(line, |text| text.as_str()),
        _ => line,
    }
}

/// The command token the REPL would dispatch on for `line`, after
/// unwrapping a `:::` multiline fence; `None` when the line is not a
/// command.
pub(crate) fn command_head(line: &str, prefix: CommandPrefix) -> Option<Cow<'_, str>> {
    parse_command(unfence(line), prefix).map(|(cmd, _)| cmd)
}

/// Whether a submitted line, fence stripped, is a command rather than a
/// message for the model: a `.command` or a `!shell` passthrough, the two
/// arms the dispatcher below handles itself.
pub(crate) fn is_command(line: &str, prefix: CommandPrefix) -> bool {
    let line = unfence(line);
    parse_command(line, prefix).is_some() || try_extract_shell_command(line).is_some()
}

/// Whether a submitted line, fence stripped, is a `!shell` passthrough.
pub(crate) fn is_shell_line(line: &str) -> bool {
    try_extract_shell_command(unfence(line)).is_some()
}

fn try_extract_shell_command(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('!')?;
    Some(rest.trim_start())
}

#[expect(
    clippy::disallowed_methods,
    reason = "outside the TUI the shell runs on the terminal through run_command"
)]
async fn handle_shell_passthrough(cmd: &str, abort_signal: &AbortSignal) -> Result<()> {
    if cmd.is_empty() {
        eprintln!("Usage: !<command>");
        return Ok(());
    }

    // While a TUI turn captures the standard outputs, the output goes
    // into the transcript and the command gets no terminal; without the
    // capture the terminal is lent as for any other command.
    let status = if crate::tui::output_captured() {
        run_shell_captured(cmd, abort_signal).await?
    } else {
        run_command(&SHELL.cmd, &[&SHELL.arg, cmd], None)?
    };
    if status != 0 {
        eprintln!("[exit {status}]");
    }

    Ok(())
}

/// `.client add`. The session keeps the clients it loaded; the new one is
/// picked up on the next start.
async fn add_client(ctx: &RequestContext, notice: &mut (dyn FnMut(&str) + Send)) -> Result<()> {
    let config_path = paths::config_file();
    match add_client_dispatch(&config_path) {
        AddClientDispatch::Refuse => bail!(SANDBOX_REFUSAL),
        // Creating the file is the first-run wizard, which draws straight on
        // the terminal, so it is left to the CLI.
        AddClientDispatch::FirstRun => bail!(
            "There is no config file at {}; run `coyote --add-client` to create one",
            config_path.display()
        ),
        AddClientDispatch::AddClient => {}
    }
    let added = add_client_interactive(
        &config_path,
        &ctx.app.vault,
        ctx.prompter.as_ref(),
        &ctx.app.config.clients,
        notice,
    )
    .await?;
    notice(&ctx.render_hints(&added_client_message(&added, &config_path)));
    Ok(())
}

fn split_first_arg(args: Option<&str>) -> Option<(&str, Option<&str>)> {
    args.map(|v| match v.split_once(' ') {
        Some((subcmd, args)) => (subcmd, Some(args.trim())),
        None => (v, None),
    })
}

/// The usage `.<cmd> help` prints. A role, session, RAG, agent, model or
/// skill named 'help' that the command's own lookup would find wins, so the
/// line runs the command on it instead.
fn help_usage(ctx: &RequestContext, cmd: &str, args: Option<&str>) -> Option<&'static str> {
    const HELP: &str = "help";
    if args != Some(HELP) || has_named_entity(ctx, cmd, HELP) {
        return None;
    }
    match cmd {
        ".mcp" => Some(MCP_USAGE),
        ".tool" => Some(TOOL_USAGE),
        ".vault" => Some(VAULT_USAGE),
        ".client" => Some(CLIENT_USAGE),
        ".role" => Some(ROLE_USAGE),
        ".skill" => Some(SKILL_USAGE),
        ".session" => Some(SESSION_USAGE),
        ".rag" => Some(RAG_USAGE),
        ".agent" => Some(AGENT_USAGE),
        ".model" => Some(MODEL_USAGE),
        _ => None,
    }
}

/// Whether `cmd`, given `name`, would find an existing entity by the same
/// lookup its dispatch arm uses rather than create one or fail.
fn has_named_entity(ctx: &RequestContext, cmd: &str, name: &str) -> bool {
    match cmd {
        ".role" => paths::has_role(name),
        ".skill" => paths::has_skill(name),
        ".session" => ctx.resolve_session_file(name).0.exists(),
        ".rag" => ctx.rag_file(name).exists(),
        ".agent" => config::list_agents_with_descriptions()
            .iter()
            .any(|(agent, _)| agent == name),
        ".model" => Model::retrieve_model(&ctx.app.config, name, ModelType::Chat).is_ok(),
        _ => false,
    }
}

fn parse_prompt_call_args(words: &[String]) -> Result<HashMap<String, String>> {
    let mut args = HashMap::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            bail!("Invalid prompt argument '{word}': arguments must be key=value pairs");
        };
        args.insert(key.to_string(), unquote_prompt_value(value).to_string());
    }
    Ok(args)
}

fn unquote_prompt_value(value: &str) -> &str {
    let quoted = value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')));
    if quoted {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn prompt_arg_inquire_label(server: &str, prompt: &str, arg: &str) -> String {
    format!(
        "Prompt '{}' on '{}' requires '{}':",
        sanitize_display_text(prompt),
        sanitize_display_text(server),
        sanitize_display_text(arg)
    )
}

/// Asks for each required argument the `.prompt` call left out, one
/// Input question per key in the order the prompt declares them.
fn prompt_missing_args(
    ctx: &RequestContext,
    server: &str,
    prompt: &str,
    missing: Vec<String>,
) -> Result<Vec<(String, String)>> {
    missing
        .into_iter()
        .map(|key| {
            let value = ctx
                .prompt(ctx.prompt_request(
                    PromptAction::Input,
                    prompt_arg_inquire_label(server, prompt, &key),
                    Vec::new(),
                    None,
                ))?
                .into_text()
                .with_context(|| format!("Failed to read prompt argument '{key}'"))?;
            Ok((key, value))
        })
        .collect()
}

/// `word` without one pair of single or double quotes around it.
pub(crate) fn unquote_word(word: &str) -> &str {
    if ((word.starts_with('"') && word.ends_with('"'))
        || (word.starts_with('\'') && word.ends_with('\'')))
        && word.len() >= 2
    {
        &word[1..word.len() - 1]
    } else {
        word
    }
}

pub fn split_args_text(line: &str, is_win: bool) -> (Vec<String>, &str) {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut unbalance: Option<char> = None;
    let mut prev_char: Option<char> = None;
    let mut text_starts_at = None;
    let chars: Vec<(usize, char)> = line.char_indices().collect();

    for (i, &(offset, char)) in chars.iter().enumerate() {
        match unbalance {
            Some(ub_char) if ub_char == char => {
                word.push(char);
                unbalance = None;
            }
            Some(_) => {
                word.push(char);
            }
            None => match char {
                ' ' | '\t' | '\r' | '\n' => {
                    if char == '\r' && chars.get(i + 1).map(|&(_, c)| c) == Some('\n') {
                        continue;
                    }
                    if let Some('\\') = prev_char.filter(|_| !is_win) {
                        word.push(char);
                    } else if !word.is_empty() {
                        if word == "--" {
                            word.clear();
                            text_starts_at = Some(offset + 1);
                            break;
                        }
                        words.push(unquote_word(&word).to_string());
                        word.clear();
                    }
                }
                '\'' | '"' | '`' => {
                    word.push(char);
                    unbalance = Some(char);
                }
                '\\' => {
                    if is_win || prev_char.map(|c| c == '\\').unwrap_or_default() {
                        word.push(char);
                    }
                }
                _ => {
                    word.push(char);
                }
            },
        }
        prev_char = Some(char);
    }

    if !word.is_empty() && word != "--" {
        words.push(unquote_word(&word).to_string());
    }
    let text = match text_starts_at {
        Some(start) => &line[start..],
        None => "",
    };

    (words, text)
}

/// Terminals deliver a dragged or pasted file as its path text, so a plain
/// line can carry images without any command.
#[derive(Debug, PartialEq)]
enum PlainLineRoute {
    QueueImages {
        paths: Vec<String>,
        ignored: usize,
    },
    Send {
        text: String,
        images: Vec<String>,
        notice: Option<String>,
    },
    Refuse(String),
}

fn route_image_line(ctx: &RequestContext, line: &str) -> Option<PlainLineRoute> {
    let cwd = env::current_dir().unwrap_or_default();
    let tokens = image_detection_tokens(line);
    let mut dragged = Vec::new();
    let mut overflowed = Vec::new();
    let mut has_text = false;
    let mut start = 0;
    while start < tokens.len() {
        match longest_image_run_at(&tokens, start, &cwd) {
            Some((len, path)) => {
                let span = tokens[start].span.start..tokens[start + len - 1].span.end;
                if dragged.len() < MAX_IMAGES_PER_LINE {
                    dragged.push(InlineImage {
                        span,
                        keep_text: true,
                        path,
                    });
                } else {
                    overflowed.push(span);
                }
                start += len;
            }
            None => {
                has_text = true;
                start += 1;
            }
        }
    }
    let overflow = overflowed.len();

    if !dragged.is_empty() && !has_text {
        return Some(PlainLineRoute::QueueImages {
            paths: dragged.into_iter().map(|image| image.path).collect(),
            ignored: overflow,
        });
    }
    dragged.extend(pasted_placeholders(line, &ctx.pasted_images));
    let inline = without_overlaps(dragged, &overflowed);
    let dragged: Vec<&InlineImage> = inline.iter().filter(|image| image.keep_text).collect();
    let has_placeholders = dragged.len() < inline.len();
    let model = ctx.current_model();
    if (!ctx.pending_images.is_empty() || has_placeholders) && !model.supports_vision() {
        return Some(PlainLineRoute::Refuse(format!(
            "{}{}",
            vision_unsupported_message(model),
            pasted_images_discarded(ctx)
        )));
    }
    if inline.is_empty() && ctx.pending_images.is_empty() {
        return None;
    }
    if !dragged.is_empty() && !model.supports_vision() {
        return Some(PlainLineRoute::Send {
            text: strip_image_slots(line),
            images: Vec::new(),
            notice: Some(format!(
                "Images not attached: the model '{}' does not accept images.",
                model.id()
            )),
        });
    }
    let notice = (!dragged.is_empty()).then(|| {
        let paths: Vec<String> = dragged.iter().map(|image| image.path.clone()).collect();
        let mut notice = format!(
            "Attached {} image(s): {}",
            paths.len(),
            image_file_names(&paths)
        );
        if overflow > 0 {
            notice.push_str(&format!(
                "; {overflow} more image path(s) left as text (at most {MAX_IMAGES_PER_LINE} per line)"
            ));
        }
        notice
    });
    let (text, images) = build_canonical_image_text(line, &ctx.pending_images, &inline);
    Some(PlainLineRoute::Send {
        text,
        images,
        notice,
    })
}

/// An image placed inside the line: a dragged path, whose text stays in the
/// message, or a pasted placeholder, which the marker replaces.
#[derive(Debug)]
struct InlineImage {
    span: Range<usize>,
    keep_text: bool,
    path: String,
}

/// Finds the `[Image #N]` placeholders that name a pasted image. A number
/// with no pasted image stays as text.
fn pasted_placeholders(line: &str, pasted: &[String]) -> Vec<InlineImage> {
    recorded_placeholder_indices(line, pasted.len())
        .map(|(span, index)| InlineImage {
            span,
            keep_text: false,
            path: pasted[index].clone(),
        })
        .collect()
}

/// Orders the inline images by where they start in the line. Of two that
/// overlap, the one starting first is kept; on a tie the dragged path wins,
/// so a placeholder inside a file name stays part of the path. The
/// `left_as_text` spans, image paths past the per-line limit, take part as
/// dragged paths do but attach nothing.
fn without_overlaps(images: Vec<InlineImage>, left_as_text: &[Range<usize>]) -> Vec<InlineImage> {
    let mut spans: Vec<(Range<usize>, Option<InlineImage>)> = left_as_text
        .iter()
        .map(|span| (span.clone(), None))
        .chain(
            images
                .into_iter()
                .map(|image| (image.span.clone(), Some(image))),
        )
        .collect();
    spans.sort_by_key(|(span, _)| span.start);
    let mut kept = Vec::with_capacity(spans.len());
    let mut kept_end = 0;
    for (span, image) in spans {
        if kept_end <= span.start {
            kept_end = span.end;
            kept.extend(image);
        }
    }
    kept
}

fn pasted_images_discarded(ctx: &RequestContext) -> &'static str {
    if ctx.pasted_images.is_empty() {
        ""
    } else {
        " Pasted images were discarded; paste them again after fixing this."
    }
}

/// Marks each image's position with an `IMAGE_SLOT`, which
/// `Input::message_content` splits on: queued images lead the message, then
/// each inline image follows its place in the line. Slots typed into the
/// line are dropped so only these positions count.
/// Returns the text and the images in slot order.
fn build_canonical_image_text(
    line: &str,
    queued: &[String],
    inline: &[InlineImage],
) -> (String, Vec<String>) {
    let copy = |text: &mut String, segment: &str| text.push_str(&strip_image_slots(segment));
    let mut images = queued.to_vec();
    let mut text: String = queued.iter().map(|_| format!("{IMAGE_SLOT} ")).collect();
    let mut copied = 0;
    for image in inline {
        copy(&mut text, &line[copied..image.span.start]);
        if image.keep_text {
            copy(&mut text, &line[image.span.clone()]);
            text.push(' ');
        }
        images.push(image.path.clone());
        text.push(IMAGE_SLOT);
        copied = image.span.end;
    }
    copy(&mut text, &line[copied..]);
    (text, images)
}

fn starts_with_image_path(line: &str) -> bool {
    let cwd = env::current_dir().unwrap_or_default();
    longest_image_run_at(&image_detection_tokens(line), 0, &cwd).is_some()
}

/// Finds the longest run of tokens from `start` that names an image, joining
/// the tokens with single spaces, because some terminals drop a path with
/// its spaces unescaped. Returns the run length and the resolved path. Only
/// runs ending in an image extension touch the file system.
fn longest_image_run_at(tokens: &[LineToken], start: usize, cwd: &Path) -> Option<(usize, String)> {
    let longest = (tokens.len() - start.min(tokens.len())).min(MAX_IMAGE_RUN_TOKENS);
    (1..=longest).rev().find_map(|len| {
        let run = tokens[start..start + len]
            .iter()
            .map(|token| token.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !is_supported_image_path(&run) {
            return None;
        }
        resolve_image_token(&run, cwd).map(|path| (len, path))
    })
}

/// A token's unquoted text and the bytes of the line it was read from.
#[derive(Debug, PartialEq)]
struct LineToken {
    text: String,
    span: Range<usize>,
}

fn is_token_separator(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// Splits a pasted line the way a terminal quotes a dropped file: a quote
/// only opens a span at the start of a token, so apostrophes inside words
/// stay literal. Outside Windows a backslash makes the next character
/// literal, as terminals escape spaces, parentheses and quotes in dropped
/// paths. Only ASCII whitespace separates tokens because file names such as
/// macOS screenshots contain U+202F, which terminals do not escape.
fn image_detection_tokens(line: &str) -> Vec<LineToken> {
    let mut tokens = Vec::new();
    let mut chars = line.char_indices().peekable();
    loop {
        while chars.next_if(|&(_, c)| is_token_separator(c)).is_some() {}
        let Some((start, first)) = chars.next() else {
            break;
        };
        let mut text = String::new();
        let mut end = start + first.len_utf8();
        if matches!(first, '\'' | '"' | '`') {
            for (at, c) in chars.by_ref() {
                end = at + c.len_utf8();
                if c == first {
                    break;
                }
                text.push(c);
            }
        } else {
            let mut c = first;
            loop {
                let escaped = if !cfg!(windows) && c == '\\' {
                    chars.next()
                } else {
                    None
                };
                if let Some((at, escaped)) = escaped {
                    end = at + escaped.len_utf8();
                }
                text.push(escaped.map_or(c, |(_, escaped)| escaped));
                match chars.next_if(|&(_, c)| !is_token_separator(c)) {
                    Some((at, next)) => {
                        c = next;
                        end = at + next.len_utf8();
                    }
                    None => break,
                }
            }
        }
        tokens.push(LineToken {
            text,
            span: start..end,
        });
    }
    tokens
}

/// Returns the absolute path when `token` names an existing image file,
/// accepting the `file://` URLs some terminals paste. A file whose content
/// is not a supported image is left as text.
fn resolve_image_token(token: &str, cwd: &Path) -> Option<String> {
    let path = match token.strip_prefix("file://") {
        Some(url_path) => {
            let decoded = urlencoding::decode(url_path).ok()?.into_owned();
            let bytes = decoded.as_bytes();
            let drive_path = bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':';
            if cfg!(windows) && drive_path {
                decoded[1..].to_string()
            } else {
                decoded
            }
        }
        None => token.to_string(),
    };
    if !is_supported_image_path(&path) {
        return None;
    }
    let path = cwd.join(resolve_home_dir(&path));
    if !sniff_supported_image(&path) {
        return None;
    }
    path.to_str().map(str::to_string)
}

fn image_file_names(paths: &[String]) -> String {
    paths
        .iter()
        .map(|path| {
            Path::new(path)
                .file_name()
                .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Loads the line's text and images behind the "Loading images" spinner.
/// `on_terminal` stands in for the spinner's own terminal check so a test can
/// reach the abort path.
async fn load_image_route_input(
    ctx: &RequestContext,
    text: &str,
    images: &[String],
    abort_signal: AbortSignal,
    on_terminal: bool,
) -> Result<Input> {
    abortable_run_with_spinner_on(
        async {
            let mut input = Input::from_files_with_image_slots(ctx, text, Vec::new(), None).await?;
            input.extend_image_medias(images).await?;
            Ok(input)
        },
        "Loading images",
        abort_signal,
        on_terminal,
        UserInterrupt::Owned,
    )
    .await
}

async fn handle_image_route(
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
    route: PlainLineRoute,
) -> Result<()> {
    match route {
        PlainLineRoute::QueueImages { paths, ignored } => {
            println!("{}", queued_images_message(ctx, &paths, ignored));
            ctx.pending_images.extend(paths);
        }
        PlainLineRoute::Refuse(message) => bail!("{message}"),
        PlainLineRoute::Send {
            text,
            images,
            notice,
        } => {
            let discarded = pasted_images_discarded(ctx);
            let clear_hint = ctx.render_hints(".clear images");
            let loaded = load_image_route_input(
                ctx,
                &text,
                &images,
                abort_signal.clone(),
                *IS_STDOUT_TERMINAL,
            )
            .await;
            let input = match loaded {
                Ok(input) => input,
                // A Ctrl-C is not a failed load, so it gets no hint to clear
                // the images.
                Err(err) if abort_signal.aborted() => return Err(err),
                Err(err) if !ctx.pending_images.is_empty() => {
                    let hint = if discarded.is_empty() {
                        format!("pending images can be discarded with {clear_hint}")
                    } else {
                        format!("paste fewer images or use {clear_hint}")
                    };
                    return Err(
                        err.context(format!("Unable to prepare the message ({hint}){discarded}"))
                    );
                }
                Err(err) if !discarded.is_empty() => {
                    return Err(err.context(format!("Unable to prepare the message.{discarded}")));
                }
                Err(err) => return Err(err),
            };
            // The runner preflight repeats this check for every entry point;
            // running it here first keeps the queue intact on a refusal.
            if let Err(err) = input.guard_images() {
                match (ctx.pending_images.is_empty(), discarded.is_empty()) {
                    (true, true) => return Err(err),
                    (true, false) => bail!("{err}{discarded}"),
                    (false, true) => bail!("{err} Remove some with {clear_hint}."),
                    (false, false) => {
                        bail!("{err} Paste fewer images or use {clear_hint}.{discarded}")
                    }
                }
            }
            if let Some(notice) = notice {
                println!("{notice}");
            }
            ctx.pending_images.clear();
            ctx.edit_todos(TodoState::user_turn);
            ask(ctx, abort_signal, input, true).await?;
        }
    }
    Ok(())
}

fn queued_images_message(ctx: &RequestContext, paths: &[String], ignored: usize) -> String {
    let clear_hint = ctx.render_hints(".clear images");
    let mut message = format!(
        "Attached {} image(s): {}",
        paths.len(),
        image_file_names(paths)
    );
    if ignored > 0 {
        message.push_str(&format!(
            "; {ignored} more ignored (at most {MAX_IMAGES_PER_LINE} per line)"
        ));
    }
    message.push_str(&format!(". Type your message, or {clear_hint}."));
    if !ctx.current_model().supports_vision() {
        message.push_str(&format!(
            " The current model does not accept images; switch models before sending, or use {clear_hint}."
        ));
    }
    message
}

fn clear_pending_images(ctx: &mut RequestContext) -> String {
    if ctx.pending_images.is_empty() {
        return "No pending images.".to_string();
    }
    let cleared = ctx.pending_images.len();
    ctx.pending_images.clear();
    format!("Cleared {cleared} pending image(s).")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PasteOutcome {
    InsertText(String),
    Error(String),
    Nothing,
}

fn handle_clipboard_paste(ctx: &mut RequestContext, content: ClipboardContent) -> PasteOutcome {
    let prepared = prepare_clipboard_paste(content, Some(ctx.current_model()));
    place_prepared_paste(prepared, &mut ctx.pasted_images)
}

/// What a clipboard read leaves to paste, before any image is numbered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreparedPaste {
    Images(Vec<String>),
    Text(String),
    Error(String),
    Nothing,
}

/// The slow half of a paste: checks the model and saves a pasted bitmap
/// as a PNG file. With no `model` to check, an image is taken whatever
/// model is in use; the send refuses it later if that model cannot read
/// images.
pub(crate) fn prepare_clipboard_paste(
    content: ClipboardContent,
    model: Option<&Model>,
) -> PreparedPaste {
    if let Some(model) = model
        && !model.supports_vision()
        && matches!(
            content,
            ClipboardContent::ImageFiles(_) | ClipboardContent::ImagePng(_)
        )
    {
        return PreparedPaste::Error(vision_unsupported_message(model));
    }
    match content {
        ClipboardContent::Text(text) => PreparedPaste::Text(text),
        ClipboardContent::Empty => PreparedPaste::Nothing,
        ClipboardContent::NonImageFiles(_) => {
            PreparedPaste::Error("Copied files are not images.".into())
        }
        ClipboardContent::ImageFiles(paths) => {
            let cwd = env::current_dir().unwrap_or_default();
            PreparedPaste::Images(
                paths
                    .iter()
                    .filter_map(|path| cwd.join(path).to_str().map(str::to_string))
                    .collect(),
            )
        }
        ClipboardContent::ImagePng(bytes) => match save_pasted_png(&bytes) {
            Ok(path) => PreparedPaste::Images(vec![path]),
            Err(err) => PreparedPaste::Error(format!("Failed to save pasted image: {err:#}")),
        },
    }
}

/// An image paste puts an `[Image #N]` placeholder at the cursor; the image
/// is sent where the placeholder stands, and deleting the placeholder drops
/// it. Each image's path is pushed onto `pasted`, so placeholder N names
/// entry N-1.
pub(crate) fn place_prepared_paste(
    prepared: PreparedPaste,
    pasted: &mut Vec<String>,
) -> PasteOutcome {
    let paths = match prepared {
        PreparedPaste::Images(paths) => paths,
        PreparedPaste::Text(text) => return PasteOutcome::InsertText(text),
        PreparedPaste::Error(message) => return PasteOutcome::Error(message),
        PreparedPaste::Nothing => return PasteOutcome::Nothing,
    };
    let placeholders: Vec<String> = paths
        .into_iter()
        .map(|path| {
            pasted.push(path);
            image_marker(pasted.len())
        })
        .collect();
    if placeholders.is_empty() {
        return PasteOutcome::Nothing;
    }
    PasteOutcome::InsertText(placeholders.join(" "))
}

/// Removes the placeholder at the cursor as one edit. `ctx.pasted_images`
/// keeps its entry: placeholder N names entry N-1, so removing one would move
/// every later placeholder onto the wrong image. The deleted image is simply
/// no longer named, so it is not sent.
fn delete_placeholder(editor: &mut Reedline, delete: PlaceholderDelete, pasted: usize) {
    // A selection is the user's target, so the plain key deletes it instead.
    let pasted = if editor.current_selection().is_some() {
        0
    } else {
        pasted
    };
    let command = delete.edit_command(
        editor.current_buffer_contents(),
        editor.current_insertion_point(),
        pasted,
    );
    editor.run_edit_commands(&[command]);
}

/// Names the file by its content hash so pasting the same image again reuses
/// the file instead of writing a copy. A size mismatch means an earlier write
/// was cut short, so the file is written again. A reused file gets a fresh
/// mtime so the stale sweep keeps it. Anything at the path that is not a
/// regular file, such as a planted symlink, is replaced rather than touched.
fn save_pasted_png(bytes: &[u8]) -> Result<String> {
    let dir = pasted_images_dir();
    crate::utils::fs::create_private_dir_all(&dir)
        .with_context(|| format!("Failed to create '{}'", dir.display()))?;
    let hash = hex_encode(&Sha256::digest(bytes));
    let path = dir.join(format!("{hash}.png"));
    let reusable = fs::symlink_metadata(&path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        && fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok();
    if !reusable {
        crate::utils::fs::write_private_atomic(&path, bytes)
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
    }
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("Cache path '{}' is not valid UTF-8", path.display()))
}

fn pasted_images_dir() -> PathBuf {
    paths::cache_dir().join("pasted-images")
}

const STALE_PASTED_IMAGE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes pasted images no line has used for a day. Never fails. The cache
/// is shared by every REPL, so an image pasted in another REPL and left
/// unsent for over a day may be pruned before that line is sent.
pub fn sweep_stale_pasted_images() {
    sweep_pasted_images_older_than(&pasted_images_dir(), STALE_PASTED_IMAGE_MAX_AGE);
}

fn sweep_pasted_images_older_than(dir: &Path, max_age: Duration) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            debug!(
                "Skipping stale pasted-image sweep in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let is_png = Path::new(&entry.file_name())
            .extension()
            .is_some_and(|ext| ext == "png");
        if !is_png {
            continue;
        }
        // DirEntry::metadata does not traverse symlinks, so a planted link
        // is skipped rather than followed.
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let stale = metadata
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if !stale {
            continue;
        }

        match fs::remove_file(entry.path()) {
            Ok(()) => debug!("Removed stale pasted image {}", entry.path().display()),
            Err(err) => debug!(
                "Failed to remove stale pasted image {}: {err}",
                entry.path().display()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientConfig, MessageContent, Model, ModelData, ToolCall};
    use crate::config::prompts::DEFAULT_CONTINUATION_PROMPT;
    use crate::config::{
        AppState, Role, RoleLike, Session, TEMP_ROLE_NAME, TURN_INTERRUPTED_TEXT, WorkingMode,
    };
    use crate::function::ToolResult;
    use crate::function::agents::AGENT_FUNCTION_PREFIX;
    use crate::function::agents::pending_tasks;
    use crate::function::memory::MEMORY_FUNCTION_PREFIX;
    use crate::function::user_interaction::USER_FUNCTION_PREFIX;
    use crate::graph::llm::test_support::{boxed_completion, completion_runner};
    use crate::graph::route::ROUTE_ROLE_NAME;
    use crate::hooks::{HookDef, HooksMap, test_sink};
    use crate::mesh::test_support::TempDir;
    #[cfg(unix)]
    use crate::mesh::test_support::started_runtime;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::source_scan;
    use crate::testing::EnvVarGuard;
    use crate::turn::driver::{
        auto_compress_session, compress_for_error_retry, compression_failure_notice,
        dim_notice_color, interrupted_turn_notice, maybe_auto_compress, pause_banner_text,
        spawn_turn_interrupt_bridge,
    };
    use crate::turn::driver::{
        cancel_sessionless_turn_tasks, interruptible_step, sessionless_still_running_notice,
        turn_notice_sink,
    };
    use crate::utils::get_env_name;
    use anyhow::anyhow;
    use indoc::indoc;
    use serde_json::json;
    use serial_test::serial;
    use std::collections::HashSet;
    use std::future::Future;

    const TURN_EVENTS: [&str; 4] = [
        "turn.started",
        "turn.completed",
        "turn.interrupted",
        "turn.failed",
    ];

    fn ctx_with_hooks(events: &[&str], marker: &str) -> RequestContext {
        let mut hooks_map = HooksMap::default();
        for event in events {
            hooks_map.insert(
                event.to_string(),
                vec![HookDef {
                    name: format!("{marker}-{event}"),
                    command: "true".to_string(),
                }],
            );
        }
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            hooks: hooks_map,
            ..Default::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    /// Sink captures for `marker`, ordered (started, completed, interrupted, failed).
    fn turn_counts(marker: &str) -> (usize, usize, usize, usize) {
        let captures = test_sink::snapshot();
        let count = |event: &str| {
            captures
                .iter()
                .filter(|capture| capture.hook_name == format!("{marker}-{event}"))
                .count()
        };
        (
            count("turn.started"),
            count("turn.completed"),
            count("turn.interrupted"),
            count("turn.failed"),
        )
    }

    #[tokio::test]
    #[serial]
    async fn turn_bracket_ok_final_fires_started_and_completed() {
        let _sink = test_sink::install();
        let marker = "tb-ok-x7q";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = async { Ok(()) }.await;
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        assert_eq!(turn_counts(marker), (1, 1, 0, 0));
    }

    #[tokio::test]
    #[serial]
    async fn turn_bracket_tool_rounds_then_final_fire_one_turn() {
        let _sink = test_sink::install();
        let marker = "tb-rounds-p2m";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = async {
            // Simulates a turn that loops through tool rounds before the
            // final round; rounds happen inside the bracket and never re-fire.
            let mut rounds = 0;
            loop {
                rounds += 1;
                if rounds == 3 {
                    break Ok(());
                }
            }
        }
        .await;
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        assert_eq!(turn_counts(marker), (1, 1, 0, 0));
    }

    #[tokio::test]
    #[serial]
    async fn turn_bracket_error_fires_failed_with_error_env() {
        let _sink = test_sink::install();
        let marker = "tb-err-k4d";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = async { Err(anyhow!("turn exploded")) }.await;
        let err = bracket.finish(&ctx, &abort_signal, result).unwrap_err();
        assert_eq!(err.to_string(), "turn exploded");

        assert_eq!(turn_counts(marker), (1, 0, 0, 1));
        let captures = test_sink::snapshot();
        let failed = captures
            .iter()
            .find(|capture| capture.hook_name == format!("{marker}-turn.failed"))
            .expect("turn.failed capture");
        assert_eq!(
            failed.envs.get("COYOTE_ERROR").map(String::as_str),
            Some("turn exploded")
        );
    }

    #[tokio::test]
    #[serial]
    async fn turn_bracket_ctrlc_error_fires_interrupted_not_failed() {
        let _sink = test_sink::install();
        let marker = "tb-ctrlc-err-j6w";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();
        abort_signal.set_ctrlc();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = async { Err(anyhow!("Aborted!")) }.await;
        assert!(bracket.finish(&ctx, &abort_signal, result).is_err());

        assert_eq!(turn_counts(marker), (1, 0, 1, 0));
    }

    #[tokio::test]
    #[serial]
    async fn turn_bracket_ctrlc_with_ok_exit_fires_interrupted() {
        let _sink = test_sink::install();
        let marker = "tb-ctrlc-ok-r3v";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();
        abort_signal.set_ctrlc();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = async { Ok(()) }.await;
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        assert_eq!(turn_counts(marker), (1, 0, 1, 0));
    }

    #[tokio::test]
    #[serial]
    async fn turn_events_carry_the_role_a_session_holds() {
        let _sink = test_sink::install();
        let marker = "tb-role-m3x";
        let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        // The role lives on the session (as after `.role` inside a session);
        // fire-time resolution must find it there.
        let mut session = Session::default();
        session.set_role(Role::new("dev-role", "Prompt"));
        ctx.session = Some(session);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = Ok(());
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        let captures: Vec<_> = test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name.starts_with(marker))
            .collect();
        assert_eq!(captures.len(), 2, "{captures:?}");
        for capture in &captures {
            assert_eq!(
                capture.envs.get("COYOTE_ROLE").map(String::as_str),
                Some("dev-role"),
                "{} must carry the session-held role",
                capture.hook_name
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn turn_interrupted_carries_the_role_a_session_holds() {
        let _sink = test_sink::install();
        let marker = "tb-role-int-f7c";
        let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let mut session = Session::default();
        session.set_role(Role::new("dev-role", "Prompt"));
        ctx.session = Some(session);
        let abort_signal = create_abort_signal();
        abort_signal.set_ctrlc();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = Ok(());
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        let interrupted = test_sink::snapshot()
            .into_iter()
            .find(|capture| capture.hook_name == format!("{marker}-turn.interrupted"))
            .expect("turn.interrupted capture");
        assert_eq!(
            interrupted.envs.get("COYOTE_ROLE").map(String::as_str),
            Some("dev-role"),
            "turn.interrupted must carry the session-held role"
        );
    }

    #[tokio::test]
    #[serial]
    async fn turn_failed_carries_the_role_a_session_holds() {
        let _sink = test_sink::install();
        let marker = "tb-role-fail-z2n";
        let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let mut session = Session::default();
        session.set_role(Role::new("dev-role", "Prompt"));
        ctx.session = Some(session);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = Err(anyhow!("turn exploded"));
        bracket.finish(&ctx, &abort_signal, result).unwrap_err();

        let failed = test_sink::snapshot()
            .into_iter()
            .find(|capture| capture.hook_name == format!("{marker}-turn.failed"))
            .expect("turn.failed capture");
        assert_eq!(
            failed.envs.get("COYOTE_ROLE").map(String::as_str),
            Some("dev-role"),
            "turn.failed must carry the session-held role"
        );
    }

    #[tokio::test]
    #[serial]
    async fn turn_events_omit_the_role_var_when_no_role_is_active() {
        let _sink = test_sink::install();
        let marker = "tb-norole-q8j";
        let ctx = ctx_with_hooks(&TURN_EVENTS, marker);
        let abort_signal = create_abort_signal();

        let bracket = TurnBracket::enter(&ctx);
        let result: Result<()> = Ok(());
        bracket.finish(&ctx, &abort_signal, result).unwrap();

        let captures: Vec<_> = test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name.starts_with(marker))
            .collect();
        assert_eq!(captures.len(), 2, "{captures:?}");
        for capture in &captures {
            assert!(
                !capture.envs.contains_key("COYOTE_ROLE"),
                "{} must omit COYOTE_ROLE without an active role",
                capture.hook_name
            );
        }
    }

    /// Drives a deep REPL future to completion on a thread with extra stack
    /// headroom: nested `run_repl_command`/`compress_session` poll frames
    /// are deep in debug builds and overflow the default test-thread stack
    /// (Windows exhausts it first).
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

    const SESSION_BLOCK: &str = "session:\n  chat:\n    instructions: hi\n";
    const ECHO_GRAPH: &str = "initial_state:\n  initial_prompt: \"\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: \"{{initial_prompt}}\"\n";
    /// An agent gates the global hooks; this admits them all.
    const ADMIT_GLOBAL_HOOKS: &str = "global_hooks:\n  - \"*\"\n";

    fn unique(prefix: &str) -> String {
        // The clock alone repeats across parallel tests where it only has
        // microsecond resolution, as on macOS, and the counter restarts in
        // every process nextest starts, so the pid goes in too.
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{prefix}_{nanos}_{}_{count}", std::process::id())
    }

    /// A graph agent whose end node echoes `initial_prompt`.
    fn write_graph_agent(name: &str, session_block: &str) {
        let agent_dir = paths::agent_data_dir(name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("graph.yaml"),
            format!("name: {name}\n{session_block}{ECHO_GRAPH}"),
        )
        .unwrap();
    }

    fn repl_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl)
    }

    #[test]
    fn undo_prefill_drops_the_images_and_their_placeholders() {
        let mut ctx = repl_ctx();
        ctx.pending_prefill = Some("look at [Image #1] now".into());
        ctx.pending_prefill_images = vec!["/tmp/a.png".into()];

        assert_eq!(take_undo_prefill(&mut ctx).as_deref(), Some("look at now"));
        assert!(ctx.pending_prefill_images.is_empty());
        assert!(ctx.pending_prefill.is_none());
        assert_eq!(take_undo_prefill(&mut ctx), None);
    }

    fn with_app_config(ctx: &mut RequestContext, update: impl FnOnce(&mut AppConfig)) {
        let mut config = (*ctx.app.config).clone();
        update(&mut config);
        let mut app = (*ctx.app).clone();
        app.config = Arc::new(config);
        ctx.app = Arc::new(app);
        ctx.app
            .mesh
            .command_prefix()
            .store(ctx.app.config.command_prefix);
    }

    /// Engages the graph agent `name` on `ctx` with a session whose model
    /// can call tools, so the chat branch declares the block's tools.
    async fn engage_graph_agent(mut ctx: RequestContext, name: &str) -> RequestContext {
        let app = ctx.app.config.clone();
        ctx.use_agent(&app, name, None, create_abort_signal())
            .await
            .unwrap();
        let mut session = Session::new_from_ctx(&ctx, &app, "graph-chat").unwrap();
        session.set_model(fc_model(SESSION_MODEL));
        ctx.session = Some(session);
        ctx
    }

    const SESSION_MODEL: &str = "fc-model";
    const CHAT_AGENT_MODEL: &str = "delegate-model";

    fn fc_model(name: &str) -> Model {
        let mut data = ModelData::new(name);
        data.supports_function_calling = true;
        Model::from_config("openai", &[data]).remove(0)
    }

    fn plain_model(name: &str) -> Model {
        Model::from_config("openai", &[ModelData::new(name)]).remove(0)
    }

    /// The chat agent's agent-local tool. It writes the shim's agent name,
    /// whether that name resolves on the tool's PATH to a shim inside the
    /// agent's own `agents/<name>/bin` dir, and the `tone` variable, so one
    /// call shows where it ran and whose variables it saw. The middle
    /// field is reduced to [`SHIM_ON_PATH`] so the expectation holds on
    /// every platform: the shim is `<name>.cmd` on Windows and the path
    /// bash prints there is MSYS-converted, so neither the suffix nor the
    /// path shape can be pinned. A miss echoes what did resolve.
    const CHAT_AGENT_TOOLS_SH: &str = "#!/usr/bin/env bash\n\
# @describe Agent-local tools\n\
\n\
# @cmd Probe the agent\n\
local_hello() {\n\
  resolved=$(command -v \"$LLM_AGENT_NAME\" || command -v \"$LLM_AGENT_NAME.cmd\")\n\
  resolved=${resolved//\\\\//}\n\
  dir=${resolved%/*}\n\
  base=${resolved##*/}\n\
  base=${base%.cmd}\n\
  if [[ \"$dir\" == */agents/\"$LLM_AGENT_NAME\"/bin && \"$base\" == \"$LLM_AGENT_NAME\" ]]; then\n\
    where=shim-on-path\n\
  else\n\
    where=\"missing:${resolved:-none}\"\n\
  fi\n\
  echo \"$LLM_AGENT_NAME|$where|$LLM_AGENT_VAR_TONE\" >> \"$LLM_OUTPUT\"\n\
}\n";

    /// What `local_hello` writes in its middle field when the chat agent's
    /// own shim resolved from its `agents/<name>/bin` dir.
    const SHIM_ON_PATH: &str = "shim-on-path";

    /// The chat agent's configuration: its own global tool, spawning (so
    /// `agent__*` is in its pool), auto-continue, and a declared `tone`
    /// variable the block pre-sets.
    const CHAT_AGENT_BODY: &str = "instructions: Be brief.\nglobal_tools:\n  - b_probe.sh\ncan_spawn_agents: true\nauto_continue: true\nvariables:\n  - name: tone\n    description: How to speak\n";

    /// A stub global tool `<stem>.sh`, declared as `<stem>`.
    fn write_global_tool(stem: &str) {
        let tools_dir = paths::global_tools_dir();
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(
            tools_dir.join(format!("{stem}.sh")),
            format!(
                "#!/usr/bin/env bash\n# @describe Probe {stem}.\n# @option --path! The file\nmain() {{ echo \"$argc_path\"; }}\n"
            ),
        )
        .unwrap();
    }

    /// A config agent for a graph agent's block to delegate its chat turns
    /// to, carrying `body` after the name. It names no model, so it inherits
    /// the context's model when engaged; its global tool is written too.
    fn write_chat_agent(name: &str, body: &str) {
        write_global_tool("b_probe");
        let agent_dir = paths::agent_data_dir(name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\n{body}"),
        )
        .unwrap();
        std::fs::write(agent_dir.join("tools.sh"), CHAT_AGENT_TOOLS_SH).unwrap();
    }

    /// A graph agent with its own global tool whose block delegates the chat
    /// turns to `chat_agent` with `tone` pre-set; `prefix` adds top-level
    /// graph keys.
    fn write_delegating_graph_agent(name: &str, prefix: &str, chat_agent: &str) {
        write_global_tool("a_probe");
        write_graph_agent(
            name,
            &format!(
                "{prefix}global_tools:\n  - a_probe.sh\nsession:\n  chat:\n    agent: {chat_agent}\n    variables:\n      tone: terse\n"
            ),
        );
    }

    fn write_global_memory_store() {
        let index = paths::global_memory_index_file();
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        std::fs::write(index, "# Memory\n- The user prefers terse answers.\n").unwrap();
    }

    /// Engages the delegating graph agent `name` on `ctx` with a session
    /// seated through `use_agent`, so the chat agent's variables and the
    /// session's prompt are seated as a user's engage seats them. The chat
    /// agent inherits the context's model; the session is then moved to
    /// `session_model`, so the runner can tell the two apart.
    async fn engage_delegating_graph_agent(
        mut ctx: RequestContext,
        name: &str,
        session_model: Model,
    ) -> RequestContext {
        ctx.model = fc_model(CHAT_AGENT_MODEL);
        let app = ctx.app.config.clone();
        ctx.use_agent(&app, name, Some("s"), create_abort_signal())
            .await
            .unwrap();
        ctx.session.as_mut().unwrap().set_model(session_model);
        ctx
    }

    /// Runs the chat agent's `local_hello` through the tool path the model
    /// would take, returning what the tool wrote.
    async fn eval_local_hello(ctx: &mut RequestContext) -> Result<String> {
        let value = ToolCall::new("local_hello".into(), json!({}), None)
            .eval(ctx)
            .await?;
        Ok(value["output"]
            .as_str()
            .unwrap_or_else(|| panic!("{value}"))
            .trim()
            .to_string())
    }

    /// Gate for the tests that run the chat agent's bash tools. A bare
    /// `bash` lookup would count the WSL launcher Windows keeps in System32
    /// as a shell; on unix the skip is never silent.
    fn bash_and_jq_available() -> bool {
        let jq_available = which::which("jq").is_ok();
        if cfg!(unix) {
            assert!(
                crate::testing::bash_program().is_some(),
                "bash must resolve on unix; a silent skip would hide these tests"
            );
            assert!(
                jq_available,
                "jq must be on PATH on unix; a silent skip would hide these tests"
            );
        }
        if crate::testing::bash_program().is_none() || !jq_available {
            eprintln!("skipping: bash/jq not available");
            return false;
        }
        true
    }

    /// Asserts the graph agent is back in the agent slot with the chat
    /// agent parked beside it.
    fn assert_graph_agent_restored(ctx: &RequestContext, name: &str, chat_agent: &str) {
        assert_eq!(ctx.agent.as_ref().unwrap().name(), name);
        let delegate = ctx.delegate.as_ref().expect("the delegate is kept");
        assert!(delegate.parked.is_none());
        assert_eq!(delegate.agent.name(), chat_agent);
    }

    type SeenInputs = Arc<parking_lot::Mutex<Vec<Input>>>;

    /// Answers the route classifier with `decision` and chat calls from
    /// `replies` in order, recording every input it is handed.
    fn scripted_runner(
        decision: &'static str,
        replies: Vec<(&'static str, Vec<ToolResult>)>,
        seen: SeenInputs,
    ) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
    {
        let mut replies = replies.into_iter();
        completion_runner(move |input, _ctx, _abort| {
            seen.lock().push(input.clone());
            let reply = if input.role().name() == ROUTE_ROLE_NAME {
                Ok((format!(r#"{{"decision":"{decision}"}}"#), vec![]))
            } else {
                match replies.next() {
                    Some((text, results)) => Ok((text.to_string(), results)),
                    None => Err(anyhow!("no scripted chat reply left")),
                }
            };
            boxed_completion(async move { reply })
        })
    }

    fn route_calls(seen: &[Input]) -> usize {
        seen.iter()
            .filter(|input| input.role().name() == ROUTE_ROLE_NAME)
            .count()
    }

    fn chat_inputs(seen: &[Input]) -> Vec<&Input> {
        seen.iter()
            .filter(|input| input.role().name() != ROUTE_ROLE_NAME)
            .collect()
    }

    async fn turn(
        ctx: &mut RequestContext,
        text: &str,
        forced: Option<Branch>,
        runner: &mut CompletionRunner<'_>,
    ) -> Result<()> {
        let input = Input::from_str(ctx, text, None).unwrap();
        ask_with_branch_with_runner(ctx, create_abort_signal(), input, false, forced, runner).await
    }

    /// A run turn through the REPL, leaving the session with the run's
    /// exchange and record; returns the inputs the runner saw.
    async fn run_turn(ctx: &mut RequestContext, text: &str) -> Vec<Input> {
        let seen: SeenInputs = Default::default();
        let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));
        turn(ctx, text, None, &mut runner).await.unwrap();
        seen.lock().clone()
    }

    fn capture_for(marker: &str, event: &str) -> test_sink::Capture {
        test_sink::snapshot()
            .into_iter()
            .find(|capture| capture.hook_name == format!("{marker}-{event}"))
            .unwrap_or_else(|| panic!("{marker}-{event} capture"))
    }

    fn graph_envs(capture: &test_sink::Capture) -> (Option<&str>, Option<&str>) {
        (
            capture.envs.get("COYOTE_GRAPH_BRANCH").map(String::as_str),
            capture.envs.get("COYOTE_GRAPH_ROUTE").map(String::as_str),
        )
    }

    /// The session's exchange messages: everything after the role's system
    /// prompt, as (role, text) pairs.
    fn exchange(ctx: &RequestContext) -> Vec<(MessageRole, String)> {
        ctx.session
            .as_ref()
            .unwrap()
            .messages()
            .iter()
            .skip_while(|m| m.role.is_system())
            .map(|m| (m.role, m.content.to_text()))
            .collect()
    }

    mod progress_turn_tests {
        use super::*;
        use crate::config::MeshDigestDriver;
        use crate::config::mesh_config::{MeshBrief, MeshConfig};
        use crate::config::mesh_digest::MeshDigestHook;
        use crate::function::eval_tool_calls;
        use crate::mesh::card::{CardSource, StatusHandler, build_card};
        use crate::mesh::snapshot::MeshSnapshot;
        use crate::mesh::{MESH_PROGRESS_MIN_INTERVAL, MeshSlot};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant, SystemTime};

        const BATCHES: usize = 3;

        /// What a peer could read right after a batch: the published snapshot and the
        /// card's age for it.
        type Published = Arc<parking_lot::Mutex<Vec<(Arc<MeshSnapshot>, Option<u64>)>>>;

        /// The real digest driver behind the slot's hook, held at one instant so every
        /// progress point of the turn falls inside one digest interval, with a model that
        /// only counts its calls.
        struct FrozenClockDigest {
            driver: parking_lot::Mutex<MeshDigestDriver>,
            now: Instant,
            calls: Arc<AtomicUsize>,
        }

        impl MeshDigestHook for FrozenClockDigest {
            fn on_progress(&self, ctx: &RequestContext) {
                let calls = Arc::clone(&self.calls);
                self.driver
                    .lock()
                    .maybe_refresh_in_turn(ctx, self.now, move |_input| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async {
                            Ok(crate::config::ChatText::text_only(
                                "- Working on the widget",
                            ))
                        }
                    });
            }
        }

        /// A root context with the mesh brief on `auto`, the todo tools, and one earlier
        /// exchange: too little transcript for growth alone to start a digest.
        fn digesting_ctx() -> RequestContext {
            let app = AppState {
                config: Arc::new(AppConfig {
                    auto_continue: true,
                    max_auto_continues: 0,
                    mesh: MeshConfig {
                        enabled: true,
                        brief: MeshBrief::Auto,
                        ..MeshConfig::default()
                    },
                    ..AppConfig::default()
                }),
                mesh: Arc::new(MeshSlot::without_node_gate()),
                ..AppState::test_default()
            };
            let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
            ctx.tool_scope.functions.append_todo_functions();
            ctx.session = Some(Session::default());
            let input = Input::from_str(&ctx, "start the widget", None).unwrap();
            ctx.session
                .as_mut()
                .unwrap()
                .add_message(&input, "on it")
                .unwrap();
            ctx
        }

        /// Runs `BATCHES` tool batches of one `todo__add` each through the real
        /// `eval_tool_calls`, then answers. The progress clock is moved past the interval
        /// before each batch, as in a turn whose batches are 5 s apart.
        fn todo_batches(
            published: Published,
        ) -> impl for<'a> FnMut(
            &'a Input,
            &'a mut RequestContext,
            AbortSignal,
        ) -> CompletionFuture<'a>
        + Send {
            let mut batch = 0;
            completion_runner(move |_input, ctx, _abort| {
                batch += 1;
                let n = batch;
                let published = Arc::clone(&published);
                boxed_completion(async move {
                    if n > BATCHES {
                        return Ok(("done".to_string(), vec![]));
                    }
                    ctx.app
                        .mesh
                        .rewind_progress_clock_for_tests(MESH_PROGRESS_MIN_INTERVAL);
                    let call = ToolCall::new(
                        "todo__add".into(),
                        json!({ "task": format!("step-{n}") }),
                        Some(format!("call-{n}")),
                    );
                    let results = eval_tool_calls(ctx, vec![call]).await?;
                    let snapshot = ctx.app.mesh.snapshot().expect("a snapshot is published");
                    let card = build_card(
                        Some(&snapshot),
                        None,
                        None,
                        None,
                        None,
                        &[],
                        SystemTime::now(),
                    );
                    published.lock().push((snapshot, card.snapshot_age_secs));
                    Ok((String::new(), results))
                })
            })
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn three_tool_batches_publish_three_snapshots_and_digest_once() {
            let _guard = crate::testing::TestConfigDirGuard::new("repl");
            let mut ctx = digesting_ctx();
            let digest = Arc::new(FrozenClockDigest {
                driver: parking_lot::Mutex::new(MeshDigestDriver::without_node_gate()),
                now: Instant::now(),
                calls: Arc::default(),
            });
            ctx.app
                .mesh
                .set_digest_hook(Arc::clone(&digest) as Arc<dyn MeshDigestHook>);
            // The same seed `Repl::run` makes before its first turn, so this first turn
            // has no boundary of its own behind it; in-turn points never fence.
            digest.driver.lock().observe_session(&ctx);
            publish_mesh_snapshot(&ctx, TurnState::working_now());
            let boundary = ctx.app.mesh.snapshot().unwrap();
            let published: Published = Arc::default();
            let mut runner = todo_batches(Arc::clone(&published));

            turn(&mut ctx, "build the widget", None, &mut runner)
                .await
                .unwrap();

            let published = published.lock().clone();
            assert_eq!(published.len(), BATCHES);
            let mut previous = boundary;
            for (n, (snapshot, age)) in published.into_iter().enumerate() {
                assert!(!Arc::ptr_eq(&snapshot, &previous), "batch {n} published");
                assert_eq!(
                    snapshot.todo.todos.len(),
                    n + 1,
                    "batch {n} moved the todo count"
                );
                assert!(snapshot.captured_at > previous.captured_at);
                assert!(
                    age.is_some_and(|age| age <= 1),
                    "batch {n} card age {age:?}"
                );
                previous = snapshot;
            }

            tokio::time::timeout(Duration::from_secs(5), async {
                while ctx.app.mesh.digest().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the todo change regenerated the digest in the turn");
            assert_eq!(
                digest.calls.load(Ordering::SeqCst),
                1,
                "the later batches fell inside the digest interval"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_top_level_agents_status_card_shows_its_todo_progress_mid_run() {
            let _guard = crate::testing::TestConfigDirGuard::new("repl");
            let name = unique("repl_progress_agent");
            write_chat_agent(
                &name,
                "instructions: Track the work.\nauto_continue: true\n",
            );
            let app = AppState {
                mesh: Arc::new(MeshSlot::without_node_gate()),
                ..AppState::test_default()
            };
            let ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
            let mut ctx = engage_graph_agent(ctx, &name).await;
            ctx.tool_scope.functions.append_todo_functions();
            assert!(ctx.agent.is_some());
            assert!(
                ctx.owns_mesh_session(),
                "use_agent leaves a top-level agent at depth 0 with no agent id"
            );
            publish_mesh_snapshot(&ctx, TurnState::working_now());
            let source: Arc<dyn CardSource> = ctx.app.mesh.clone();
            let status = StatusHandler::new(Arc::downgrade(&source));

            let batches = [
                ("todo__add", json!({ "task": "draft" }), (0, 1)),
                ("todo__add", json!({ "task": "ship" }), (0, 2)),
                ("todo__done", json!({ "id": 1 }), (1, 2)),
            ];
            for (n, (tool, args, expected)) in batches.into_iter().enumerate() {
                ctx.app
                    .mesh
                    .rewind_progress_clock_for_tests(MESH_PROGRESS_MIN_INTERVAL);
                let call = ToolCall::new(tool.into(), args, Some(format!("call-{n}")));
                eval_tool_calls(&mut ctx, vec![call]).await.unwrap();

                let todo = status
                    .card(SystemTime::now())
                    .todo
                    .expect("the card shows the todo list");
                assert_eq!((todo.done, todo.total), expected, "after batch {n}");
            }
        }
    }

    #[test]
    #[serial]
    fn graph_run_turn_records_the_exchange_and_the_last_run() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            let seen = run_turn(&mut ctx, "do the thing").await;

            assert_eq!(route_calls(&seen), 1);
            assert!(chat_inputs(&seen).is_empty());
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let session = ctx.session.as_ref().unwrap();
            let messages = session.messages();
            let [.., user, assistant] = messages else {
                panic!("expected the run exchange, got {messages:?}");
            };
            assert!(user.role.is_user());
            assert_eq!(user.content.to_text(), "do the thing");
            assert!(assistant.role.is_assistant());
            assert_eq!(assistant.content.to_text(), "do the thing");
            let last_run = session.last_run().expect("the run is recorded");
            assert_eq!(last_run.prompt, "do the thing");
            assert_eq!(last_run.output, "do the thing");
            assert_eq!(last_run.recorded_at_message_count, messages.len());
        });
    }

    #[test]
    #[serial]
    fn graph_run_turn_writes_the_last_run_to_an_autosaving_session_file() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_flush");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let path = ctx.session_file_for("graph-chat", SessionScope::Workspace);
            let session = ctx.session.as_mut().unwrap();
            session.save("graph-chat", &path, false).unwrap();
            session.set_save_session(Some(true));
            let writes_before = Session::save_temp_seq();

            run_turn(&mut ctx, "do the thing").await;
            let writes = Session::save_temp_seq() - writes_before;

            let on_disk: Session =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let last_run = on_disk.last_run().expect("the run is written to disk");
            assert_eq!(last_run.prompt, "do the thing");
            assert_eq!(last_run.recorded_at_message_count, on_disk.messages().len());
            assert!(!ctx.session.as_ref().unwrap().dirty());
            assert_eq!(
                writes, 1,
                "the exchange and the run record land in one write"
            );
        });
    }

    /// The run arm's single write obeys the same gate as every other
    /// funnel: `None`/`Some(false)` sessions keep the run record in memory
    /// only, while the one-shot `--save-session` flag writes it like
    /// `save_session: true` does.
    #[test]
    #[serial]
    fn usage_probe_graph_run_turn_writes_nothing_unless_the_session_autosaves() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_flush_off");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            for save_session in [None, Some(false)] {
                let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
                let path = ctx.session_file_for("graph-chat", SessionScope::Workspace);
                let session = ctx.session.as_mut().unwrap();
                session.set_save_session(save_session);
                session.save("graph-chat", &path, false).unwrap();
                let before = std::fs::read_to_string(&path).unwrap();
                let writes_before = Session::save_temp_seq();

                run_turn(&mut ctx, "do the thing").await;

                assert_eq!(
                    Session::save_temp_seq() - writes_before,
                    0,
                    "save_session {save_session:?} must not write the run"
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
                let session = ctx.session.as_ref().unwrap();
                assert!(session.dirty());
                assert_eq!(
                    session.last_run().map(|run| run.prompt.as_str()),
                    Some("do the thing"),
                    "the record still lives in memory"
                );
                std::fs::remove_file(&path).unwrap();
            }

            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let path = ctx.session_file_for("graph-chat", SessionScope::Workspace);
            ctx.session
                .as_mut()
                .unwrap()
                .save("graph-chat", &path, false)
                .unwrap();
            assert_eq!(ctx.session.as_ref().unwrap().save_session(), None);
            ctx.set_save_session_this_time().unwrap();
            let writes_before = Session::save_temp_seq();

            run_turn(&mut ctx, "do it once").await;

            assert_eq!(Session::save_temp_seq() - writes_before, 1);
            let on_disk: Session =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                on_disk.last_run().map(|run| run.prompt.as_str()),
                Some("do it once")
            );
            assert!(!ctx.session.as_ref().unwrap().dirty());
        });
    }

    /// A detached input (`.role <name> <text>` on a graph agent) records
    /// nothing in the session, so the Run arm must not flush whatever the
    /// session already holds dirty, mirroring `after_chat_completion`.
    #[test]
    #[serial]
    fn graph_run_turn_on_a_detached_input_does_not_checkpoint_the_session() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_detached");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let path = ctx.session_file_for("graph-chat", SessionScope::Workspace);
            let session = ctx.session.as_mut().unwrap();
            session.save("graph-chat", &path, false).unwrap();
            // Flipping the setting after the save leaves the session dirty.
            session.set_save_session(Some(true));
            assert!(session.dirty());
            let before = std::fs::read_to_string(&path).unwrap();
            let writes_before = Session::save_temp_seq();
            let app = Arc::clone(&ctx.app.config);
            let role = ctx.extract_role(app.as_ref()).unwrap();
            let input = Input::from_str(&ctx, "do the thing", Some(role)).unwrap();
            assert!(input.session(&ctx.session).is_none());

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(Session::save_temp_seq() - writes_before, 0);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
            let session = ctx.session.as_ref().unwrap();
            assert!(session.dirty());
            assert!(
                session.last_run().is_none(),
                "nothing is recorded for a detached run"
            );
        });
    }

    /// A chat turn on a routed graph agent costs exactly one write, which
    /// carries the chat exchange. The route classifier runs first on a
    /// session that is already dirty, but its reply stays on the runner
    /// path (only its extractor fallback reaches `after_chat_completion`,
    /// with a detached input), so it contributes no write.
    #[test]
    #[serial]
    fn usage_probe_graph_chat_turn_lands_on_disk_in_one_write() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_chat_flush");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let path = ctx.session_file_for("graph-chat", SessionScope::Workspace);
            let session = ctx.session.as_mut().unwrap();
            session.save("graph-chat", &path, false).unwrap();
            // Flipping the setting after the save leaves the session dirty
            // when the classifier runs, so a classifier flush would show.
            session.set_save_session(Some(true));
            assert!(session.dirty());
            let seen: SeenInputs = Default::default();
            let mut runner =
                scripted_runner("chat", vec![("the answer", vec![])], Arc::clone(&seen));
            let writes_before = Session::save_temp_seq();

            turn(&mut ctx, "talk to me", None, &mut runner)
                .await
                .unwrap();

            assert_eq!(route_calls(&seen.lock()), 1, "the classifier did run");
            assert_eq!(
                Session::save_temp_seq() - writes_before,
                1,
                "one write for the chat exchange, none for the classifier"
            );
            let on_disk: Session =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let texts: Vec<String> = on_disk
                .messages()
                .iter()
                .map(|m| m.content.to_text())
                .collect();
            assert!(
                texts.iter().any(|t| t == "talk to me") && texts.iter().any(|t| t == "the answer"),
                "{texts:?}"
            );
            assert!(
                !texts.iter().any(|t| t.contains("decision")),
                "the classifier's exchange is not in the session: {texts:?}"
            );
            assert!(on_disk.last_run().is_none());
            assert!(!ctx.session.as_ref().unwrap().dirty());
        });
    }

    #[test]
    #[serial]
    fn graph_run_turn_under_dry_run_records_nothing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_dry_run");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            with_app_config(&mut ctx, |config| config.dry_run = true);

            let seen = run_turn(&mut ctx, "do the thing").await;

            assert_eq!(route_calls(&seen), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let session = ctx.session.as_ref().unwrap();
            assert!(session.messages().is_empty());
            assert!(session.last_run().is_none());
        });
    }

    /// Dispatches `line` as a REPL command. Boxed: `run_repl_command`'s
    /// state machine is far larger than a test thread's stack.
    async fn repl_command(ctx: &mut RequestContext, line: &str) -> Result<bool> {
        Box::pin(run_repl_command(ctx, create_abort_signal(), line)).await
    }

    #[tokio::test]
    async fn mcp_auth_reports_missing_secrets_for_a_blocked_server() {
        let secrets = vec!["GITHUB_TOKEN".to_string()];
        let mut app = AppState::test_default();
        app.mcp_config = Some(mcp::McpServersConfig {
            blocked: [("github".to_string(), secrets.clone())].into(),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);

        let err = repl_command(&mut ctx, ".mcp auth github")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            mcp::McpMissingSecrets::new("github", &secrets).to_string()
        );

        let err = repl_command(&mut ctx, ".mcp auth ghost")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "MCP server 'ghost' not found in mcp.json.");
    }

    #[tokio::test]
    async fn mcp_auth_takes_a_quoted_name_like_an_unquoted_one() {
        let secrets = vec!["GITHUB_TOKEN".to_string()];
        let stdio = mcp::McpServer {
            transport_type: mcp::McpTransportType::Stdio,
            command: Some("echo".to_string()),
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };
        let mut app = AppState::test_default();
        app.mcp_config = Some(mcp::McpServersConfig {
            mcp_servers: [
                ("local".to_string(), stdio.clone()),
                ("it's local".to_string(), stdio),
            ]
            .into_iter()
            .collect(),
            blocked: [
                ("github".to_string(), secrets.clone()),
                ("it's db".to_string(), secrets.clone()),
            ]
            .into(),
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);

        for name in ["github", "local", "ghost"] {
            let unquoted = repl_command(&mut ctx, &format!(".mcp auth {name}"))
                .await
                .unwrap_err()
                .to_string();
            for quoted in [format!("'{name}'"), format!("\"{name}\"")] {
                let err = repl_command(&mut ctx, &format!(".mcp auth {quoted}"))
                    .await
                    .unwrap_err()
                    .to_string();
                assert_eq!(err, unquoted, "{quoted}");
            }
        }

        let err = repl_command(&mut ctx, ".mcp auth \"it's db\"")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, ctx.mcp_missing_secrets_message("it's db", &secrets));
        let err = repl_command(&mut ctx, ".mcp auth \"it's local\"")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("MCP server 'it's local' uses stdio transport;"),
            "{err}"
        );
        let err = repl_command(&mut ctx, ".mcp auth \"it's gone\"")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "MCP server 'it's gone' not found in mcp.json.");
    }

    #[tokio::test]
    async fn mcp_auth_missing_secrets_hint_follows_command_prefix() {
        let secrets = vec!["GITHUB_TOKEN".to_string()];
        let mut app = AppState::test_default();
        app.mcp_config = Some(mcp::McpServersConfig {
            blocked: [("github".to_string(), secrets.clone())].into(),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        with_app_config(&mut ctx, |config| {
            config.command_prefix = CommandPrefix::Slash
        });

        let err = repl_command(&mut ctx, "/mcp auth github")
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("`/vault add GITHUB_TOKEN`"), "got: {err}");
        assert!(!err.contains(".vault add"), "got: {err}");
    }

    fn user_mcp_servers() -> mcp::McpServersConfig {
        let raw = std::fs::read_to_string(paths::mcp_config_file()).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    #[serial]
    fn mcp_add_writes_a_stdio_server_to_the_user_mcp_json() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        run_async(async {
            let mut ctx = repl_ctx();

            repl_command(&mut ctx, ".mcp add notes -- python3 x.py")
                .await
                .unwrap();

            let server = &user_mcp_servers().mcp_servers["notes"];
            assert_eq!(server.transport_type, mcp::McpTransportType::Stdio);
            assert_eq!(server.command.as_deref(), Some("python3"));
            assert_eq!(server.args, Some(vec!["x.py".to_string()]));
        });
    }

    #[test]
    #[serial]
    fn mcp_add_keeps_an_inner_double_dash_in_the_command() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        run_async(async {
            let mut ctx = repl_ctx();

            repl_command(&mut ctx, ".mcp add srv -- npx server -- --flag")
                .await
                .unwrap();

            let server = &user_mcp_servers().mcp_servers["srv"];
            assert_eq!(server.command.as_deref(), Some("npx"));
            assert_eq!(
                server.args,
                Some(vec![
                    "server".to_string(),
                    "--".to_string(),
                    "--flag".to_string()
                ])
            );
        });
    }

    #[test]
    #[serial]
    fn mcp_add_writes_an_http_server_with_its_header() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        run_async(async {
            let mut ctx = repl_ctx();

            repl_command(
                &mut ctx,
                r#".mcp add docs --url https://docs.example.test/mcp --header "X-Team: docs""#,
            )
            .await
            .unwrap();

            let server = &user_mcp_servers().mcp_servers["docs"];
            assert_eq!(server.transport_type, mcp::McpTransportType::Http);
            assert_eq!(server.url.as_deref(), Some("https://docs.example.test/mcp"));
            assert_eq!(server.headers.as_ref().unwrap()["X-Team"], "docs");
        });
    }

    #[test]
    #[serial]
    fn mcp_add_of_an_existing_name_asks_and_force_overwrites() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install(&[]);
        run_async(async {
            let mut ctx = repl_ctx();
            repl_command(&mut ctx, ".mcp add notes -- python3 x.py")
                .await
                .unwrap();
            let declining = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
            ctx.prompter = declining.clone();

            repl_command(&mut ctx, ".mcp add notes -- python3 y.py")
                .await
                .unwrap();

            assert_eq!(declining.requests().len(), 1);
            assert_eq!(declining.requests()[0].action, PromptAction::Confirm);
            let server = &user_mcp_servers().mcp_servers["notes"];
            assert_eq!(server.args, Some(vec!["x.py".to_string()]));

            ctx.prompter = Arc::new(ScriptedPrompter::refusing());
            repl_command(&mut ctx, ".mcp add notes --force -- python3 y.py")
                .await
                .unwrap();

            let server = &user_mcp_servers().mcp_servers["notes"];
            assert_eq!(server.args, Some(vec!["y.py".to_string()]));
        });
    }

    #[tokio::test]
    async fn mcp_add_with_an_unknown_flag_names_it_and_shows_the_usage() {
        let mut ctx = repl_ctx();

        let err = repl_command(&mut ctx, ".mcp add notes --mcp-force")
            .await
            .unwrap_err()
            .to_string();

        let (reason, usage) = err.split_once('\n').unwrap();
        assert_eq!(reason, "unexpected argument '--mcp-force' found");
        assert!(usage.starts_with("Usage: .mcp add <name> "), "{usage}");
    }

    #[test]
    #[serial]
    fn mcp_add_help_flags_show_the_usage_and_write_nothing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        run_async(async {
            let mut ctx = repl_ctx();

            for line in [
                ".mcp add --help",
                ".mcp add -h",
                ".mcp add notes --help -- python3 x.py",
            ] {
                repl_command(&mut ctx, line)
                    .await
                    .unwrap_or_else(|e| panic!("{line}: {e}"));
            }

            assert!(!paths::mcp_config_file().exists());
        });
    }

    #[test]
    #[serial]
    fn mcp_add_keeps_a_help_flag_after_the_double_dash_for_the_server() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        run_async(async {
            let mut ctx = repl_ctx();

            repl_command(&mut ctx, ".mcp add srv -- tool --help")
                .await
                .unwrap();

            let server = &user_mcp_servers().mcp_servers["srv"];
            assert_eq!(server.command.as_deref(), Some("tool"));
            assert_eq!(server.args, Some(vec!["--help".to_string()]));
        });
    }

    #[tokio::test]
    async fn mcp_add_hints_follow_command_prefix() {
        let mut ctx = repl_ctx();
        with_app_config(&mut ctx, |config| {
            config.command_prefix = CommandPrefix::Slash
        });

        let err = repl_command(&mut ctx, "/mcp add srv --transport stdio")
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("`/mcp add NAME -- "), "got: {err}");
        assert!(!err.contains(".mcp add"), "got: {err}");
    }

    #[test]
    fn mcp_add_outcome_message_names_the_file_or_the_force_flag() {
        let added =
            mcp::manage::AddOutcome::Added(PathBuf::from("/home/me/.config/coyote/mcp.json"));
        assert_eq!(
            mcp_add_outcome_message("notes", &added),
            "✓ Added MCP server 'notes' to /home/me/.config/coyote/mcp.json\n\
             Restart coyote to load it."
        );
        assert_eq!(
            mcp_add_outcome_message("notes", &mcp::manage::AddOutcome::Declined),
            "Aborted. Use --force to overwrite without prompting."
        );
    }

    #[test]
    #[serial]
    fn mcp_add_errors_keep_their_cause() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl-mcp-add");
        let path = paths::mcp_config_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        run_async(async {
            let mut ctx = repl_ctx();

            let err = repl_command(&mut ctx, ".mcp add notes -- python3 x.py")
                .await
                .unwrap_err()
                .to_string();

            assert!(err.contains("failed to parse MCP config at"), "got: {err}");
            assert!(err.contains("line 1 column"), "got: {err}");
        });
    }

    fn write_config_agent(name: &str) {
        let agent_dir = paths::agent_data_dir(name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\n"),
        )
        .unwrap();
    }

    #[test]
    #[serial]
    fn run_command_without_an_agent_bails() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();

            let err = repl_command(&mut ctx, ".run x").await.unwrap_err();

            assert_eq!(err.to_string(), "No agent");
        });
    }

    #[test]
    #[serial]
    fn a_refused_or_failed_agent_command_keeps_the_seated_variables() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_agent_vars_kept");
        write_config_agent(&name);
        run_async(async {
            let mut ctx = repl_ctx();
            let started = AgentVariables::from([("pr".to_string(), "7".to_string())]);

            repl_command(&mut ctx, &format!(".agent {name} pr=7"))
                .await
                .unwrap();
            assert_eq!(ctx.agent_variables.as_ref(), Some(&started));

            for refused in [format!(".agent {name}"), format!(".agent {name} pr=9")] {
                repl_command(&mut ctx, &refused).await.unwrap_err();
                assert_eq!(ctx.agent_variables.as_ref(), Some(&started), "{refused}");
            }

            repl_command(&mut ctx, ".exit agent").await.unwrap();
            assert!(ctx.agent_variables.is_none());

            repl_command(&mut ctx, &format!(".agent {name}_missing pr=9"))
                .await
                .unwrap_err();
            assert!(ctx.agent.is_none());
            assert!(ctx.agent_variables.is_none());
        });
    }

    #[test]
    #[serial]
    fn run_command_rejects_a_config_agent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_config");
        write_config_agent(&name);
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();

            let err = repl_command(&mut ctx, ".run x").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(".run only applies to graph-based agents; '{name}' is a config agent")
            );
        });
    }

    #[test]
    #[serial]
    fn run_command_without_a_prompt_prints_usage_and_runs_nothing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_usage");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            repl_command(&mut ctx, ".run").await.unwrap();

            assert_eq!(ctx.last_graph_branch, None);
            assert!(ctx.session.as_ref().unwrap().messages().is_empty());
        });
    }

    /// A forced run never calls the model, so the real runner serves.
    #[test]
    #[serial]
    fn run_command_forces_the_run_branch_and_records_the_exchange() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            repl_command(&mut ctx, ".run hello").await.unwrap();

            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, true)));
            let session = ctx.session.as_ref().unwrap();
            let messages = session.messages();
            let [.., user, assistant] = messages else {
                panic!("expected the run exchange, got {messages:?}");
            };
            assert!(user.role.is_user());
            assert_eq!(user.content.to_text(), "hello");
            assert!(assistant.role.is_assistant());
            assert_eq!(assistant.content.to_text(), "hello");
            assert_eq!(session.last_run().unwrap().prompt, "hello");
        });
    }

    /// Without a session block there is no session and no branch to
    /// force: the graph simply runs and no branch is recorded.
    #[test]
    #[serial]
    fn run_command_on_a_blockless_graph_records_no_branch() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_blockless");
        write_graph_agent(&name, "");
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            assert!(ctx.session.is_none());

            repl_command(&mut ctx, ".run hello").await.unwrap();

            assert_eq!(ctx.last_graph_branch, None);
            assert!(ctx.session.is_none());
        });
    }

    /// A graph agent with no session block but a `carry:` list, whose
    /// script node folds the prompt onto the carried `said` value, so the
    /// second run's output shows what the first run left behind.
    #[cfg(unix)]
    fn write_blockless_carry_agent(name: &str) {
        let agent_dir = paths::agent_data_dir(name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("remember.sh"), "#!/bin/bash\necho '{}'\n").unwrap();
        std::fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\ncarry: [said]\ninitial_state:\n  said: \"\"\n  initial_prompt: \"\"\nstart: remember\nnodes:\n  remember:\n    type: script\n    script: remember.sh\n    state_updates:\n      said: \"{{{{said}}}}|{{{{initial_prompt}}}}\"\n    next: done\n  done:\n    type: end\n    output: \"{{{{said}}}}\"\n"
            ),
        )
        .unwrap();
    }

    /// Under a session, a block-less graph that carries state records its
    /// run like a block graph does, so the next `.run` starts from the
    /// carried value. No branch is classified or recorded on the way.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_command_on_a_blockless_carry_graph_reseeds_the_next_run_from_its_record() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_carry");
        write_blockless_carry_agent(&name);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            repl_command(&mut ctx, ".run first").await.unwrap();

            assert_eq!(ctx.last_graph_branch, None);
            let session = ctx.session.as_ref().unwrap();
            let first = session.last_run().expect("the carry graph records its run");
            assert_eq!(first.prompt, "first");
            assert_eq!(first.output, "|first");
            assert!(first.exposed.is_empty());
            assert_eq!(first.carried.get("said"), Some(&json!("|first")));
            let messages_after_first = session.messages().len();

            repl_command(&mut ctx, ".run second").await.unwrap();

            assert_eq!(ctx.last_graph_branch, None);
            let session = ctx.session.as_ref().unwrap();
            let messages = session.messages();
            assert_eq!(messages.len(), messages_after_first + 2);
            let [.., user, assistant] = messages else {
                panic!("expected the run exchange, got {messages:?}");
            };
            assert_eq!(user.content.to_text(), "second");
            assert_eq!(
                assistant.content.to_text(),
                "|first|second",
                "the second run starts from the value the first run carried"
            );
            let second = session.last_run().unwrap();
            assert_eq!(second.prompt, "second");
            assert_eq!(second.carried.get("said"), Some(&json!("|first|second")));
            assert_eq!(second.recorded_at_message_count, messages.len());
        });
    }

    /// `.run <prompt>` opens a fresh turn the way a plain prompt does: a
    /// paused auto-continue is resumed and the continuation count starts
    /// over, and the session copy of that state follows, so a later save
    /// does not carry the stale pause.
    #[test]
    #[serial]
    fn run_command_resumes_a_paused_auto_continue_like_a_plain_prompt() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_resume");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            ctx.edit_todos(|t| t.init("Ship feature"));
            ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
            ctx.edit_todos(|t| t.set_continues(3));
            ctx.edit_todos(|t| t.pause("Which database?"));
            assert_eq!(
                ctx.session.as_ref().unwrap().auto_continue_paused(),
                Some("Which database?")
            );

            repl_command(&mut ctx, ".run hello").await.unwrap();

            assert_eq!(ctx.todo().paused(), None);
            assert_eq!(ctx.todo().continues(), 0);
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.auto_continue_paused(), None);
            assert_eq!(session.last_run().unwrap().prompt, "hello");
        });
    }

    /// Leaves an auto-continue that only a user turn can restart: paused,
    /// with the count at the max. Returns the continuation text the turn
    /// sends once both are cleared.
    fn exhaust_and_pause_continues(ctx: &mut RequestContext) -> String {
        with_app_config(ctx, |config| {
            config.function_calling_support = true;
            config.auto_continue = true;
            config.max_auto_continues = 1;
        });
        ctx.edit_todos(|t| t.init("Ship feature"));
        ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
        ctx.edit_todos(|t| t.set_continues(1));
        ctx.edit_todos(|t| t.pause("Which database?"));
        format!(
            "{}\n\n{}",
            ctx.continue_policy().prompt,
            ctx.todo().list().render_for_model()
        )
    }

    #[test]
    #[serial]
    fn a_plain_line_resumes_a_paused_auto_continue_before_its_turn_runs() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = chat_capable_ctx(CommandPrefix::Dot);
            let continuation = exhaust_and_pause_continues(&mut ctx);

            repl_command(&mut ctx, "hello").await.unwrap();

            assert_eq!(ctx.todo().paused(), None);
            assert_eq!(ctx.todo().continues(), 0);
            let sent = &ctx.last_message.as_ref().unwrap().input;
            assert_eq!(sent.text(), continuation);
        });
    }

    /// A `.mesh` line typed under a graph agent with a session block is a
    /// command: it is parsed off the line before the prompt path, so it never
    /// reaches the run|chat classifier and records no run.
    #[test]
    #[serial]
    fn mesh_command_under_a_session_block_graph_agent_is_dispatched_not_classified() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_mesh_cmd_block");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            repl_command(&mut ctx, ".mesh config show").await.unwrap();

            assert_eq!(ctx.last_graph_branch, None);
            let session = ctx.session.as_ref().unwrap();
            assert!(session.last_run().is_none());
            assert!(session.messages().is_empty());
        });
    }

    /// The two `.run` paths that run no turn (the usage hint and the
    /// config-agent refusal) touch no turn state: a paused auto-continue
    /// stays paused and the continuation count is kept.
    #[test]
    #[serial]
    fn run_command_paths_that_run_nothing_leave_the_auto_continue_state_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let graph = unique("repl_run_cmd_keep_graph");
        write_graph_agent(&graph, SESSION_BLOCK);
        let config = unique("repl_run_cmd_keep_config");
        write_config_agent(&config);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &graph).await;
            ctx.edit_todos(|t| t.set_continues(3));
            ctx.edit_todos(|t| t.pause("Which database?"));

            repl_command(&mut ctx, ".run").await.unwrap();

            assert_eq!(ctx.todo().paused(), Some("Which database?"));
            assert_eq!(ctx.todo().continues(), 3);

            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &config, None, create_abort_signal())
                .await
                .unwrap();
            ctx.edit_todos(|t| t.set_continues(3));
            ctx.edit_todos(|t| t.pause("Which database?"));

            repl_command(&mut ctx, ".run x").await.unwrap_err();

            assert_eq!(ctx.todo().paused(), Some("Which database?"));
            assert_eq!(ctx.todo().continues(), 3);
        });
    }

    #[test]
    #[serial]
    fn undo_in_a_block_graph_agent_pops_the_run_exchange_and_its_record() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_undo_run");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            run_turn(&mut ctx, "do the thing").await;
            assert!(ctx.session.as_ref().unwrap().last_run().is_some());

            repl_command(&mut ctx, ".undo").await.unwrap();

            let session = ctx.session.as_ref().unwrap();
            assert!(!session.has_user_messages());
            assert!(session.last_run().is_none());
        });
    }

    /// The session-block gate answers before the "No session" bail would.
    #[test]
    #[serial]
    fn undo_in_a_blockless_graph_agent_bails_with_the_teaching_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_undo_blockless");
        write_graph_agent(&name, "");
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            assert!(ctx.session.is_none());

            let err = repl_command(&mut ctx, ".undo").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(
                    "Graph-based agent '{name}' has no `session:` block in its graph.yaml, so it cannot hold a session. Add a `session:` block (see the Graph Agents wiki page, \"Sessions\") to enable one."
                )
            );
        });
    }

    /// A multimodal exchange is undone like a text one. An image the
    /// session never recorded a file for cannot be given back, so only the
    /// text is.
    #[test]
    #[serial]
    fn undo_after_a_multimodal_exchange_gives_back_its_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_undo_multimodal");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            // Hand-built: no REPL path records a multimodal user message
            // under dry-run, so the session is written directly.
            ctx.session = Some(
                serde_yaml::from_str(indoc! {"
                    model: openai:fc-model
                    messages:
                      - role: user
                        content:
                          - type: text
                            text: describe this
                          - type: image_url
                            image_url:
                              url: data:image/png;base64,AAAA
                      - role: assistant
                        content: a picture
                "})
                .unwrap(),
            );

            repl_command(&mut ctx, ".undo").await.unwrap();

            assert_eq!(ctx.pending_prefill.as_deref(), Some("describe this"));
            assert!(ctx.pending_prefill_images.is_empty());
            assert!(ctx.session.as_ref().unwrap().messages().is_empty());
        });
    }

    /// Undoing a chat turn that followed the run pops only that exchange:
    /// the run's exchange and its `last_run` record stay, since the record
    /// is cleared only when the undone turn was the run itself.
    #[test]
    #[serial]
    fn usage_probe_undo_after_a_chat_turn_in_a_block_graph_agent_keeps_the_run_record() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_undo_chat_keeps_run");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            run_turn(&mut ctx, "do the thing").await;
            let after_run = ctx.session.as_ref().unwrap().messages().len();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();
            assert_eq!(
                ctx.session.as_ref().unwrap().messages().len(),
                after_run + 2
            );

            repl_command(&mut ctx, ".undo").await.unwrap();

            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), after_run);
            let [.., user, assistant] = session.messages() else {
                panic!("the run exchange must survive the undo");
            };
            assert_eq!(user.content.to_text(), "do the thing");
            assert_eq!(assistant.content.to_text(), "do the thing");
            assert_eq!(
                session.last_run().map(|run| run.prompt.as_str()),
                Some("do the thing"),
                "undoing the chat turn must not clear the run's record"
            );
        });
    }

    /// The REPL `.session <name>` arm follows the graph's `session:` block:
    /// it engages a session inside a graph agent that carries one, and
    /// bails with the teaching text (the same sentence `.undo` and
    /// `use_agent` use) inside one that does not.
    #[test]
    #[serial]
    fn usage_probe_session_command_follows_the_session_block_inside_a_graph_agent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let block = unique("repl_session_cmd_block");
        write_graph_agent(&block, SESSION_BLOCK);
        let blockless = unique("repl_session_cmd_blockless");
        write_graph_agent(&blockless, "");
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &block, None, create_abort_signal())
                .await
                .unwrap();
            assert!(ctx.session.is_none());

            repl_command(&mut ctx, ".session s").await.unwrap();

            assert_eq!(ctx.session.as_ref().map(|s| s.name()), Some("s"));
            assert_eq!(ctx.agent.as_ref().map(|a| a.name()), Some(block.as_str()));

            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &blockless, None, create_abort_signal())
                .await
                .unwrap();

            let err = repl_command(&mut ctx, ".session s").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(
                    "Graph-based agent '{blockless}' has no `session:` block in its graph.yaml, so it cannot hold a session. Add a `session:` block (see the Graph Agents wiki page, \"Sessions\") to enable one."
                )
            );
            assert!(ctx.session.is_none());
        });
    }

    /// A `.run` line whose argument is only whitespace has no prompt: it is
    /// the usage hint, not a graph run with an empty prompt.
    #[test]
    #[serial]
    fn usage_probe_run_command_with_only_whitespace_is_the_usage_hint() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_cmd_blank");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            for line in [".run ", ".run    ", ".run\t"] {
                repl_command(&mut ctx, line).await.unwrap();

                assert_eq!(ctx.last_graph_branch, None, "{line:?} must run nothing");
                assert!(
                    ctx.session.as_ref().unwrap().messages().is_empty(),
                    "{line:?} must record no exchange"
                );
                assert!(
                    ctx.session.as_ref().unwrap().last_run().is_none(),
                    "{line:?} must record no run"
                );
            }
        });
    }

    /// The chat request inlines the last run ahead of the user's text; the
    /// session stores the text as typed, under the block's instructions.
    #[test]
    #[serial]
    fn graph_chat_turn_sends_the_preamble_and_stores_the_bare_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_chat");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            run_turn(&mut ctx, "do the thing").await;
            let before = ctx.session.as_ref().unwrap().messages().len();

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let request = chats[0];
            assert!(request.with_session());
            let content = request.message_content().to_text();
            assert!(
                content.starts_with("Last graph run (completed "),
                "{content}"
            );
            assert!(content.contains("do the thing"), "{content}");
            assert!(content.ends_with("\n\nwhat happened?"), "{content}");
            let messages = request.build_messages().unwrap();
            assert!(matches!(messages[0].role, MessageRole::System));
            assert_eq!(messages[0].content.to_text(), "hi");

            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            let session = ctx.session.as_ref().unwrap();
            let stored = session.messages();
            assert_eq!(stored.len(), before + 2);
            let [.., user, assistant] = stored else {
                panic!("expected the chat exchange");
            };
            assert_eq!(user.content.to_text(), "what happened?");
            assert_eq!(assistant.content.to_text(), "about it");
            assert!(
                !stored
                    .iter()
                    .any(|m| m.content.to_text().contains("Last graph run")),
                "{stored:?}"
            );
            assert_eq!(
                session.last_run().unwrap().prompt,
                "do the thing",
                "a chat turn leaves the record alone"
            );
        });
    }

    /// A chat reply with tool calls loops through its tool rounds inside the
    /// same turn: one classification, no graph run.
    #[test]
    #[serial]
    fn graph_chat_turn_tool_rounds_are_not_reclassified() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_tools");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let results = vec![ToolResult::new(
                ToolCall::new("t".into(), json!({}), Some("id-1".into())),
                json!("ok"),
            )];
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner(
                "chat",
                vec![("calling a tool", results), ("done", vec![])],
                Arc::clone(&seen),
            );

            turn(&mut ctx, "look it up", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 2);
            assert!(chats[0].tool_calls().is_none());
            assert!(chats[1].tool_calls().is_some());
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            let session = ctx.session.as_ref().unwrap();
            assert!(session.last_run().is_none(), "the graph never ran");
            assert_eq!(session.messages().last().unwrap().content.to_text(), "done");
        });
    }

    /// `.regenerate` replays `last_message.input`: after a chat turn the
    /// last answer is replaced in place; after a run turn the graph runs
    /// again and its exchange replaces the last answer the same way.
    #[test]
    #[serial]
    fn graph_regenerate_replays_through_the_router() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_regen");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let app = Arc::clone(&ctx.app.config);
            run_turn(&mut ctx, "do the thing").await;
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("first", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();
            let before = ctx.session.as_ref().unwrap().messages().len();

            let mut replay = ctx.last_message.as_ref().unwrap().input.clone();
            replay.set_regenerate(ctx.extract_role(&app).unwrap());
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("second", vec![])], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                replay,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            assert!(chat_inputs(&seen)[0].regenerate());
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), before);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "second"
            );

            let seen = run_turn(&mut ctx, "do it again").await;
            assert_eq!(route_calls(&seen), 1);
            let before = ctx.session.as_ref().unwrap().messages().len();
            let mut replay = ctx.last_message.as_ref().unwrap().input.clone();
            replay.set_regenerate(ctx.extract_role(&app).unwrap());
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                replay,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(route_calls(&seen.lock()), 1, "the graph is re-routed");
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), before);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "do it again"
            );
            let last_run = session.last_run().unwrap();
            assert_eq!(last_run.prompt, "do it again");
            assert_eq!(last_run.recorded_at_message_count, before);
        });
    }

    #[test]
    #[serial]
    fn graph_continue_keeps_the_partial_output_on_the_chat_branch() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_continue");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("partial", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "tell me", None, &mut runner).await.unwrap();

            let LastMessage {
                mut input, output, ..
            } = ctx.last_message.clone().unwrap();
            assert_eq!(output, "partial");
            input.set_continue_output(&output);
            let seen: SeenInputs = Default::default();
            let mut runner =
                scripted_runner("chat", vec![(" and more", vec![])], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            let seen = seen.lock().clone();
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            assert_eq!(chats[0].continue_output(), Some("partial"));
            assert_eq!(
                ctx.session
                    .as_ref()
                    .unwrap()
                    .messages()
                    .last()
                    .unwrap()
                    .content
                    .to_text(),
                "partial and more"
            );
        });
    }

    /// A `.continue` the classifier sends to the run branch is a fresh
    /// exchange: the graph output is recorded as a new pair, not appended
    /// onto the reply the continue was extending.
    #[test]
    #[serial]
    fn graph_continue_routed_to_run_records_a_fresh_exchange() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_continue_run");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("partial", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "tell me", None, &mut runner).await.unwrap();
            let before = ctx.session.as_ref().unwrap().messages().len();

            let LastMessage {
                mut input, output, ..
            } = ctx.last_message.clone().unwrap();
            assert_eq!(output, "partial");
            input.set_continue_output(&output);
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(route_calls(&seen.lock()), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let session = ctx.session.as_ref().unwrap();
            let messages = session.messages();
            assert_eq!(messages.len(), before + 2, "{messages:?}");
            assert_eq!(messages[before - 1].content.to_text(), "partial");
            let [.., user, assistant] = messages else {
                panic!("expected the run exchange, got {messages:?}");
            };
            assert!(user.role.is_user());
            assert_eq!(user.content.to_text(), "tell me");
            assert!(assistant.role.is_assistant());
            assert_eq!(assistant.content.to_text(), "tell me");
            let last_run = session.last_run().expect("the run is recorded");
            assert_eq!(last_run.recorded_at_message_count, messages.len());
        });
    }

    /// A client that cannot be built fails the turn before any request:
    /// the caller sees the bare error and the session is untouched.
    #[test]
    fn preflight_failure_returns_the_bare_error_and_leaves_the_session_alone() {
        run_async(async {
            let mut ctx = repl_ctx();
            ctx.session = Some(Session::default());
            let input = Input::from_str(&ctx, "hi", None).unwrap();
            let expected = match input.create_client() {
                Ok(_) => panic!("the test AppState has no model to build a client for"),
                Err(err) => err.to_string(),
            };
            assert!(expected.contains("Invalid model"), "{expected}");

            let err = ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut repl_completion_runner(),
            )
            .await
            .unwrap_err();

            assert_eq!(err.to_string(), expected);
            assert!(err.downcast_ref::<PreflightError>().is_none());
            assert!(ctx.last_message.is_none());
            let session = ctx.session.as_ref().unwrap();
            assert!(session.messages().is_empty());
            assert!(!session.dirty());
        });
    }

    #[test]
    fn preflight_error_delegates_display_and_source() {
        let inner = || anyhow!("root cause").context("outer");
        let marked = anyhow::Error::new(PreflightError(inner()));

        assert_eq!(marked.to_string(), inner().to_string());
        assert_eq!(format!("{marked:#}"), format!("{:#}", inner()));
        let source = std::error::Error::source(&*marked).expect("the inner error's source");
        assert_eq!(source.to_string(), "root cause");
    }

    mod provider_refusal_tests {
        use super::*;

        fn refused() -> anyhow::Error {
            anyhow::Error::new(ProviderRefusal {
                category: Some("cyber".into()),
                explanation: Some("looks like an attack".into()),
            })
            .context("Failed to call chat-completions api")
        }

        #[test]
        #[serial]
        fn a_refused_turn_renders_one_line_and_leaves_the_session_alone() {
            let _guard = crate::testing::TestConfigDirGuard::new("repl");
            run_async(async {
                let mut ctx = repl_ctx();
                ctx.session = Some(Session::default());
                let mut answered = completion_runner(|input, ctx, _abort| {
                    ctx.before_chat_completion(input).unwrap();
                    boxed_completion(async { Ok(("first reply".to_string(), vec![])) })
                });
                turn(&mut ctx, "hello", None, &mut answered).await.unwrap();
                let recorded = exchange(&ctx);
                let tokens_before = ctx.session.as_ref().unwrap().tokens();
                // Runs the before-hook the real runner runs, so the refused input
                // is the last message when the error comes back.
                let mut runner = completion_runner(|input, ctx, _abort| {
                    ctx.before_chat_completion(input).unwrap();
                    boxed_completion(async { Err(refused()) })
                });

                let err = turn(&mut ctx, "scan this host", None, &mut runner)
                    .await
                    .unwrap_err();

                assert_eq!(
                    provider_refusal_line(&err).as_deref(),
                    Some(
                        "The model declined to answer (provider refusal: cyber). Rephrase the request or switch with .model <name>."
                    )
                );
                assert!(
                    ctx.last_message
                        .as_ref()
                        .is_none_or(|last| !last.continuous),
                    "a refused input is not offered to .regenerate"
                );
                let regenerate = run_repl_command(&mut ctx, create_abort_signal(), ".regenerate")
                    .await
                    .unwrap_err();
                assert_eq!(
                    format!("{regenerate:#}"),
                    "Unable to regenerate the response"
                );
                assert_eq!(exchange(&ctx), recorded);
                let session = ctx.session.as_ref().unwrap();
                assert_eq!(session.tokens(), tokens_before);
            });
        }

        #[test]
        #[serial]
        fn a_refusal_after_a_tool_round_keeps_the_round() {
            let _guard = crate::testing::TestConfigDirGuard::new("repl");
            run_async(async {
                let mut ctx = repl_ctx();
                ctx.session = Some(Session::default());
                let mut round = Some(vec![ToolResult::new(
                    ToolCall::new("t".into(), json!({}), Some("id-1".into())),
                    json!("ok"),
                )]);
                let mut runner = completion_runner(move |input, ctx, _abort| {
                    ctx.before_chat_completion(input).unwrap();
                    let reply = match round.take() {
                        Some(results) => Ok(("calling a tool".to_string(), results)),
                        None => Err(refused()),
                    };
                    boxed_completion(async move { reply })
                });

                let err = turn(&mut ctx, "scan this host", None, &mut runner)
                    .await
                    .unwrap_err();

                assert!(provider_refusal_line(&err).is_some(), "{err:#}");
                let exchange = exchange(&ctx);
                let roles: Vec<MessageRole> = exchange.iter().map(|(role, _)| *role).collect();
                assert_eq!(
                    roles,
                    [MessageRole::User, MessageRole::Tool, MessageRole::Assistant]
                );
                assert_eq!(exchange[2].1, "[Response interrupted due to error]");
            });
        }

        #[test]
        fn a_refusal_without_a_category_says_so() {
            let err = anyhow::Error::new(ProviderRefusal::default());

            assert_eq!(
                provider_refusal_line(&err).as_deref(),
                Some(
                    "The model declined to answer (provider refusal: no category given). \
                     Rephrase the request or switch with .model <name>."
                )
            );
        }

        #[test]
        fn any_other_turn_error_is_not_a_refusal_line() {
            assert_eq!(provider_refusal_line(&anyhow!("boom")), None);
        }
    }

    #[test]
    fn select_transport_quiets_the_classifier_and_keeps_the_streaming_split() {
        let mut ctx = repl_ctx();
        for stream in [true, false] {
            with_app_config(&mut ctx, |config| config.stream = stream);
            let route = Input::detached_with_role(&ctx, "q", Role::new(ROUTE_ROLE_NAME, "p"));
            assert_eq!(route.stream(), stream);
            assert!(matches!(select_transport(&route), Transport::Quiet));

            let other = Input::detached_with_role(&ctx, "q", Role::new("other", "p"));
            assert_eq!(other.stream(), stream);
            if stream {
                assert!(matches!(select_transport(&other), Transport::Streaming));
            } else {
                assert!(matches!(select_transport(&other), Transport::Plain));
            }
        }
    }

    #[test]
    fn classifier_retries_without_the_native_format_after_a_400() {
        run_async(async {
            let mut ctx = repl_ctx();
            with_app_config(&mut ctx, |config| {
                config.clients = vec![ClientConfig::OpenAIConfig(Default::default())];
            });
            let mut data = ModelData::new("structured");
            data.supports_structured_output = true;
            let mut session = Session::default();
            session.set_model(Model::from_config("openai", &[data]).remove(0));
            ctx.session = Some(session);
            let graph: graph::Graph = serde_yaml::from_str(&format!(
                "name: probe\n{SESSION_BLOCK}start: done\nnodes:\n  done:\n    type: end\n    output: done\n"
            ))
            .unwrap();
            let block = graph.session.clone().unwrap();
            let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let recorded = Arc::clone(&seen);
            let mut runner =
                repl_completion_runner_with(move |input: &Input, _client, _ctx, _abort| {
                    let mut seen = recorded.lock();
                    seen.push(input.role().structured_output().cloned());
                    let first = seen.len() == 1;
                    boxed_completion(async move {
                        if first {
                            Err(anyhow::Error::new(crate::client::ApiStatusError {
                                status: 400,
                                message: "response_format rejected".into(),
                                retry_after: None,
                            }))
                        } else {
                            Ok((r#"{"decision":"run"}"#.to_string(), vec![]))
                        }
                    })
                });

            let branch = graph::route::classify(
                &mut ctx,
                &graph,
                &block,
                "go",
                &create_abort_signal(),
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(branch, Branch::Run);
            let seen = seen.lock();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].as_ref().unwrap().name, "route_decision");
            assert!(seen[1].is_none());
        });
    }

    /// The before-hook records `last_message`, so taking it in each transport
    /// call shows which calls the hook ran before.
    #[test]
    fn repl_completion_runner_runs_the_before_hook_once_across_the_format_retry() {
        run_async(async {
            let mut ctx = repl_ctx();
            with_app_config(&mut ctx, |config| {
                config.clients = vec![ClientConfig::OpenAIConfig(Default::default())];
            });
            let mut data = ModelData::new("structured");
            data.supports_structured_output = true;
            let mut role = Role::new("r", "");
            role.set_model(Model::from_config("openai", &[data]).remove(0));
            role.set_structured_output(Some(
                crate::client::structured_output::StructuredOutputSpec {
                    name: "answer".to_string(),
                    schema: json!({"type": "object"}),
                },
            ));
            let input = Input::from_str(&ctx, "hi", Some(role)).unwrap();
            let hook_ran = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let recorded = Arc::clone(&hook_ran);
            let mut runner =
                repl_completion_runner_with(move |input: &Input, _client, ctx, _abort| {
                    recorded.lock().push(ctx.last_message.take().is_some());
                    let has_spec = input.role().structured_output().is_some();
                    boxed_completion(async move {
                        if has_spec {
                            Err(anyhow::Error::new(crate::client::ApiStatusError {
                                status: 400,
                                message: "response_format rejected".into(),
                                retry_after: None,
                            }))
                        } else {
                            Ok(("ok".to_string(), vec![]))
                        }
                    })
                });

            let (output, _) = runner(&input, &mut ctx, create_abort_signal())
                .await
                .unwrap();

            assert_eq!(output, "ok");
            assert_eq!(*hook_ran.lock(), vec![true, false]);
            assert!(ctx.native_format.rejected);
        });
    }

    #[test]
    fn repl_completion_runner_skips_the_before_hook_when_create_client_fails() {
        run_async(async {
            let mut ctx = repl_ctx();
            let input = Input::from_str(&ctx, "hi", None).unwrap();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&calls);
            let mut runner =
                repl_completion_runner_with(move |_input: &Input, _client, _ctx, _abort| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    boxed_completion(async { Ok(("unreachable".to_string(), vec![])) })
                });

            let err = runner(&input, &mut ctx, create_abort_signal())
                .await
                .expect_err("the test AppState has no model to build a client for");

            assert!(err.downcast_ref::<PreflightError>().is_some());
            assert!(format!("{err:#}").contains("Invalid model"), "{err:#}");
            assert!(ctx.last_message.is_none());
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn routing_line_names_the_branch() {
        assert!(graph::route::routing_line(Branch::Run).contains("routing: run"));
        assert!(graph::route::routing_line(Branch::Chat).contains("routing: chat"));
    }

    #[test]
    #[serial]
    fn graph_turn_events_carry_the_branch_and_how_it_was_chosen() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_hooks");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-branch-v3k";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;

            test_sink::drain();
            run_turn(&mut ctx, "do the thing").await;
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            let started = capture_for(marker, "turn.started");
            assert_eq!(graph_envs(&started), (None, None));
            let completed = capture_for(marker, "turn.completed");
            assert_eq!(graph_envs(&completed), (Some("run"), Some("classified")));

            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.started")),
                (None, None)
            );
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.completed")),
                (Some("chat"), Some("classified"))
            );

            // A forced run never calls the model, so the real runner serves.
            test_sink::drain();
            let input = Input::from_str(&ctx, "do it again", None).unwrap();
            ask_with_branch(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                Some(Branch::Run),
            )
            .await
            .unwrap();
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.completed")),
                (Some("run"), Some("forced"))
            );
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, true)));
        });
    }

    /// No hook carries the prompt itself; this pins that nothing a slotted
    /// turn hands its hooks leaks the image sentinel either.
    #[test]
    #[serial]
    fn hooks_of_a_turn_with_an_image_slot_carry_no_slot() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_slot_hooks");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        let image = paths::agent_data_dir(&name).join("shot.png");
        image::RgbaImage::new(1, 1)
            .save_with_format(&image, image::ImageFormat::Png)
            .unwrap();
        run_async(async {
            let marker = "slot-hooks-q8w";
            let events = [
                TURN_EVENTS.as_slice(),
                &["graph.node.started", "graph.node.completed"],
            ]
            .concat();
            let mut ctx = engage_graph_agent(ctx_with_hooks(&events, marker), &name).await;
            ctx.session
                .as_mut()
                .unwrap()
                .set_model(model_with_vision(true));
            let input = Input::from_files_with_image_slots(
                &ctx,
                &format!("see {IMAGE_SLOT} now"),
                vec![image.to_string_lossy().to_string()],
                None,
            )
            .await
            .unwrap();

            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            let captures: Vec<_> = test_sink::snapshot()
                .into_iter()
                .filter(|capture| capture.hook_name.starts_with(marker))
                .collect();
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert!(captures.len() > 2, "{captures:?}");
            for capture in &captures {
                assert!(
                    capture
                        .envs
                        .values()
                        .all(|value| !value.contains(IMAGE_SLOT)),
                    "{capture:?}"
                );
                assert!(
                    !capture
                        .payload
                        .as_deref()
                        .unwrap_or_default()
                        .contains(IMAGE_SLOT),
                    "{capture:?}"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn turn_events_omit_the_graph_vars_without_a_graph_agent() {
        let _sink = test_sink::install();
        run_async(async {
            let marker = "gt-nograph-h5r";
            let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
            ctx.session = Some(Session::default());
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![("hello", vec![])], Arc::clone(&seen));

            turn(&mut ctx, "hi", None, &mut runner).await.unwrap();

            assert_eq!(route_calls(&seen.lock()), 0);
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            for event in ["turn.started", "turn.completed"] {
                assert_eq!(
                    graph_envs(&capture_for(marker, event)),
                    (None, None),
                    "{event}"
                );
            }
            assert_eq!(ctx.last_graph_branch, None);
        });
    }

    /// A config agent has no graph, so its turns are never routed: the
    /// classifier is not called and neither turn event carries a branch.
    #[test]
    #[serial]
    fn turn_events_omit_the_graph_vars_with_a_config_agent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_config_agent");
        let agent_dir = paths::agent_data_dir(&name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\n{ADMIT_GLOBAL_HOOKS}"),
        )
        .unwrap();
        run_async(async {
            let marker = "gt-config-agent-m2d";
            let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            ctx.session = Some(Session::new_from_ctx(&ctx, &app, "config-chat").unwrap());
            assert!(graph::active_agent_graph_name(&ctx).is_none());
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![("hello", vec![])], Arc::clone(&seen));

            turn(&mut ctx, "hi", None, &mut runner).await.unwrap();

            assert_eq!(route_calls(&seen.lock()), 0);
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            for event in ["turn.started", "turn.completed"] {
                assert_eq!(
                    graph_envs(&capture_for(marker, event)),
                    (None, None),
                    "{event}"
                );
            }
            assert_eq!(ctx.last_graph_branch, None);
        });
    }

    #[test]
    #[serial]
    fn graph_turn_failed_event_carries_the_classified_chat_branch() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_chat_failed");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-chat-failed-p6n";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![], Arc::clone(&seen));

            let err = turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), "no scripted chat reply left");
            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            assert_eq!(chat_inputs(&seen).len(), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(graph_envs(&failed), (Some("chat"), Some("classified")));
            assert_eq!(
                failed.envs.get("COYOTE_ERROR").map(String::as_str),
                Some("no scripted chat reply left")
            );
        });
    }

    /// The classifier's one-shot failing before anything is sent: the turn
    /// errors with no branch recorded, the user's own input is still the
    /// last message, and the session is untouched.
    #[test]
    #[serial]
    fn graph_classifier_failure_leaves_the_users_input_as_the_last_message() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_classifier_down");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-classifier-down-k4w";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = {
                let seen = Arc::clone(&seen);
                // Runs the before-hook the real runner runs, so the route
                // input does displace `last_message` until it is restored.
                completion_runner(move |input, ctx, _abort| {
                    seen.lock().push(input.clone());
                    ctx.before_chat_completion(input).unwrap();
                    boxed_completion(async { Err(anyhow!("classifier down")) })
                })
            };

            let err = turn(&mut ctx, "is it done?", None, &mut runner)
                .await
                .unwrap_err();

            let chain = format!("{err:#}");
            assert!(
                chain.contains("Graph route classifier call failed"),
                "{chain}"
            );
            assert!(chain.contains("classifier down"), "{chain}");
            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            assert!(chat_inputs(&seen).is_empty());
            let last = ctx.last_message.as_ref().unwrap();
            assert_ne!(last.input.role().name(), ROUTE_ROLE_NAME);
            assert_eq!(last.input.bare_text(), "is it done?");
            assert!(last.continuous);
            assert_eq!(ctx.last_graph_branch, None);
            let session = ctx.session.as_ref().unwrap();
            assert!(session.messages().is_empty());
            assert!(session.last_run().is_none());
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(graph_envs(&failed), (None, None));
            assert_eq!(
                failed.envs.get("COYOTE_ERROR").map(String::as_str),
                Some(chain.as_str())
            );
        });
    }

    /// Today's production shape: a graph agent carries a session block but
    /// the REPL engages no session for it, so the turn is the plain graph
    /// run. The classifier is never consulted, no branch is recorded, and
    /// the turn events carry neither graph variable.
    #[test]
    #[serial]
    fn usage_probe_a_graph_agent_without_a_session_runs_plainly_and_records_no_branch() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_no_session");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-no-session-q8c";
            let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            assert!(ctx.session.is_none());
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            // A classifier that would say "chat" and a chat reply standing
            // by: neither may be consulted without a session.
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));

            turn(&mut ctx, "do the thing", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert!(seen.is_empty(), "no model call at all: {seen:?}");
            assert_eq!(ctx.last_graph_branch, None);
            let last = ctx
                .last_message
                .as_ref()
                .expect("the run is the last message");
            assert_eq!(last.input.bare_text(), "do the thing");
            assert_eq!(last.output, "do the thing");
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            for event in ["turn.started", "turn.completed"] {
                assert_eq!(
                    graph_envs(&capture_for(marker, event)),
                    (None, None),
                    "{event}"
                );
            }
        });
    }

    /// A branch left behind by an earlier graph turn is forgotten at the
    /// start of the next turn, so a plain turn's events never report it.
    #[test]
    #[serial]
    fn usage_probe_a_plain_turn_clears_a_stale_branch_before_its_events_fire() {
        let _sink = test_sink::install();
        run_async(async {
            let marker = "gt-stale-branch-w3f";
            let mut ctx = ctx_with_hooks(&TURN_EVENTS, marker);
            ctx.session = Some(Session::default());
            ctx.set_last_graph_branch(Branch::Chat, true);
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![("hello", vec![])], Arc::clone(&seen));

            turn(&mut ctx, "hi", None, &mut runner).await.unwrap();

            assert_eq!(route_calls(&seen.lock()), 0);
            assert_eq!(ctx.last_graph_branch, None);
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.completed")),
                (None, None)
            );
        });
    }

    /// Two runs in a row keep one record (the latest), and undoing walks the
    /// history back the way the record was written: undoing the chat that
    /// followed a run keeps the record, undoing the run itself drops it.
    #[test]
    #[serial]
    fn usage_probe_consecutive_runs_replace_the_record_and_undo_drops_it_with_its_exchange() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_runs_undo");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;

            run_turn(&mut ctx, "first").await;
            // The first exchange stored also lays down the role's leading
            // rows, so lengths are measured from here on.
            let base = ctx.session.as_ref().unwrap().messages().len() - 2;
            run_turn(&mut ctx, "second").await;
            {
                let session = ctx.session.as_ref().unwrap();
                assert_eq!(session.messages().len(), base + 4);
                let last_run = session.last_run().expect("the latest run is recorded");
                assert_eq!(last_run.prompt, "second");
                assert_eq!(last_run.output, "second");
                assert_eq!(last_run.recorded_at_message_count, base + 4);
            }

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();
            assert_eq!(ctx.session.as_ref().unwrap().messages().len(), base + 6);

            ctx.undo_last_exchange().unwrap();
            assert_eq!(ctx.pending_prefill.as_deref(), Some("what happened?"));
            {
                let session = ctx.session.as_ref().unwrap();
                assert_eq!(session.messages().len(), base + 4);
                assert_eq!(
                    session.last_run().map(|run| run.prompt.as_str()),
                    Some("second"),
                    "undoing the chat keeps the run's record"
                );
            }

            ctx.undo_last_exchange().unwrap();
            assert_eq!(ctx.pending_prefill.as_deref(), Some("second"));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), base + 2);
            assert!(
                session.last_run().is_none(),
                "undoing the run drops its record"
            );
            let [.., user, assistant] = session.messages() else {
                panic!("the first run's exchange stays");
            };
            assert_eq!(user.content.to_text(), "first");
            assert_eq!(assistant.content.to_text(), "first");
        });
    }

    /// A config agent whose model cannot be resolved: the error reaches the
    /// caller bare, exactly as `create_client` phrases it, and the session
    /// saved on disk before the turn is byte-identical afterwards.
    #[test]
    #[serial]
    fn usage_probe_preflight_failure_with_a_config_agent_leaves_the_saved_session_bytes_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_preflight_agent");
        let agent_dir = paths::agent_data_dir(&name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\n"),
        )
        .unwrap();
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            let mut session = Session::new_from_ctx(&ctx, &app, "cfg-chat").unwrap();
            session.set_save_session(Some(true));
            let path = ctx.sessions_dir_for(session.scope()).join("cfg-chat.yaml");
            session.save("cfg-chat", &path, true).unwrap();
            let saved = std::fs::read(&path).unwrap();
            assert!(!saved.is_empty());
            ctx.session = Some(session);
            let input = Input::from_str(&ctx, "hi", None).unwrap();
            let expected = input
                .create_client()
                .err()
                .expect("the test AppState has no client for the agent's model")
                .to_string();
            assert!(expected.contains("Invalid model"), "{expected}");

            let err = ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut repl_completion_runner(),
            )
            .await
            .unwrap_err();

            assert_eq!(err.to_string(), expected);
            assert!(err.downcast_ref::<PreflightError>().is_none());
            assert!(ctx.last_message.is_none());
            let session = ctx.session.as_ref().unwrap();
            assert!(!session.dirty());
            assert_eq!(std::fs::read(&path).unwrap(), saved);
            // Leaving the session rewrites nothing either.
            ctx.exit_session().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), saved);
        });
    }

    /// The real runner against a graph agent whose model cannot be
    /// resolved: the classifier's preflight fails the turn before any
    /// request, the failure names the classifier and the model, no branch is
    /// recorded, the session is untouched, and the user's own input (not the
    /// classifier's) stays the last message, as the before-hook on the
    /// original input runs ahead of the routing.
    #[test]
    #[serial]
    fn usage_probe_classifier_preflight_failure_records_no_branch_and_keeps_the_session() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_classifier_preflight");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-classifier-preflight-r2j";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            // The fixture's `set_model` already dirtied the session.
            let dirty_before = ctx.session.as_ref().unwrap().dirty();
            test_sink::drain();
            let input = Input::from_str(&ctx, "is it done?", None).unwrap();

            let err = ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut repl_completion_runner(),
            )
            .await
            .unwrap_err();

            let chain = format!("{err:#}");
            assert!(
                chain.contains("Graph route classifier call failed"),
                "{chain}"
            );
            assert!(chain.contains("Invalid model"), "{chain}");
            assert_eq!(ctx.last_graph_branch, None);
            let last = ctx.last_message.as_ref().expect("the user's input");
            assert_ne!(last.input.role().name(), ROUTE_ROLE_NAME);
            assert_eq!(last.input.bare_text(), "is it done?");
            assert!(last.continuous);
            let session = ctx.session.as_ref().unwrap();
            assert!(session.messages().is_empty());
            assert!(session.last_run().is_none());
            assert_eq!(session.dirty(), dirty_before);
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.failed")),
                (None, None)
            );
        });
    }

    /// A graph.yaml that turns unreadable after the agent was engaged fails
    /// the turn with the load error: no panic, no branch, nothing recorded.
    #[test]
    #[serial]
    fn usage_probe_a_graph_made_malformed_after_engaging_fails_the_turn_cleanly() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_malformed");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-malformed-n7v";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            std::fs::write(
                paths::agent_graph_file(&name),
                "name: [unterminated\nsession: {chat: {instructions: hi}\n",
            )
            .unwrap();
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![], Arc::clone(&seen));

            let err = turn(&mut ctx, "do the thing", None, &mut runner)
                .await
                .unwrap_err();

            let chain = format!("{err:#}");
            assert!(
                chain.contains(&format!("Failed to load graph.yaml for agent '{name}'")),
                "{chain}"
            );
            assert!(seen.lock().is_empty(), "nothing is classified or sent");
            assert_eq!(ctx.last_graph_branch, None);
            let session = ctx.session.as_ref().unwrap();
            assert!(session.messages().is_empty());
            assert!(session.last_run().is_none());
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(graph_envs(&failed), (None, None));
            assert_eq!(
                failed.envs.get("COYOTE_ERROR").map(String::as_str),
                Some(chain.as_str())
            );
        });
    }

    /// A forced chat never consults the classifier (a classifier that
    /// would have said "run" is ignored because it is never asked), carries
    /// the last run in its request, records the exchange, leaves the run's
    /// record alone, and tells hooks the branch was forced.
    #[test]
    #[serial]
    fn usage_probe_a_forced_chat_skips_the_classifier_and_marks_the_turn_forced() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_forced_chat");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-forced-chat-q8m";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            run_turn(&mut ctx, "do the thing").await;
            let before = ctx.session.as_ref().unwrap().messages().len();
            test_sink::drain();

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("run", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", Some(Branch::Chat), &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 0, "a forced branch is never classified");
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let content = chats[0].message_content().to_text();
            assert!(
                content.starts_with("Last graph run (completed "),
                "{content}"
            );
            assert!(content.ends_with("\n\nwhat happened?"), "{content}");
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, true)));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), before + 2);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "about it"
            );
            assert_eq!(
                session.last_run().map(|run| run.prompt.as_str()),
                Some("do the thing"),
                "a forced chat leaves the run's record alone"
            );
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.started")),
                (None, None)
            );
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.completed")),
                (Some("chat"), Some("forced"))
            );
        });
    }

    /// Ctrl-C during a classified chat completion ends the turn as
    /// interrupted, and that event carries the branch the way completed
    /// and failed do.
    #[test]
    #[serial]
    fn usage_probe_an_interrupted_chat_turn_reports_its_branch_on_turn_interrupted() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_interrupted_chat");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-interrupted-chat-w2p";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let recorder = Arc::clone(&seen);
            let mut runner = completion_runner(move |input, _ctx, abort| {
                recorder.lock().push(input.clone());
                let reply = if input.role().name() == ROUTE_ROLE_NAME {
                    Ok((r#"{"decision":"chat"}"#.to_string(), vec![]))
                } else {
                    // The user hits Ctrl-C while the answer is in flight.
                    abort.set_ctrlc();
                    Err(anyhow!("Aborted!"))
                };
                boxed_completion(async move { reply })
            });

            let result = turn(&mut ctx, "what happened?", None, &mut runner).await;

            assert!(result.is_err(), "the interrupted turn surfaces its abort");
            assert_eq!(route_calls(&seen.lock()), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            assert_eq!(turn_counts(marker), (1, 0, 1, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.interrupted")),
                (Some("chat"), Some("classified"))
            );
            // The interruption is recorded the way any REPL interruption is
            // (the user's text plus the placeholder answer), and even that
            // record carries none of the request's run artifact.
            let session = ctx.session.as_ref().unwrap();
            let stored = session.messages();
            assert!(
                stored
                    .iter()
                    .any(|m| m.role.is_user() && m.content.to_text() == "what happened?"),
                "{stored:?}"
            );
            assert!(
                !stored
                    .iter()
                    .any(|m| m.content.to_text().contains("Last graph run")),
                "{stored:?}"
            );
            assert!(session.last_run().is_none(), "the graph never ran");
        });
    }

    /// A saved run survives leaving the session: reloading the file in a
    /// fresh context brings the record back in step with the stored
    /// exchange, and the next chat turn inlines that run from disk under the
    /// block's instructions, storing only the typed text.
    #[test]
    #[serial]
    fn usage_probe_a_saved_run_is_recalled_by_a_chat_after_reloading_the_session() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_reload");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let app = repl_ctx().app.config.clone();
            let mut ctx = repl_ctx();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            let mut session = Session::new_from_ctx(&ctx, &app, "graph-chat").unwrap();
            // A client name the test model registry knows, so the saved id
            // resolves again on load.
            let mut data = ModelData::new("fc-model");
            data.supports_function_calling = true;
            session.set_model(Model::from_config("test-seeded", &[data]).remove(0));
            session.set_save_session(Some(true));
            let scope = session.scope();
            ctx.session = Some(session);

            run_turn(&mut ctx, "before the restart").await;
            let stored = ctx.session.as_ref().unwrap().messages().len();
            ctx.exit_session().unwrap();
            assert!(ctx.session.is_none());
            assert_eq!(ctx.last_graph_branch, None);
            let path = ctx.sessions_dir_for(scope).join("graph-chat.yaml");
            assert!(
                path.is_file(),
                "leaving saved the session at {}",
                path.display()
            );

            // A fresh context, as after restarting the binary.
            let mut ctx = repl_ctx();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            let loaded = Session::load_from_ctx(&ctx, &app, "graph-chat", &path, scope).unwrap();
            assert_eq!(loaded.messages().len(), stored);
            let run = loaded.last_run().expect("the run record was saved");
            assert_eq!(run.prompt, "before the restart");
            assert_eq!(run.output, "before the restart");
            assert_eq!(run.recorded_at_message_count, stored);
            ctx.session = Some(loaded);

            let seen: SeenInputs = Default::default();
            let mut runner =
                scripted_runner("chat", vec![("it echoed", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what did it say?", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let content = chats[0].message_content().to_text();
            assert!(
                content.starts_with("Last graph run (completed "),
                "{content}"
            );
            assert!(content.contains("before the restart"), "{content}");
            assert!(content.ends_with("\n\nwhat did it say?"), "{content}");
            let messages = chats[0].build_messages().unwrap();
            assert!(matches!(messages[0].role, MessageRole::System));
            assert_eq!(messages[0].content.to_text(), "hi");
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), stored + 2);
            let [.., user, assistant] = session.messages() else {
                panic!("expected the chat exchange");
            };
            assert_eq!(user.content.to_text(), "what did it say?");
            assert_eq!(assistant.content.to_text(), "it echoed");
            assert_eq!(
                session.last_run().map(|run| run.prompt.as_str()),
                Some("before the restart")
            );
        });
    }

    /// Leaving the session after a chat drops the branch with it: the next
    /// turn on the same graph agent runs plainly (no session, no
    /// classifier) and its events carry no graph vars.
    #[test]
    #[serial]
    fn usage_probe_leaving_the_session_after_a_chat_leaves_the_next_turn_unrouted() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_leave_after_chat");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let marker = "gt-leave-chat-d5r";
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &name).await;
            ctx.session.as_mut().unwrap().set_save_session(Some(false));
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("about it", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));

            ctx.exit_session().unwrap();
            assert_eq!(ctx.last_graph_branch, None);
            test_sink::drain();

            let seen: SeenInputs = Default::default();
            let mut runner =
                scripted_runner("chat", vec![("never sent", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "do the thing", None, &mut runner)
                .await
                .unwrap();

            assert!(seen.lock().is_empty(), "no classifier, no chat call");
            assert_eq!(ctx.last_graph_branch, None);
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            assert_eq!(
                graph_envs(&capture_for(marker, "turn.completed")),
                (None, None)
            );
            let last = ctx.last_message.as_ref().expect("the run's output");
            assert_eq!(last.output, "do the thing");
        });
    }

    /// The system message is fixed at the session's first exchange, so a
    /// session whose first turn ran the graph and one whose first turn was
    /// answered by the chat agent must record the same one: the chat
    /// agent's prompt, with the memory section sized for its tools either
    /// way. `prefix` and `session_model` put the graph agent on a model of
    /// the caller's choosing while the chat agent inherits a tool-calling
    /// one.
    fn assert_births_record_the_same_system_message(prefix: &str, session_model: Model) {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        write_global_memory_store();
        let name = unique("repl_birth");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, &format!("{CHAT_AGENT_BODY}memory: true\n"));
        write_delegating_graph_agent(&name, prefix, &chat_agent);
        run_async(async {
            let mut run_first =
                engage_delegating_graph_agent(repl_ctx(), &name, session_model.clone()).await;
            run_turn(&mut run_first, "do the thing").await;

            let mut chat_first =
                engage_delegating_graph_agent(repl_ctx(), &name, session_model).await;
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut chat_first, "hello", Some(Branch::Chat), &mut runner)
                .await
                .unwrap();

            let first_message = |ctx: &RequestContext| {
                let messages = ctx.session.as_ref().unwrap().messages().to_vec();
                assert!(matches!(messages[0].role, MessageRole::System));
                serde_json::to_value(&messages[0]).unwrap()
            };
            let born_by_run = first_message(&run_first);
            assert_eq!(born_by_run, first_message(&chat_first));
            let prompt = born_by_run["content"].as_str().unwrap();
            assert!(prompt.starts_with("Be brief."), "{prompt}");
            assert!(prompt.contains("<facts>"), "{prompt}");
            assert!(
                prompt.contains("The user prefers terse answers."),
                "{prompt}"
            );
            let memory_start = prompt.find("<memory>").expect("a memory section");
            let memory_end = prompt.find("</memory>").expect("a closed memory section");
            assert_eq!(
                &prompt[memory_start..memory_end],
                "<memory>\n<facts>\n# Memory\n- The user prefers terse answers.\n</facts>\n<catalogue>\n</catalogue>\n",
                "only the global index rides in, no workspace one"
            );
            assert!(prompt.contains("## Memory\n"), "{prompt}");
            assert!(!prompt.contains("## Memory (read-only)"), "{prompt}");
            assert_graph_agent_restored(&run_first, &name, &chat_agent);
            assert_graph_agent_restored(&chat_first, &name, &chat_agent);
        });
    }

    #[test]
    #[serial]
    fn delegated_births_record_the_same_system_message_with_tool_calling_models() {
        assert_births_record_the_same_system_message("", fc_model(SESSION_MODEL));
    }

    /// The graph agent and its session cannot call tools; the chat agent
    /// can, and it is the chat agent's model that sizes the memory section.
    #[test]
    #[serial]
    fn delegated_births_record_the_same_system_message_when_only_the_chat_agent_calls_tools() {
        assert_births_record_the_same_system_message(
            "model: test-seeded:plain\n",
            plain_model("plain-session"),
        );
    }

    /// The delegated chat request is the chat agent's ordinary REPL request:
    /// it declares the chat agent's whole pool and nothing of the graph
    /// agent's, and the before-hook the real runner runs records that pool
    /// as the turn's declared functions.
    #[test]
    #[serial]
    fn delegated_chat_request_declares_the_chat_agents_pool() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        write_global_memory_store();
        let name = unique("repl_pool");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, &format!("{CHAT_AGENT_BODY}memory: true\n"));
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let between_turns = Input::from_str(&ctx, "x", None).unwrap();
            let graph_names = between_turns.declared_function_names();
            assert!(graph_names.contains("a_probe"), "{graph_names:?}");
            assert!(!graph_names.contains("b_probe"), "{graph_names:?}");
            assert!(!graph_names.contains("local_hello"), "{graph_names:?}");

            let seen: SeenInputs = Default::default();
            let mut runner = completion_runner(|input, ctx, _abort| {
                seen.lock().push(input.clone());
                boxed_completion(async move {
                    ctx.before_chat_completion(input)?;
                    let reply = if input.role().name() == ROUTE_ROLE_NAME {
                        r#"{"decision":"chat"}"#
                    } else {
                        "hi"
                    };
                    Ok((reply.to_string(), vec![]))
                })
            });
            turn(&mut ctx, "hello", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let request = chats[0];
            assert!(request.with_session());
            assert!(request.with_agent());
            let names = request.declared_function_names();
            for expected in ["local_hello", "b_probe"] {
                assert!(names.contains(expected), "{expected} in {names:?}");
            }
            for prefix in [
                AGENT_FUNCTION_PREFIX,
                USER_FUNCTION_PREFIX,
                MEMORY_FUNCTION_PREFIX,
            ] {
                assert!(
                    names.iter().any(|n| n.starts_with(prefix)),
                    "{prefix}* in {names:?}"
                );
            }
            assert!(!names.contains("a_probe"), "{names:?}");
            let messages = request.build_messages().unwrap();
            assert!(messages[0].content.to_text().starts_with("Be brief."));
            let declared = &ctx.declared_function_names;
            for expected in ["local_hello", "b_probe"] {
                assert!(declared.contains(expected), "{expected} in {declared:?}");
            }
            assert!(!declared.contains("a_probe"), "{declared:?}");
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// The last run is inlined into the delegated chat request as a
    /// preamble to the typed text, for that request only: the session's
    /// messages keep the typed text alone and the run record stays put.
    #[test]
    #[serial]
    fn delegated_chat_turn_inlines_the_last_run_for_the_request_only() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_last_run");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            run_turn(&mut ctx, "do the thing").await;

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "typed", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            let content = chat_inputs(&seen)[0].message_content().to_text();
            assert!(
                content.starts_with("Last graph run (completed "),
                "{content}"
            );
            assert!(content.contains("do the thing"), "{content}");
            assert!(content.ends_with("\n\ntyped"), "{content}");
            let session = ctx.session.as_ref().unwrap();
            let persisted: Vec<String> = session
                .messages()
                .iter()
                .map(|m| m.content.to_text())
                .collect();
            assert!(
                !persisted.iter().any(|text| text.contains("Last graph run")),
                "{persisted:?}"
            );
            assert_eq!(session.last_run().unwrap().prompt, "do the thing");
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// A tool call evaluated inside the delegated turn runs the chat
    /// agent's binary from the chat agent's bin dir with the chat agent's
    /// variables in its environment; the classifier ran on the session's
    /// model while the chat request went to the chat agent's.
    #[test]
    #[serial]
    fn delegated_tool_call_runs_as_the_chat_agent() {
        assert!(CHAT_AGENT_TOOLS_SH.contains(SHIM_ON_PATH));
        if !bash_and_jq_available() {
            return;
        }
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_tool_call");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let seen: SeenInputs = Default::default();
            let probe: Arc<parking_lot::Mutex<Option<String>>> = Default::default();
            let mut runner = completion_runner(|input, ctx, _abort| {
                seen.lock().push(input.clone());
                let probe = Arc::clone(&probe);
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    *probe.lock() = Some(eval_local_hello(ctx).await?);
                    Ok(("done".to_string(), vec![]))
                })
            });

            turn(&mut ctx, "probe it", None, &mut runner).await.unwrap();

            let probe = probe.lock().clone().expect("the tool ran");
            assert_eq!(probe, format!("{chat_agent}|{SHIM_ON_PATH}|terse"));
            let seen = seen.lock().clone();
            let route = seen
                .iter()
                .find(|input| input.role().name() == ROUTE_ROLE_NAME)
                .unwrap();
            assert_eq!(route.role().model().id(), format!("openai:{SESSION_MODEL}"));
            assert_eq!(
                chat_inputs(&seen)[0].role().model().id(),
                format!("openai:{CHAT_AGENT_MODEL}")
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// Runs [`CHAT_AGENT_TOOLS_SH`]'s `local_hello` straight through bash
    /// as agent `name` with `tone` set to `terse` and `path` as the tool's
    /// PATH, returning the line it wrote. The fixture is sourced from a
    /// file so the function under test is the same body the chat agent's
    /// tool runs.
    fn probe_local_hello(scratch: &std::path::Path, name: &str, path: &std::ffi::OsStr) -> String {
        let script = scratch.join("tools.sh");
        std::fs::write(&script, CHAT_AGENT_TOOLS_SH).unwrap();
        let output = scratch.join(format!("{name}.out"));
        let _ = std::fs::remove_file(&output);
        let status = std::process::Command::new(crate::testing::bash_program().unwrap())
            .arg("-c")
            .arg(r#"source "$1"; local_hello"#)
            .arg("bash")
            .arg(&script)
            .env("PATH", path)
            .env("LLM_AGENT_NAME", name)
            .env("LLM_AGENT_VAR_TONE", "terse")
            .env("LLM_OUTPUT", &output)
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
        std::fs::read_to_string(&output).unwrap().trim().to_string()
    }

    /// Writes an executable shim named for agent `name` into
    /// `<root>/agents/<name>/bin` (`<name>.cmd` on Windows, `<name>` on
    /// unix) and returns that bin dir.
    fn write_agent_shim(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        let bin_dir = root.join("agents").join(name).join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        if cfg!(windows) {
            std::fs::write(bin_dir.join(format!("{name}.cmd")), "@echo off\r\n").unwrap();
        } else {
            let shim = bin_dir.join(name);
            std::fs::write(&shim, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        bin_dir
    }

    /// The negative control for the probe above: `local_hello`'s middle
    /// field reads `shim-on-path` only when a shim named for the agent
    /// resolves from an `agents/<name>/bin` dir on the tool's PATH; with
    /// that dir absent it reports what did resolve, so the probe can tell
    /// the chat agent's bin dir apart from any other PATH.
    #[test]
    fn local_hello_reports_missing_without_the_agents_bin_dir_on_path() {
        if !bash_and_jq_available() {
            return;
        }
        let name = unique("repl_shim_probe");
        let scratch = std::env::temp_dir().join(unique("coyote-shim-probe"));
        let empty_dir = scratch.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();

        assert_eq!(
            probe_local_hello(&scratch, &name, empty_dir.as_os_str()),
            format!("{name}|missing:none|terse")
        );

        let bin_dir = write_agent_shim(&scratch, &name);
        let path = std::env::join_paths([bin_dir.as_path(), empty_dir.as_path()]).unwrap();
        assert_eq!(
            probe_local_hello(&scratch, &name, &path),
            format!("{name}|{SHIM_ON_PATH}|terse")
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A classified run turn never sees the chat agent's model: the
    /// classifier runs on the session's, and an llm node, building its
    /// input from the same context with the graph agent in the slot, would
    /// too. The graph's nodes complete through their own transport rather
    /// than the REPL's runner, so the runner pins the classifier's call
    /// alone; the delegated chat turn that follows is the only call that
    /// goes to the chat agent's model.
    #[test]
    #[serial]
    fn run_turn_classifies_on_the_session_model_and_only_the_delegated_chat_uses_the_chat_agents() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_run_model");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let session_model = format!("openai:{SESSION_MODEL}");
            let chat_agent_model = format!("openai:{CHAT_AGENT_MODEL}");

            let seen = run_turn(&mut ctx, "do the thing").await;

            assert_eq!(route_calls(&seen), 1);
            assert_eq!(
                seen.len(),
                1,
                "an echo graph makes no model call of its own"
            );
            assert_eq!(seen[0].role().model().id(), session_model);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let node_input = Input::from_str(&ctx, "node prompt", ctx.role.clone()).unwrap();
            assert_eq!(node_input.role().model().id(), session_model);
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let route = seen
                .iter()
                .find(|input| input.role().name() == ROUTE_ROLE_NAME)
                .unwrap();
            assert_eq!(route.role().model().id(), session_model);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            assert_eq!(chats[0].role().model().id(), chat_agent_model);
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// An auto-continue re-entry inside the delegated turn is rebuilt with
    /// the chat agent still in the slot, so it declares the chat agent's
    /// pool too.
    #[test]
    #[serial]
    fn delegated_auto_continue_reentry_declares_the_chat_agents_pool() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_reentry");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let seen: SeenInputs = Default::default();
            let mut runner = completion_runner(|input, ctx, _abort| {
                seen.lock().push(input.clone());
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                let chat_calls = chat_inputs(&seen.lock()).len();
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    if chat_calls == 1 {
                        ctx.edit_todos(|t| t.init("finish the probe"));
                        ctx.edit_todos(|t| t.add("one more step", None)).unwrap();
                        return Ok(("working".to_string(), vec![]));
                    }
                    ctx.edit_todos(|t| t.mark_done(1)).unwrap();
                    Ok(("done".to_string(), vec![]))
                })
            });

            turn(&mut ctx, "start", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 2);
            let reentry = chats[1];
            assert!(
                reentry.text().starts_with(DEFAULT_CONTINUATION_PROMPT),
                "{}",
                reentry.text()
            );
            let names = reentry.declared_function_names();
            assert!(names.contains("local_hello"), "{names:?}");
            assert!(names.contains("b_probe"), "{names:?}");
            assert!(!names.contains("a_probe"), "{names:?}");
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// Registers a child agent that never finishes on the context's
    /// supervisor, giving the turn-end guardrail a pending task to remind
    /// about. Spawned on the runtime the turn runs on, so it is dropped
    /// with it.
    fn register_running_child(ctx: &RequestContext, id: &str) {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        let id_owned = id.to_string();
        let join_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(AgentResult {
                id: id_owned,
                agent_name: "child".to_string(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        ctx.supervisor
            .as_ref()
            .expect("the chat agent can spawn, so a supervisor was built")
            .write()
            .register(AgentHandle {
                id: id.to_string(),
                agent_name: "child".to_string(),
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
    }

    /// The pending-task guardrail's reminder inside the delegated turn is
    /// rebuilt with the chat agent still in the slot, so it declares the
    /// chat agent's pool too.
    #[test]
    #[serial]
    fn delegated_guardrail_reentry_declares_the_chat_agents_pool() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_guardrail_reentry");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let seen: SeenInputs = Default::default();
            let mut runner = completion_runner(|input, ctx, _abort| {
                seen.lock().push(input.clone());
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                let chat_calls = chat_inputs(&seen.lock()).len();
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    if chat_calls == 1 {
                        register_running_child(ctx, "child_1");
                        return Ok(("spawned".to_string(), vec![]));
                    }
                    ctx.supervisor
                        .as_ref()
                        .unwrap()
                        .write()
                        .take("child_1")
                        .expect("the child is still registered");
                    Ok(("collected".to_string(), vec![]))
                })
            });

            turn(&mut ctx, "start", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 2);
            let reentry = chats[1];
            assert!(
                reentry.text().starts_with("[SYSTEM GUARDRAIL]"),
                "{}",
                reentry.text()
            );
            assert!(reentry.text().contains("child_1"), "{}", reentry.text());
            let names = reentry.declared_function_names();
            assert!(names.contains("local_hello"), "{names:?}");
            assert!(names.contains("b_probe"), "{names:?}");
            assert!(!names.contains("a_probe"), "{names:?}");
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// Every way out of a delegated turn puts the graph agent back: a
    /// completed turn, a preflight failure, a failed completion, and an
    /// error raised while the loop rebuilds its next input.
    #[test]
    #[serial]
    fn delegated_turn_restores_the_graph_agent_on_every_exit() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_exits");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "hello", None, &mut runner).await.unwrap();
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            let mut runner = completion_runner(|input, _ctx, _abort| {
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    Err(anyhow::Error::new(PreflightError(anyhow!("no client"))))
                })
            });
            let err = turn(&mut ctx, "hello", None, &mut runner)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "no client");
            assert!(err.downcast_ref::<PreflightError>().is_none());
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![], Arc::clone(&seen));
            let err = turn(&mut ctx, "hello", None, &mut runner)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("no scripted chat reply left"),
                "{err:#}"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // The reply leaves a todo open, so the loop rebuilds an
            // auto-continue input; the skill the reply enabled is not
            // installed, so that rebuild fails inside the loop.
            let mut runner = completion_runner(|input, ctx, _abort| {
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    with_app_config(ctx, |config| {
                        config.enabled_skills = Some(vec!["not-installed".to_string()]);
                    });
                    ctx.edit_todos(|t| t.init("keep going"));
                    ctx.edit_todos(|t| t.add("one more step", None)).unwrap();
                    Ok(("working".to_string(), vec![]))
                })
            });
            let err = turn(&mut ctx, "hello", None, &mut runner)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("enabled_skills references skill 'not-installed'"),
                "{err:#}"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// Regenerating a delegated answer replays through the router: the
    /// classifier runs again, the request is rebuilt as the chat agent's,
    /// and the new answer replaces the old one in place.
    #[test]
    #[serial]
    fn delegated_regenerate_reclassifies_and_replaces_the_answer() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_regen_delegate");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let app = Arc::clone(&ctx.app.config);
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("first", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap();
            let before = ctx.session.as_ref().unwrap().messages().len();

            let mut replay = ctx.last_message.as_ref().unwrap().input.clone();
            replay.set_regenerate(ctx.extract_role(&app).unwrap());
            let mut runner = scripted_runner("chat", vec![("second", vec![])], Arc::clone(&seen));
            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                replay,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 2);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 2);
            assert!(!chats[0].regenerate());
            assert!(chats[1].regenerate());
            assert!(chats[1].declared_function_names().contains("local_hello"));
            assert!(!chats[1].declared_function_names().contains("a_probe"));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), before);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "second"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// The turn events stay the graph agent's and name the chat agent in
    /// `COYOTE_GRAPH_CHAT_AGENT`; a tool fired inside the delegated turn
    /// runs under the chat agent's hooks as the chat agent.
    #[test]
    #[serial]
    fn delegated_turn_hooks_name_both_agents() {
        if !bash_and_jq_available() {
            return;
        }
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-q4m";
        let name = unique("repl_delegate_hooks");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(
            &chat_agent,
            &format!(
                "{CHAT_AGENT_BODY}hooks:\n  tool.started:\n    - name: {marker}-tool.started\n      command: \"true\"\n"
            ),
        );
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            let mut runner = completion_runner(|input, ctx, _abort| {
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    eval_local_hello(ctx).await?;
                    Ok(("done".to_string(), vec![]))
                })
            });

            turn(&mut ctx, "probe it", None, &mut runner).await.unwrap();

            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            let started = capture_for(marker, "turn.started");
            assert_eq!(started.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert!(!started.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            let completed = capture_for(marker, "turn.completed");
            assert_eq!(completed.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                completed.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent)
            );
            assert_eq!(graph_envs(&completed), (Some("chat"), Some("classified")));
            let tool_started = capture_for(marker, "tool.started");
            assert_eq!(
                tool_started.envs.get("COYOTE_AGENT_NAME"),
                Some(&chat_agent)
            );
            assert_eq!(
                tool_started
                    .envs
                    .get("COYOTE_TOOL_NAME")
                    .map(String::as_str),
                Some("local_hello")
            );

            // A run turn names no chat agent.
            test_sink::drain();
            run_turn(&mut ctx, "do the thing").await;
            let completed = capture_for(marker, "turn.completed");
            assert!(!completed.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            assert_eq!(graph_envs(&completed), (Some("run"), Some("classified")));
        });
    }

    /// `chat.agent` added to the graph after the agent was engaged finds no
    /// chat agent to swap in: the turn is refused with a hint rendered in
    /// the configured command prefix, and the graph agent stays put.
    #[test]
    #[serial]
    fn delegated_chat_bails_when_the_block_gained_its_chat_agent_after_engage() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        for (prefix, exit_hint, agent_hint) in [
            (CommandPrefix::Dot, "'.exit agent'", ".agent"),
            (CommandPrefix::Slash, "'/exit agent'", "/agent"),
        ] {
            let name = unique("repl_late_delegate");
            write_graph_agent(&name, SESSION_BLOCK);
            run_async(async {
                let mut ctx = repl_ctx();
                with_app_config(&mut ctx, |config| config.command_prefix = prefix);
                let mut ctx = engage_graph_agent(ctx, &name).await;
                assert!(ctx.delegate.is_none());
                write_delegating_graph_agent(&name, "", &chat_agent);

                let seen: SeenInputs = Default::default();
                let mut runner = scripted_runner("chat", vec![], Arc::clone(&seen));
                let err = turn(&mut ctx, "hello", Some(Branch::Chat), &mut runner)
                    .await
                    .unwrap_err();

                let text = format!("{err:#}");
                assert!(
                    text.contains("session.chat.agent changed since the agent was engaged"),
                    "{text}"
                );
                assert!(text.contains(exit_hint), "{text}");
                assert!(
                    text.contains(&format!("'{agent_hint} {name} graph-chat'")),
                    "{text}"
                );
                assert!(seen.lock().is_empty());
                assert_eq!(ctx.agent.as_ref().unwrap().name(), name);
                assert!(ctx.delegate.is_none());
                assert!(ctx.session.as_ref().unwrap().messages().is_empty());
            });
        }
    }

    /// `chat.agent` renamed in the graph after the agent was engaged names
    /// an agent other than the one parked beside the graph agent: the turn
    /// is refused the same way, nothing is swapped in, and the parked chat
    /// agent is left exactly as engaged.
    #[test]
    #[serial]
    fn delegated_chat_bails_when_the_block_renamed_its_chat_agent_after_engage() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_renamed_delegate");
        let chat_agent = unique("repl_chat_agent");
        let renamed = unique("repl_renamed_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_chat_agent(&renamed, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            write_delegating_graph_agent(&name, "", &renamed);

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![], Arc::clone(&seen));
            let err = turn(&mut ctx, "hello", Some(Branch::Chat), &mut runner)
                .await
                .unwrap_err();

            let text = format!("{err:#}");
            assert!(
                text.contains("session.chat.agent changed since the agent was engaged"),
                "{text}"
            );
            assert!(text.contains("'.exit agent'"), "{text}");
            assert!(text.contains(&format!("'.agent {name} s'")), "{text}");
            assert!(seen.lock().is_empty());
            assert!(ctx.session.as_ref().unwrap().messages().is_empty());
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
            assert_eq!(ctx.delegate.as_ref().unwrap().name, chat_agent);
        });
    }

    /// The renamed-key refusal reads the block as it is on disk at each
    /// turn and nothing else: its hint follows the configured command
    /// prefix, a `.regenerate` that meets it leaves the exchange it would
    /// have replaced untouched, and once the block names the parked chat
    /// agent again the very next turn is delegated with no re-engage.
    #[test]
    #[serial]
    fn usage_probe_renamed_chat_agent_refusal_follows_the_prefix_and_lifts_when_the_block_is_restored()
     {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_renamed_slash");
        let chat_agent = unique("repl_chat_agent");
        let renamed = unique("repl_renamed_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_chat_agent(&renamed, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx = repl_ctx();
            with_app_config(&mut ctx, |config| {
                config.command_prefix = CommandPrefix::Slash
            });
            let mut ctx = engage_delegating_graph_agent(ctx, &name, fc_model(SESSION_MODEL)).await;
            let app = Arc::clone(&ctx.app.config);

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("first", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap();
            let snapshot = |ctx: &RequestContext| -> Vec<String> {
                let session = ctx.session.as_ref().unwrap();
                session
                    .messages()
                    .iter()
                    .map(|m| format!("{m:?}"))
                    .collect()
            };
            let recorded = snapshot(&ctx);
            let last = ctx.session.as_ref().unwrap().messages().last().unwrap();
            assert_eq!(last.content.to_text(), "first");

            write_delegating_graph_agent(&name, "", &renamed);

            // A regenerate of the delegated answer meets the refusal: the
            // chat agent's model is never called and the old exchange stays.
            let mut replay = ctx.last_message.as_ref().unwrap().input.clone();
            replay.set_regenerate(ctx.extract_role(&app).unwrap());
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("never", vec![])], Arc::clone(&seen));
            let err = ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                replay,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("session.chat.agent changed since the agent was engaged"),
                "{text}"
            );
            assert!(text.contains("'/exit agent'"), "{text}");
            assert!(text.contains(&format!("'/agent {name} s'")), "{text}");
            assert!(!text.contains("'."), "{text}");
            {
                let seen = seen.lock();
                assert_eq!(
                    route_calls(&seen),
                    1,
                    "the classifier still ran on the session model"
                );
                assert!(chat_inputs(&seen).is_empty());
            }
            assert_eq!(snapshot(&ctx), recorded);
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // The block names the parked chat agent again: delegated as before.
            write_delegating_graph_agent(&name, "", &chat_agent);
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("second", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "and now?", None, &mut runner).await.unwrap();
            let seen = seen.lock().clone();
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            assert_eq!(
                chats[0].role().model().id(),
                format!("openai:{CHAT_AGENT_MODEL}")
            );
            assert!(chats[0].declared_function_names().contains("local_hello"));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), recorded.len() + 2);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "second"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// The renamed-key refusal teaches a remedy; following it works. After
    /// one delegated exchange under the engaged chat agent the block names
    /// another agent: the turn is refused, `.exit agent` lets go of the
    /// parked one, and `.agent <A> s` resumes the same non-empty session
    /// under the newly named agent, which answers the very next chat turn
    /// with its own pool, model and instructions on top of the transcript
    /// recorded under its predecessor.
    #[test]
    #[serial]
    fn usage_probe_following_the_refusals_remedy_re_engages_under_the_renamed_chat_agent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_remedy");
        let chat_agent = unique("repl_chat_agent");
        let renamed = unique("repl_renamed_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_global_tool("c_probe");
        write_chat_agent(
            &renamed,
            "instructions: Speak up.\nglobal_tools:\n  - c_probe.sh\nvariables:\n  - name: tone\n    description: How to speak\n",
        );
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            // The session must come back from disk, so it sits on a model the
            // app can resolve on resume rather than the synthetic fixture one.
            let ctx = repl_ctx();
            let session_model = Model::retrieve_model(
                &ctx.app.config,
                "test-seeded:session-model",
                crate::client::ModelType::Chat,
            )
            .unwrap();
            let mut ctx = engage_delegating_graph_agent(ctx, &name, session_model).await;
            let app = Arc::clone(&ctx.app.config);
            ctx.session.as_mut().unwrap().set_save_session(Some(true));

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("first", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap();
            {
                let seen = seen.lock();
                let names = chat_inputs(&seen)[0].declared_function_names();
                assert!(names.contains("b_probe"), "{names:?}");
                assert!(!names.contains("c_probe"), "{names:?}");
            }
            let recorded = ctx.session.as_ref().unwrap().messages().len();
            assert_eq!(
                ctx.session.as_ref().unwrap().chat_agent(),
                Some(chat_agent.as_str())
            );

            write_delegating_graph_agent(&name, "", &renamed);
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("never", vec![])], Arc::clone(&seen));
            let err = turn(&mut ctx, "again?", None, &mut runner)
                .await
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("'.exit agent'"), "{text}");
            assert!(text.contains(&format!("'.agent {name} s'")), "{text}");
            assert!(chat_inputs(&seen.lock()).is_empty());

            // The remedy, as taught.
            ctx.exit_agent(&app).unwrap();
            assert!(ctx.agent.is_none());
            assert!(ctx.delegate.is_none());
            assert!(ctx.session.is_none());
            ctx.use_agent(&app, &name, Some("s"), create_abort_signal())
                .await
                .unwrap();
            {
                let session = ctx.session.as_ref().unwrap();
                assert_eq!(session.messages().len(), recorded, "the session resumed");
                assert_eq!(session.chat_agent(), Some(renamed.as_str()));
                assert!(session.chat_agent_instructions().starts_with("Speak up."));
                assert_eq!(session.model().id(), "test-seeded:session-model");
                let delegate = ctx.delegate.as_ref().expect("the renamed agent is parked");
                assert_eq!(delegate.name, renamed);
                assert_eq!(
                    delegate.agent.variables().get("tone").map(String::as_str),
                    Some("terse")
                );
            }

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("second", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "and now?", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let names = chats[0].declared_function_names();
            assert!(names.contains("c_probe"), "{names:?}");
            assert!(names.contains("local_hello"), "{names:?}");
            assert!(!names.contains("b_probe"), "{names:?}");
            assert!(!names.contains("a_probe"), "{names:?}");
            assert_eq!(
                chats[0].role().model().id(),
                format!("openai:{CHAT_AGENT_MODEL}")
            );
            assert!(chats[0].role().prompt().starts_with("Speak up."));
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.messages().len(), recorded + 2);
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "second"
            );
            assert_graph_agent_restored(&ctx, &name, &renamed);
        });
    }

    /// A refused chat turn still brackets as a chat turn: the renamed-key
    /// refusal fails the turn with the ENGAGED chat agent's name beside the
    /// graph agent's, not the name the block now carries, while the
    /// gained-key refusal, with nothing parked, names no chat agent.
    #[test]
    #[serial]
    fn usage_probe_a_refused_chat_turn_fails_naming_the_engaged_chat_agent_if_any() {
        if !bash_and_jq_available() {
            return;
        }
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-refused-p7q";
        let name = unique("repl_refused_hooks");
        let chat_agent = unique("repl_chat_agent");
        let renamed = unique("repl_renamed_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_chat_agent(&renamed, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        let late = unique("repl_late_hooks");
        write_graph_agent(&late, &format!("{ADMIT_GLOBAL_HOOKS}{SESSION_BLOCK}"));
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &renamed);
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("never", vec![])], Arc::clone(&seen));

            let err = turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap_err();

            assert!(
                format!("{err:#}")
                    .contains("session.chat.agent changed since the agent was engaged")
            );
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(failed.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                failed.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent),
                "the engaged agent, not the block's new name"
            );
            assert_eq!(graph_envs(&failed), (Some("chat"), Some("classified")));
            assert!(
                failed
                    .envs
                    .get("COYOTE_ERROR")
                    .is_some_and(|e| e.contains("session.chat.agent changed")),
                "{:?}",
                failed.envs.get("COYOTE_ERROR")
            );
            assert!(chat_inputs(&seen.lock()).is_empty());
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // The key gained after engage: a refusal with nothing parked.
            test_sink::drain();
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &late).await;
            write_delegating_graph_agent(&late, ADMIT_GLOBAL_HOOKS, &chat_agent);
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("never", vec![])], Arc::clone(&seen));
            let err = turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}")
                    .contains("session.chat.agent changed since the agent was engaged")
            );
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(failed.envs.get("COYOTE_AGENT_NAME"), Some(&late));
            assert!(!failed.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            assert_eq!(graph_envs(&failed), (Some("chat"), Some("classified")));
            assert!(ctx.delegate.is_none());
            assert_eq!(ctx.agent.as_ref().unwrap().name(), late);
        });
    }

    /// The inverse of the late `chat.agent`: the key dropped from the block
    /// after engage. The turn runs inline as any block does, with the graph
    /// agent in the slot the whole time, while the parked chat agent keeps
    /// answering for the chat configuration (its memory preference), so
    /// `turn.completed` still names it in `COYOTE_GRAPH_CHAT_AGENT`.
    #[test]
    #[serial]
    fn usage_probe_delegated_block_dropping_its_chat_agent_runs_inline_with_the_delegate_parked() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-dropped-n8r";
        write_global_memory_store();
        let name = unique("repl_dropped_delegate");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, &format!("{CHAT_AGENT_BODY}memory: true\n"));
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            assert!(
                ctx.memory_config().enabled,
                "the parked chat agent has memory on"
            );
            let graph_names: HashSet<String> = ctx
                .agent
                .as_ref()
                .unwrap()
                .functions()
                .declarations()
                .iter()
                .map(|decl| decl.name.clone())
                .collect();
            write_graph_agent(&name, &format!("{ADMIT_GLOBAL_HOOKS}{SESSION_BLOCK}"));
            test_sink::drain();

            let seen: SeenInputs = Default::default();
            let observed: Arc<parking_lot::Mutex<Option<(String, String, bool)>>> =
                Default::default();
            let mut runner = completion_runner(|input, ctx, _abort| {
                seen.lock().push(input.clone());
                let observed = Arc::clone(&observed);
                let is_route = input.role().name() == ROUTE_ROLE_NAME;
                boxed_completion(async move {
                    if is_route {
                        return Ok((r#"{"decision":"chat"}"#.to_string(), vec![]));
                    }
                    *observed.lock() = Some((
                        ctx.agent.as_ref().unwrap().name().to_string(),
                        ctx.chat_agent().unwrap().name().to_string(),
                        ctx.delegate.as_ref().unwrap().parked.is_none(),
                    ));
                    Ok(("inline".to_string(), vec![]))
                })
            });

            turn(&mut ctx, "hello", None, &mut runner).await.unwrap();

            let (slot, authority, parked_untouched) =
                observed.lock().clone().expect("the chat call ran");
            assert_eq!(slot, name, "the graph agent answers an inline block");
            assert_eq!(
                authority, chat_agent,
                "the parked chat agent is still the authority"
            );
            assert!(parked_untouched);
            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1);
            let chats = chat_inputs(&seen);
            assert_eq!(chats.len(), 1);
            let request = chats[0];
            assert_eq!(
                request.role().model().id(),
                format!("openai:{SESSION_MODEL}"),
                "the request ran as the graph agent"
            );
            let names = request.declared_function_names();
            assert!(!names.contains("local_hello"), "{names:?}");
            assert!(!names.contains("b_probe"), "{names:?}");
            assert!(
                names.is_subset(&graph_names),
                "{names:?} within {graph_names:?}"
            );
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            let completed = capture_for(marker, "turn.completed");
            assert_eq!(completed.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                completed.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent),
                "the engaged chat agent is named although the graph agent answered"
            );
            assert_eq!(graph_envs(&completed), (Some("chat"), Some("classified")));
            assert_eq!(
                ctx.session
                    .as_ref()
                    .unwrap()
                    .messages()
                    .last()
                    .unwrap()
                    .content
                    .to_text(),
                "inline"
            );
            assert!(ctx.memory_config().enabled);
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// A chat agent somehow left swapped in between turns is put back at the
    /// start of the next turn, with a warning, before anything else runs:
    /// the turn then classifies and runs as the graph agent's.
    #[test]
    #[serial]
    fn usage_probe_a_delegate_left_swapped_in_is_restored_with_a_warning_before_the_next_turn() {
        crate::testing::install_log_collector();
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_stuck_delegate");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        const MARKER: &str = "Chat agent '";
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            assert!(ctx.enter_delegate_turn());
            assert_eq!(ctx.agent.as_ref().unwrap().name(), chat_agent);
            let before = crate::testing::warn_snapshot().len();

            let seen = run_turn(&mut ctx, "do the thing").await;

            let warnings: Vec<String> = crate::testing::warn_snapshot()
                .split_off(before)
                .into_iter()
                .filter(|m| m.contains(MARKER))
                .collect();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let expected = format!(
                "Chat agent '{chat_agent}' was still swapped in for graph agent '{name}' at the start of a turn; restoring the graph agent"
            );
            assert!(
                warnings[0].contains(&expected),
                "{expected:?} in {warnings:?}"
            );
            assert_eq!(route_calls(&seen), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Run, false)));
            let session = ctx.session.as_ref().unwrap();
            assert!(session.last_run().is_some());
            assert_eq!(
                session.messages().last().unwrap().content.to_text(),
                "do the thing"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // A turn that starts with the graph agent in place warns nothing.
            let before = crate::testing::warn_snapshot().len();
            run_turn(&mut ctx, "again").await;
            assert!(
                !crate::testing::warn_snapshot()
                    .split_off(before)
                    .iter()
                    .any(|m| m.contains(MARKER))
            );
        });
    }

    /// The restore of a chat agent left swapped in runs before the turn's
    /// own `turn.started`, so that event names the graph agent like every
    /// later one does; a stuck delegate never shows up as a turn of its own.
    #[test]
    #[serial]
    fn a_turn_after_a_stuck_delegate_names_the_graph_agent_from_turn_started_on() {
        if !bash_and_jq_available() {
            return;
        }
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-stuck-delegate-h7p";
        let name = unique("repl_stuck_delegate_hooks");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            assert!(ctx.enter_delegate_turn());
            assert_eq!(ctx.agent.as_ref().unwrap().name(), chat_agent);

            run_turn(&mut ctx, "do the thing").await;

            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            for event in ["turn.started", "turn.completed"] {
                let capture = capture_for(marker, event);
                assert_eq!(
                    capture.envs.get("COYOTE_AGENT_NAME"),
                    Some(&name),
                    "{event}"
                );
                assert!(
                    !capture.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"),
                    "{event}"
                );
            }
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// A delegated chat that fails still reports as the graph agent's turn
    /// and names the chat agent; an inline chat block names no chat agent
    /// on any turn event.
    #[test]
    #[serial]
    fn usage_probe_delegated_turn_failed_names_both_agents_and_inline_chat_names_none() {
        if !bash_and_jq_available() {
            return;
        }
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-failed-k2v";
        let name = unique("repl_delegate_failed");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        let inline = unique("repl_inline_hooks");
        write_graph_agent(&inline, &format!("{ADMIT_GLOBAL_HOOKS}{SESSION_BLOCK}"));
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![], Arc::clone(&seen));

            let err = turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), "no scripted chat reply left");
            assert_eq!(turn_counts(marker), (1, 0, 0, 1));
            let failed = capture_for(marker, "turn.failed");
            assert_eq!(failed.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                failed.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent)
            );
            assert_eq!(graph_envs(&failed), (Some("chat"), Some("classified")));
            assert_eq!(
                failed.envs.get("COYOTE_ERROR").map(String::as_str),
                Some("no scripted chat reply left")
            );
            let started = capture_for(marker, "turn.started");
            assert!(!started.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // The same block answered inline: no chat agent to name.
            test_sink::drain();
            let mut ctx = engage_graph_agent(ctx_with_hooks(&TURN_EVENTS, marker), &inline).await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "what now?", None, &mut runner)
                .await
                .unwrap();
            assert_eq!(turn_counts(marker), (1, 1, 0, 0));
            let completed = capture_for(marker, "turn.completed");
            assert_eq!(graph_envs(&completed), (Some("chat"), Some("classified")));
            assert_eq!(completed.envs.get("COYOTE_AGENT_NAME"), Some(&inline));
            assert!(!completed.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
        });
    }

    /// Ctrl-C during the chat agent's tool round ends the delegated turn
    /// normally with the interrupted marker and no guardrail phantoms; the
    /// `turn.interrupted` event is the graph agent's and names the chat
    /// agent the way completed and failed do, and the graph agent is back in
    /// the slot afterwards. An autosaving session flushes the interrupted
    /// round once, under the graph agent's model.
    #[test]
    #[serial]
    fn delegated_interrupted_turn_names_the_chat_agent_on_turn_interrupted() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-interrupted-c3t";
        let name = unique("repl_delegate_interrupted");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            let scope = ctx.session.as_ref().unwrap().scope();
            let path = ctx.session_file_for("s", scope);
            let session = ctx.session.as_mut().unwrap();
            session.save("s", &path, false).unwrap();
            session.set_save_session(Some(true));
            let writes_before = Session::save_temp_seq();
            let seen: SeenInputs = Default::default();
            let recorder = Arc::clone(&seen);
            let mut round = Some(vec![ToolResult::new(
                ToolCall::new(
                    "agent__collect".into(),
                    json!({"id": "x"}),
                    Some("id-1".into()),
                ),
                json!({"status": "interrupted"}),
            )]);
            let mut runner = completion_runner(move |input, _ctx, abort| {
                recorder.lock().push(input.clone());
                let reply = if input.role().name() == ROUTE_ROLE_NAME {
                    Ok((r#"{"decision":"chat"}"#.to_string(), vec![]))
                } else {
                    // The user hits Ctrl-C while the chat agent's tool round
                    // is in flight; the round still comes back.
                    abort.set_ctrlc();
                    Ok((String::new(), round.take().expect("one chat call")))
                };
                boxed_completion(async move { reply })
            });

            turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap();

            assert_eq!(route_calls(&seen.lock()), 1);
            assert_eq!(chat_inputs(&seen.lock()).len(), 1);
            let exchange = exchange(&ctx);
            let roles: Vec<MessageRole> = exchange.iter().map(|(role, _)| *role).collect();
            assert_eq!(
                roles,
                [MessageRole::User, MessageRole::Tool, MessageRole::Assistant]
            );
            assert_eq!(exchange[2].1, TURN_INTERRUPTED_TEXT);
            assert!(
                exchange
                    .iter()
                    .all(|(_, text)| !text.contains("[SYSTEM GUARDRAIL]")),
                "the guardrail must not inject reminders into an interrupted turn"
            );
            assert!(
                ctx.last_message
                    .as_ref()
                    .is_some_and(|v| v.continuous && v.output.is_empty()),
                "the marker is bookkeeping, not a reply to continue"
            );
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            assert_eq!(turn_counts(marker), (1, 0, 1, 0));
            let interrupted = capture_for(marker, "turn.interrupted");
            assert_eq!(interrupted.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                interrupted.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent)
            );
            assert_eq!(graph_envs(&interrupted), (Some("chat"), Some("classified")));
            assert!(!interrupted.envs.contains_key("COYOTE_ERROR"));
            let started = capture_for(marker, "turn.started");
            assert!(!started.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
            assert_eq!(
                Session::save_temp_seq() - writes_before,
                1,
                "the interrupted tool round lands in one write"
            );
            assert!(
                !ctx.session.as_ref().unwrap().dirty(),
                "the flush left nothing pending"
            );
            let on_disk = std::fs::read_to_string(&path).unwrap();
            assert!(on_disk.contains(TURN_INTERRUPTED_TEXT));
            assert!(on_disk.contains("what happened?"));
            assert!(
                !on_disk.contains(CHAT_AGENT_MODEL),
                "the chat agent's model must not reach the file"
            );
        });
    }

    /// Ctrl-C has two shapes. A streaming completion returns normally with
    /// the abort flag raised (the test above); a spinner-wrapped one bails
    /// with "Aborted!" instead, so the turn surfaces an error. Under
    /// delegation the aborted shape must still produce the graph agent's
    /// `turn.interrupted` naming the chat agent, with no `COYOTE_ERROR`,
    /// and leave the graph agent back in the slot.
    #[test]
    #[serial]
    fn delegated_interrupted_turn_names_the_chat_agent_on_an_aborted_completion() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-aborted-k9f";
        let name = unique("repl_delegate_aborted");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            let seen: SeenInputs = Default::default();
            let recorder = Arc::clone(&seen);
            let mut runner = completion_runner(move |input, _ctx, abort| {
                recorder.lock().push(input.clone());
                let reply = if input.role().name() == ROUTE_ROLE_NAME {
                    Ok((r#"{"decision":"chat"}"#.to_string(), vec![]))
                } else {
                    // The user hits Ctrl-C while the chat agent's answer is
                    // in flight behind a spinner.
                    abort.set_ctrlc();
                    Err(anyhow!("Aborted!"))
                };
                boxed_completion(async move { reply })
            });

            let result = turn(&mut ctx, "what happened?", None, &mut runner).await;

            assert!(result.is_err(), "the aborted turn surfaces its abort");
            assert_eq!(route_calls(&seen.lock()), 1);
            assert_eq!(chat_inputs(&seen.lock()).len(), 1);
            assert_eq!(ctx.last_graph_branch, Some((Branch::Chat, false)));
            assert_eq!(turn_counts(marker), (1, 0, 1, 0));
            let interrupted = capture_for(marker, "turn.interrupted");
            assert_eq!(interrupted.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                interrupted.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent)
            );
            assert_eq!(graph_envs(&interrupted), (Some("chat"), Some("classified")));
            assert!(!interrupted.envs.contains_key("COYOTE_ERROR"));
            let started = capture_for(marker, "turn.started");
            assert!(!started.envs.contains_key("COYOTE_GRAPH_CHAT_AGENT"));
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// The chat agent's model is overlaid on the request only: after a
    /// delegated turn the shared session still carries the graph agent's
    /// model and server list, so the next run and a later resume stay on
    /// the graph agent's configuration.
    #[test]
    #[serial]
    fn usage_probe_delegated_turn_leaves_the_sessions_model_and_servers_as_the_graph_agents() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_session_knobs");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let session_model = format!("openai:{SESSION_MODEL}");
            let before_servers = ctx.session.as_ref().unwrap().enabled_mcp_servers();
            assert_eq!(ctx.session.as_ref().unwrap().model().id(), session_model);

            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "hello", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            assert_eq!(
                chat_inputs(&seen)[0].role().model().id(),
                format!("openai:{CHAT_AGENT_MODEL}"),
                "the request went to the chat agent's model"
            );
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(session.model().id(), session_model);
            assert_eq!(session.to_role().model().id(), session_model);
            assert_eq!(session.enabled_mcp_servers(), before_servers);
            assert_eq!(
                ctx.current_model().id(),
                session_model,
                "the next run and the classifier read the session's model"
            );
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // The run that follows classifies and records under that model.
            let seen = run_turn(&mut ctx, "do the thing").await;
            assert_eq!(seen[0].role().model().id(), session_model);
        });
    }

    /// A delegated chat turn flushes an autosaving session the way a plain
    /// chat turn does: once per turn, with nothing left dirty, and the file
    /// keeps the graph agent's model even though the request went to the
    /// chat agent's.
    #[test]
    #[serial]
    fn delegated_turn_flushes_an_autosaving_session_under_the_graph_agents_model() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_delegate_autosave");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            // The file is read back through the resume path, so the session
            // sits on a model the app can resolve again.
            let ctx = repl_ctx();
            let session_model = Model::retrieve_model(
                &ctx.app.config,
                "test-seeded:session-model",
                crate::client::ModelType::Chat,
            )
            .unwrap();
            let mut ctx = engage_delegating_graph_agent(ctx, &name, session_model).await;
            let app = Arc::clone(&ctx.app.config);
            let scope = ctx.session.as_ref().unwrap().scope();
            let path = ctx.session_file_for("s", scope);
            let session = ctx.session.as_mut().unwrap();
            session.save("s", &path, false).unwrap();
            session.set_save_session(Some(true));

            for (prompt, reply) in [("hello", "hi"), ("still there?", "yes")] {
                let writes_before = Session::save_temp_seq();
                let seen: SeenInputs = Default::default();
                let mut runner = scripted_runner("chat", vec![(reply, vec![])], Arc::clone(&seen));
                turn(&mut ctx, prompt, None, &mut runner).await.unwrap();

                assert_eq!(
                    chat_inputs(&seen.lock())[0].role().model().id(),
                    format!("openai:{CHAT_AGENT_MODEL}")
                );
                assert_eq!(
                    Session::save_temp_seq() - writes_before,
                    1,
                    "{prompt}: the exchange lands in one write"
                );
                let session = ctx.session.as_ref().unwrap();
                assert!(!session.dirty(), "{prompt}: the flush left nothing pending");
                let on_disk = Session::load_from_ctx(&ctx, &app, "s", &path, scope).unwrap();
                assert_eq!(on_disk.model().id(), "test-seeded:session-model");
                assert!(
                    !std::fs::read_to_string(&path)
                        .unwrap()
                        .contains(CHAT_AGENT_MODEL),
                    "{prompt}: the chat agent's model must not reach the file"
                );
                assert_eq!(on_disk.messages().len(), session.messages().len());
                let [.., user, assistant] = on_disk.messages() else {
                    panic!(
                        "expected the exchange on disk, got {:?}",
                        on_disk.messages()
                    );
                };
                assert!(user.role.is_user());
                assert_eq!(user.content.to_text(), prompt);
                assert!(assistant.role.is_assistant());
                assert_eq!(assistant.content.to_text(), reply);
            }
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// The turn after a soft Ctrl-C on a delegated chat turn is an ordinary
    /// delegated turn: the interrupted round left the chat agent parked
    /// (nothing to restore, so no restore warning), the next prompt is
    /// classified afresh and answered by the chat agent on its own model,
    /// the interrupted marker is history rather than a reply to continue,
    /// and the autosaving session lands each turn in one write that keeps
    /// the graph agent's model.
    #[test]
    #[serial]
    fn usage_probe_a_delegated_turn_after_a_soft_interrupt_runs_clean_and_flushes_once_more() {
        crate::testing::install_log_collector();
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "gt-delegate-after-interrupt-p4m";
        const RESTORE_WARNING: &str = "was still swapped in for graph agent";
        let name = unique("repl_delegate_after_interrupt");
        let chat_agent = unique("repl_chat_agent");
        write_chat_agent(&chat_agent, CHAT_AGENT_BODY);
        write_delegating_graph_agent(&name, ADMIT_GLOBAL_HOOKS, &chat_agent);
        run_async(async {
            let mut ctx = engage_delegating_graph_agent(
                ctx_with_hooks(&TURN_EVENTS, marker),
                &name,
                fc_model(SESSION_MODEL),
            )
            .await;
            test_sink::drain();
            let scope = ctx.session.as_ref().unwrap().scope();
            let path = ctx.session_file_for("s", scope);
            let session = ctx.session.as_mut().unwrap();
            session.save("s", &path, false).unwrap();
            session.set_save_session(Some(true));

            // Turn 1: Ctrl-C lands while the chat agent's tool round is in
            // flight; the round still comes back and the turn ends normally.
            let mut round = Some(vec![ToolResult::new(
                ToolCall::new(
                    "agent__collect".into(),
                    json!({"id": "x"}),
                    Some("id-1".into()),
                ),
                json!({"status": "interrupted"}),
            )]);
            let mut interrupted = completion_runner(move |input, _ctx, abort| {
                let reply = if input.role().name() == ROUTE_ROLE_NAME {
                    Ok((r#"{"decision":"chat"}"#.to_string(), vec![]))
                } else {
                    abort.set_ctrlc();
                    Ok((String::new(), round.take().expect("one chat call")))
                };
                boxed_completion(async move { reply })
            });
            turn(&mut ctx, "what happened?", None, &mut interrupted)
                .await
                .unwrap();
            assert_eq!(turn_counts(marker), (1, 0, 1, 0));
            assert_graph_agent_restored(&ctx, &name, &chat_agent);

            // Turn 2: a plain prompt, with a fresh abort signal as the REPL
            // hands every turn.
            let warnings_before = crate::testing::warn_snapshot().len();
            let writes_before = Session::save_temp_seq();
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("yes", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "still there?", None, &mut runner)
                .await
                .unwrap();

            let seen = seen.lock().clone();
            assert_eq!(route_calls(&seen), 1, "the turn is classified afresh");
            assert_eq!(
                chat_inputs(&seen)[0].role().model().id(),
                format!("openai:{CHAT_AGENT_MODEL}")
            );
            assert!(
                !crate::testing::warn_snapshot()
                    .split_off(warnings_before)
                    .iter()
                    .any(|m| m.contains(RESTORE_WARNING)),
                "the interrupted turn parked the chat agent itself"
            );
            assert_eq!(turn_counts(marker), (2, 1, 1, 0));
            let completed = capture_for(marker, "turn.completed");
            assert_eq!(completed.envs.get("COYOTE_AGENT_NAME"), Some(&name));
            assert_eq!(
                completed.envs.get("COYOTE_GRAPH_CHAT_AGENT"),
                Some(&chat_agent)
            );
            let exchange = exchange(&ctx);
            let roles: Vec<MessageRole> = exchange.iter().map(|(role, _)| *role).collect();
            assert_eq!(
                roles,
                [
                    MessageRole::User,
                    MessageRole::Tool,
                    MessageRole::Assistant,
                    MessageRole::User,
                    MessageRole::Assistant,
                ]
            );
            assert_eq!(exchange[2].1, TURN_INTERRUPTED_TEXT);
            assert_eq!(exchange[3].1, "still there?");
            assert_eq!(exchange[4].1, "yes");
            assert_eq!(Session::save_temp_seq() - writes_before, 1);
            assert!(!ctx.session.as_ref().unwrap().dirty());
            let on_disk = std::fs::read_to_string(&path).unwrap();
            assert!(on_disk.contains(TURN_INTERRUPTED_TEXT), "{on_disk}");
            assert!(on_disk.contains("still there?"), "{on_disk}");
            assert!(
                on_disk.contains(&format!("openai:{SESSION_MODEL}")),
                "{on_disk}"
            );
            assert!(!on_disk.contains(CHAT_AGENT_MODEL), "{on_disk}");
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    /// "All of the chat agent's tools" means its exact pool: the delegated
    /// request declares the same function names a user engaging the chat
    /// agent directly with `.agent` would get, nothing more and nothing
    /// less.
    #[test]
    #[serial]
    fn usage_probe_delegated_request_declares_exactly_the_directly_engaged_chat_agents_pool() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        write_global_memory_store();
        let name = unique("repl_exact_pool");
        let chat_agent = unique("repl_chat_agent");
        // `tone` gets a default so the direct engage needs no prompt; the
        // block still pre-sets it.
        write_chat_agent(
            &chat_agent,
            &format!("{CHAT_AGENT_BODY}    default: terse\nmemory: true\n"),
        );
        write_delegating_graph_agent(&name, "", &chat_agent);
        run_async(async {
            // Engaged into a session too, since the pool itself depends on
            // one being active (`todo__pause` needs cross-turn history).
            let mut direct = repl_ctx();
            direct.model = fc_model(CHAT_AGENT_MODEL);
            let app = direct.app.config.clone();
            direct
                .use_agent(&app, &chat_agent, Some("direct"), create_abort_signal())
                .await
                .unwrap();
            let direct_names = Input::from_str(&direct, "hello", None)
                .unwrap()
                .declared_function_names();
            assert!(direct_names.contains("local_hello"), "{direct_names:?}");
            assert!(
                direct_names
                    .iter()
                    .any(|n| n.starts_with(MEMORY_FUNCTION_PREFIX)),
                "{direct_names:?}"
            );

            let mut ctx =
                engage_delegating_graph_agent(repl_ctx(), &name, fc_model(SESSION_MODEL)).await;
            let seen: SeenInputs = Default::default();
            let mut runner = scripted_runner("chat", vec![("hi", vec![])], Arc::clone(&seen));
            turn(&mut ctx, "hello", None, &mut runner).await.unwrap();

            let seen = seen.lock().clone();
            let delegated_names = chat_inputs(&seen)[0].declared_function_names();
            assert_eq!(delegated_names, direct_names);
            assert_graph_agent_restored(&ctx, &name, &chat_agent);
        });
    }

    #[test]
    #[serial]
    fn compress_command_failure_fires_no_session_compressed() {
        let _sink = test_sink::install();
        let marker = "compress-fail-z9t";
        run_async(async {
            let mut ctx = ctx_with_hooks(&["session.compressed"], marker);
            ctx.session = Some(Session::default());
            let abort_signal = create_abort_signal();

            // Boxed: `run_repl_command`'s state machine is far larger than a
            // test thread's stack.
            let result = Box::pin(run_repl_command(
                &mut ctx,
                abort_signal,
                ".compress session",
            ))
            .await;

            assert!(result.is_err(), "compressing an empty session must fail");
        });
        assert_eq!(
            test_sink::snapshot()
                .iter()
                .filter(|capture| capture.hook_name.starts_with(marker))
                .count(),
            0,
            "a failed compression must fire no session.compressed hook"
        );
    }

    /// A ctx whose compression can actually SUCCEED offline: `dry_run`
    /// makes the summarization call echo instead of hitting the network,
    /// the default openai client config makes the session model
    /// resolvable, and the session already holds a user exchange so
    /// `compress_session` has something to summarize.
    fn compressible_ctx(marker: &str) -> RequestContext {
        compressible_ctx_with(marker, AppConfig::default())
    }

    /// `compressible_ctx` with caller-tuned compression settings, so tests
    /// can drive `needs_compression` and the safety valve; `dry_run`, the
    /// default client, and disabled memory/workspace instructions are
    /// enforced here to keep compression offline and hermetic.
    fn compressible_ctx_with(marker: &str, config: AppConfig) -> RequestContext {
        let mut hooks_map = HooksMap::default();
        hooks_map.insert(
            "session.compressed".to_string(),
            vec![HookDef {
                name: format!("{marker}-session.compressed"),
                command: "true".to_string(),
            }],
        );
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            hooks: hooks_map,
            dry_run: true,
            clients: vec![ClientConfig::default()],
            // The compression assertions measure the session's own text.
            // The host's memory indexes (global config dir and the CWD's
            // ancestor workspaces) and instruction files would otherwise ride
            // the system prompt.
            memory: Some(false),
            workspace_instructions: Some(false),
            ..config
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        let mut session = Session::default();
        session.set_model(Model::new("openai", "test-compress-model"));
        ctx.session = Some(session);
        let input = Input::from_str(&ctx, "hello there", None).unwrap();
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&input, "hi")
            .unwrap();
        ctx.session.as_mut().unwrap().update_tokens();
        ctx
    }

    fn session_compressed_count(marker: &str) -> usize {
        test_sink::snapshot()
            .iter()
            .filter(|capture| capture.hook_name == format!("{marker}-session.compressed"))
            .count()
    }

    #[test]
    #[serial]
    fn compress_command_success_fires_session_compressed_once() {
        let _sink = test_sink::install();
        let marker = "compress-ok-w2p";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            let abort_signal = create_abort_signal();

            // Boxed: `run_repl_command`'s state machine is far larger than a
            // test thread's stack.
            let result = Box::pin(run_repl_command(
                &mut ctx,
                abort_signal,
                ".compress session",
            ))
            .await;

            assert!(
                result.is_ok(),
                "dry-run compression must succeed: {result:?}"
            );
        });
        assert_eq!(
            session_compressed_count(marker),
            1,
            "a successful `.compress session` must fire session.compressed exactly once"
        );
    }

    #[test]
    #[serial]
    fn compress_command_fires_session_compressed_for_a_block_graph_agent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "compress-graph-k4m";
        let name = unique("repl_compress_graph");
        write_graph_agent(&name, &format!("{SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"));
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            // `use_agent` refuses to run over an attached session; the
            // engaged agent then gets the compressible one back.
            let session = ctx.session.take();
            let app = ctx.app.config.clone();
            ctx.use_agent(&app, &name, None, create_abort_signal())
                .await
                .unwrap();
            ctx.session = session;

            let result = repl_command(&mut ctx, ".compress session").await;

            assert!(
                result.is_ok(),
                "dry-run compression must succeed: {result:?}"
            );
        });
        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn auto_compress_success_fires_session_compressed_once() {
        // Covers the ask-loop call site through its extracted seam;
        // driving `needs_compression` itself requires a full LLM turn and
        // is exercised end-to-end by integration coverage, not here.
        let _sink = test_sink::install();
        let marker = "auto-compress-ok-f8r";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            assert!(auto_compress_session(&mut ctx, app.as_ref()).await);
        });

        assert_eq!(
            session_compressed_count(marker),
            1,
            "a successful auto-compression must fire session.compressed exactly once"
        );
    }

    #[test]
    #[serial]
    fn session_compressed_carries_the_active_role_name() {
        let _sink = test_sink::install();
        let marker = "compress-role-t6b";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            // A temp role (`--prompt`) is a real role for COYOTE_ROLE.
            ctx.role = Some(Role::new(TEMP_ROLE_NAME, "Session role prompt"));
            let app = Arc::clone(&ctx.app.config);
            auto_compress_session(&mut ctx, app.as_ref()).await;
        });

        let capture = test_sink::snapshot()
            .into_iter()
            .find(|capture| capture.hook_name == format!("{marker}-session.compressed"))
            .expect("session.compressed capture");
        assert_eq!(
            capture.envs.get("COYOTE_ROLE").map(String::as_str),
            Some(TEMP_ROLE_NAME)
        );
    }

    #[test]
    #[serial]
    fn session_compressed_omits_the_role_var_when_no_role_is_active() {
        let _sink = test_sink::install();
        let marker = "compress-norole-p9c";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            auto_compress_session(&mut ctx, app.as_ref()).await;
        });

        let capture = test_sink::snapshot()
            .into_iter()
            .find(|capture| capture.hook_name == format!("{marker}-session.compressed"))
            .expect("session.compressed capture");
        assert!(
            !capture.envs.contains_key("COYOTE_ROLE"),
            "session.compressed must omit COYOTE_ROLE without an active role"
        );
    }

    #[test]
    #[serial]
    fn auto_compress_failure_fires_no_session_compressed_and_swallows_error() {
        let _sink = test_sink::install();
        let marker = "auto-compress-fail-d3k";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            // An empty session makes compress_session fail; the seam must
            // swallow the error (no panic, no propagation) and fire nothing.
            ctx.session = Some(Session::default());
            let app = Arc::clone(&ctx.app.config);
            assert!(!auto_compress_session(&mut ctx, app.as_ref()).await);
        });

        assert_eq!(
            session_compressed_count(marker),
            0,
            "a failed auto-compression must fire no session.compressed hook"
        );
    }

    #[test]
    #[serial]
    fn maybe_auto_compress_skips_when_neither_threshold_nor_valve_fires() {
        let _sink = test_sink::install();
        let marker = "maybe-compress-skip-q7m";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            let app = Arc::clone(&ctx.app.config);

            assert!(!maybe_auto_compress(&mut ctx, app.as_ref()).await.fired);
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn maybe_auto_compress_fires_on_threshold_each_loop_iteration() {
        // Exercises the shared seam the ask loop calls at the top of every
        // iteration (tool-loop, guardrail-inject, and auto-continue turns
        // included) as well as at turn end.
        let _sink = test_sink::install();
        let marker = "maybe-compress-threshold-n2x";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1,
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            let app = Arc::clone(&ctx.app.config);

            assert!(maybe_auto_compress(&mut ctx, app.as_ref()).await.succeeded);
            assert!(
                !ctx.is_compressing_session(),
                "the compressing flag must be released after compression"
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn maybe_auto_compress_reports_no_success_when_compression_fails() {
        let _sink = test_sink::install();
        let marker = "maybe-compress-fail-g4z";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1,
                    compression_keep_last: 0,
                    ..Default::default()
                },
            );
            // The threshold fires, but the summarization call fails: the
            // session's model has no configured client.
            ctx.session
                .as_mut()
                .unwrap()
                .set_model(Model::new("unconfigured", "no-client"));
            let app = Arc::clone(&ctx.app.config);

            let outcome = maybe_auto_compress(&mut ctx, app.as_ref()).await;
            assert!(outcome.fired, "the compression condition must fire");
            assert!(
                !outcome.succeeded,
                "a failed compression must not report success"
            );
            assert!(
                !ctx.is_compressing_session(),
                "the compressing flag must be released after a failed compression"
            );
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn failed_compression_still_reports_fired_with_kept_tail() {
        // Pins the turn-end auto-continue gate: with keep_last > 0, a
        // compression whose condition fired but whose summarization FAILED
        // must still report `fired`, so an unattended agent auto-continues
        // and retries the compression at the next turn end instead of
        // stalling at the pause banner.
        let _sink = test_sink::install();
        let marker = "maybe-compress-fired-fail-t8r";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1,
                    compression_keep_last: 2,
                    ..Default::default()
                },
            );
            // The foldable middle is a tool transcript and the kept tail is
            // the final exchange: the threshold fires, but the summarization
            // call fails because the session's model has no configured client.
            {
                let tool_input = Input::from_str(&ctx, "more context", None)
                    .unwrap()
                    .merge_tool_results(
                        "calling a tool to gather context".into(),
                        vec![ToolResult::new(ToolCall::default(), json!("ok"))],
                    );
                let last_input = Input::from_str(&ctx, "and then?", None).unwrap();
                let session = ctx.session.as_mut().unwrap();
                session.add_message(&tool_input, &"y".repeat(400)).unwrap();
                session.add_message(&last_input, "that's all").unwrap();
                session.set_model(Model::new("unconfigured", "no-client"));
            }
            let app = Arc::clone(&ctx.app.config);

            let outcome = maybe_auto_compress(&mut ctx, app.as_ref()).await;
            assert!(outcome.fired, "the compression condition must fire");
            assert!(
                !outcome.succeeded,
                "a failed compression must not report success"
            );
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn loop_top_compression_refresh_rebuilds_from_compressed_session() {
        let _sink = test_sink::install();
        let marker = "loop-top-refresh-h5w";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1,
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            let app = Arc::clone(&ctx.app.config);
            let mut input = Input::from_str(&ctx, "next turn", None).unwrap();
            let stale = serde_json::to_string(&input.build_messages().unwrap()).unwrap();

            assert!(maybe_auto_compress(&mut ctx, app.as_ref()).await.succeeded);
            input.refresh_session(&ctx);

            let refreshed = serde_json::to_string(&input.build_messages().unwrap()).unwrap();
            assert_ne!(
                refreshed, stale,
                "the request built after a loop-top compression must reflect the compressed session"
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn maybe_auto_compress_fires_on_safety_valve_despite_huge_threshold() {
        let _sink = test_sink::install();
        let marker = "maybe-compress-valve-v5c";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1_000_000,
                    compression_keep_last: 1,
                    compression_safety_valve: 0.8,
                    ..Default::default()
                },
            );
            // A distinct name: `set_model` is a no-op for an unchanged model
            // id, and the ctx's default session model declares no limit.
            let mut data = ModelData::new("test-compress-model-limited");
            data.max_input_tokens = Some(100_000);
            let model = Model::from_config("openai", &[data]).remove(0);
            ctx.session.as_mut().unwrap().set_model(model);
            // The last successful request measured a prompt near the limit
            // even though the local estimate is tiny.
            ctx.last_prompt_token_usage = Some(90_000);
            let app = Arc::clone(&ctx.app.config);

            assert!(maybe_auto_compress(&mut ctx, app.as_ref()).await.succeeded);
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    /// A ctx where only the safety valve can trigger compression: the last
    /// successful request measured a prompt near the session model's limit
    /// while the threshold is out of reach.
    fn valve_tripped_ctx(marker: &str) -> RequestContext {
        let mut ctx = compressible_ctx_with(
            marker,
            AppConfig {
                compression_threshold: 1_000_000,
                compression_keep_last: 1,
                compression_safety_valve: 0.8,
                ..Default::default()
            },
        );
        let mut data = ModelData::new("test-compress-model-limited");
        data.max_input_tokens = Some(100_000);
        let model = Model::from_config("openai", &[data]).remove(0);
        ctx.session.as_mut().unwrap().set_model(model);
        ctx.last_prompt_token_usage = Some(90_000);
        ctx
    }

    #[test]
    #[serial]
    fn successful_compression_clears_stale_prompt_measurement() {
        let _sink = test_sink::install();
        let marker = "maybe-compress-stale-p6b";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            ctx.valve_checkpoint_floor = Some(123);
            let app = Arc::clone(&ctx.app.config);

            assert!(maybe_auto_compress(&mut ctx, app.as_ref()).await.succeeded);
            assert_eq!(
                ctx.last_prompt_token_usage, None,
                "a successful compression must drop the pre-compression prompt measurement"
            );
            assert_eq!(
                ctx.valve_checkpoint_floor, None,
                "a successful compression must release the checkpoint latch"
            );

            // A subsequent usage-less turn makes tokens reclaimable again;
            // the valve must not re-fire from the vanished prompt's
            // measurement.
            {
                let input = Input::from_str(&ctx, "next turn", None).unwrap();
                let session = ctx.session.as_mut().unwrap();
                session.add_message(&input, "reply").unwrap();
            }
            assert!(!maybe_auto_compress(&mut ctx, app.as_ref()).await.fired);
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    /// Counts `on_chat_completion_error` checkpoints in the session; the
    /// literal must match `INTERRUPTED_RESPONSE_TEXT`, whose presence is
    /// pinned by the give-up tests below.
    fn interrupted_checkpoint_count(ctx: &RequestContext) -> usize {
        ctx.session.as_ref().map_or(0, |session| {
            session
                .messages()
                .iter()
                .filter(|message| {
                    matches!(&message.content, MessageContent::Text(text)
                        if text.ends_with("[Response interrupted due to error]"))
                })
                .count()
        })
    }

    #[test]
    #[serial]
    fn error_retry_compresses_once_without_checkpointing() {
        let _sink = test_sink::install();
        let marker = "error-retry-valve-k1s";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            assert!(
                !ctx.is_compressing_session(),
                "the compressing flag must be released after compression"
            );
            assert_eq!(
                interrupted_checkpoint_count(&ctx),
                0,
                "the retry path must not checkpoint the in-flight turn"
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn error_retry_gives_up_on_second_failure_with_single_checkpoint() {
        let _sink = test_sink::install();
        let marker = "error-retry-giveup-p4t";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();
            let input = Input::from_str(&ctx, "still too big", None).unwrap();

            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            // The retried request failed too: no second compression, and the
            // give-up path checkpoints the interrupted turn exactly once.
            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    true,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            ctx.on_chat_completion_error(app.as_ref(), &input);
            assert_eq!(interrupted_checkpoint_count(&ctx), 1);
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn error_retry_declines_when_valve_is_quiet() {
        let _sink = test_sink::install();
        let marker = "error-retry-quiet-m8d";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();
            let input = Input::from_str(&ctx, "transient failure", None).unwrap();

            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            // Valve-false errors keep today's behavior: checkpoint and
            // surface the error immediately, no compression, no retry.
            ctx.on_chat_completion_error(app.as_ref(), &input);
            assert_eq!(interrupted_checkpoint_count(&ctx), 1);
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn error_retry_flag_blocks_repeat_and_rearms_on_fresh_input() {
        let _sink = test_sink::install();
        let marker = "error-retry-flag-c6y";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            // Tool-loop iterations carry the flag forward: a set flag wins
            // over a still-firing valve.
            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    true,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            assert_eq!(session_compressed_count(marker), 0);
            // A fresh input rebuild clears the flag and re-arms the retry.
            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn error_retry_refreshed_input_rebuilds_from_compressed_session() {
        let _sink = test_sink::install();
        let marker = "error-retry-refresh-j7q";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();
            let mut input = Input::from_str(&ctx, "still too big", None).unwrap();
            let stale = serde_json::to_string(&input.build_messages().unwrap()).unwrap();

            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await
            );
            // The snapshot captured at construction is untouched by the
            // compression; retrying without a refresh would re-send the
            // failed prompt byte for byte.
            assert_eq!(
                serde_json::to_string(&input.build_messages().unwrap()).unwrap(),
                stale
            );

            input.refresh_session(&ctx);
            let refreshed = serde_json::to_string(&input.build_messages().unwrap()).unwrap();
            assert_ne!(refreshed, stale);
            let rebuilt = Input::from_str(&ctx, "still too big", None).unwrap();
            assert_eq!(
                refreshed,
                serde_json::to_string(&rebuilt.build_messages().unwrap()).unwrap(),
                "a refreshed input must build the same request as one created after compression"
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn error_retry_declines_when_user_aborted() {
        let _sink = test_sink::install();
        let marker = "error-retry-abort-b2n";
        run_async(async {
            let mut ctx = valve_tripped_ctx(marker);
            let app = Arc::clone(&ctx.app.config);
            let input = Input::from_str(&ctx, "killed mid-request", None).unwrap();

            let ctrlc = create_abort_signal();
            ctrlc.set_ctrlc();
            assert!(
                !compress_for_error_retry(&mut ctx, app.as_ref(), false, &ctrlc, &anyhow!("boom"))
                    .await
            );
            let ctrld = create_abort_signal();
            ctrld.set_ctrld();
            assert!(
                !compress_for_error_retry(&mut ctx, app.as_ref(), false, &ctrld, &anyhow!("boom"))
                    .await
            );

            // A user-killed request keeps today's behavior: checkpoint and
            // surface the error, no compression, no re-send.
            ctx.on_chat_completion_error(app.as_ref(), &input);
            assert_eq!(interrupted_checkpoint_count(&ctx), 1);
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    /// Appends `[User, Tool(giant), Assistant]` to the session: one tool
    /// loop whose results alone dwarf any keep budget.
    fn push_giant_tool_exchange(ctx: &mut RequestContext, results: usize) {
        let input = Input::from_str(ctx, "do everything", None)
            .unwrap()
            .merge_tool_results(
                String::new(),
                (0..results)
                    .map(|i| {
                        ToolResult::new(
                            ToolCall::new("t".into(), json!({}), Some(format!("id-{i}"))),
                            json!("x".repeat(2000)),
                        )
                    })
                    .collect(),
            );
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&input, "done")
            .unwrap();
    }

    fn context_overflow_error() -> anyhow::Error {
        crate::client::catch_error(
            &json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "prompt is too long: 250000 tokens > 200000 maximum"
                }
            }),
            400,
        )
        .unwrap_err()
    }

    #[test]
    #[serial]
    fn compress_for_error_retry_fires_with_keep_last_covering_window() {
        let _sink = test_sink::install();
        let marker = "error-retry-giant-tail-r3v";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1_000_000,
                    compression_keep_last: 10,
                    compression_safety_valve: 0.8,
                    ..Default::default()
                },
            );
            let mut data = ModelData::new("test-compress-model-limited");
            data.max_input_tokens = Some(100_000);
            let model = Model::from_config("openai", &[data]).remove(0);
            ctx.session.as_mut().unwrap().set_model(model);
            ctx.last_prompt_token_usage = Some(90_000);
            push_giant_tool_exchange(&mut ctx, 60);
            assert!(ctx.session.as_ref().unwrap().messages().len() <= 10);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await,
                "a keep_last that nominally covers the session must not shield a giant tail"
            );
            let session = ctx.session.as_ref().unwrap();
            assert_eq!(
                session.messages().len(),
                1,
                "the giant exchange is folded away"
            );
            assert!(session.messages()[0].role.is_system());
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn compress_for_error_retry_fires_on_context_overflow_error_without_window() {
        let _sink = test_sink::install();
        let marker = "error-retry-overflow-n5w";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1_000_000,
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            assert!(
                ctx.session
                    .as_ref()
                    .unwrap()
                    .model()
                    .max_input_tokens()
                    .is_none()
            );
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &anyhow!("boom")
                )
                .await,
                "without a window the valve stays quiet for ordinary errors"
            );
            assert!(
                compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &context_overflow_error()
                )
                .await,
                "a context-overflow rejection is itself the signal to compress"
            );
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    #[serial]
    fn compress_for_error_retry_declines_overflow_without_session() {
        let _sink = test_sink::install();
        let marker = "error-retry-no-session-k2d";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1_000_000,
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            ctx.session = None;
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &context_overflow_error()
                )
                .await,
                "with nothing to fold, an overflow must not announce a compression"
            );
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn compress_for_error_retry_declines_overflow_for_session_without_user_messages() {
        let _sink = test_sink::install();
        let marker = "error-retry-no-user-messages-p7q";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_threshold: 1_000_000,
                    compression_keep_last: 1,
                    ..Default::default()
                },
            );
            let mut session = Session::default();
            session.set_model(Model::new("openai", "test-compress-model"));
            ctx.session = Some(session);
            let app = Arc::clone(&ctx.app.config);
            let abort_signal = create_abort_signal();

            assert!(
                !compress_for_error_retry(
                    &mut ctx,
                    app.as_ref(),
                    false,
                    &abort_signal,
                    &context_overflow_error()
                )
                .await,
                "a session with no user turn has nothing to fold"
            );
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    fn compression_failure_notice_carries_the_cause_chain() {
        let app = AppConfig::default();
        let err = anyhow!("inner").context("outer");

        let notice = compression_failure_notice(&app, &err);

        assert!(notice.contains("outer") && notice.contains("inner"));
        assert_eq!(
            notice,
            dim_notice_color(&app)
                .italic()
                .paint(format!("⚠️ Compression failed: {err:#}"))
                .to_string()
        );
    }

    #[test]
    #[serial]
    fn compress_command_usage_rejects_non_numeric_keep_last() {
        let _sink = test_sink::install();
        let marker = "compress-usage-q8h";
        run_async(async {
            let mut ctx = compressible_ctx(marker);
            let before = ctx.session.as_ref().unwrap().messages().len();

            // Boxed: `run_repl_command`'s state machine is far larger than a
            // test thread's stack.
            let result = Box::pin(run_repl_command(
                &mut ctx,
                create_abort_signal(),
                ".compress session abc",
            ))
            .await;

            assert!(result.is_ok(), "usage is printed, not raised: {result:?}");
            assert_eq!(ctx.session.as_ref().unwrap().messages().len(), before);
        });

        assert_eq!(session_compressed_count(marker), 0);
    }

    #[test]
    #[serial]
    fn compress_command_keep_last_override_folds_a_covered_session() {
        let _sink = test_sink::install();
        let marker = "compress-override-d2k";
        run_async(async {
            let mut ctx = compressible_ctx_with(
                marker,
                AppConfig {
                    compression_keep_last: 10,
                    ..Default::default()
                },
            );

            let result = Box::pin(run_repl_command(
                &mut ctx,
                create_abort_signal(),
                ".compress session",
            ))
            .await;
            assert!(
                result.is_err(),
                "the configured tail covers the whole session"
            );

            let result = Box::pin(run_repl_command(
                &mut ctx,
                create_abort_signal(),
                ".compress session 0",
            ))
            .await;
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(ctx.session.as_ref().unwrap().messages().len(), 1);
        });

        assert_eq!(session_compressed_count(marker), 1);
    }

    #[test]
    fn test_process_command_line() {
        let parse = |line| parse_command(line, CommandPrefix::Dot);
        assert_eq!(parse(" ."), Some((Cow::Borrowed("."), None)));
        assert_eq!(parse(" .role"), Some((Cow::Borrowed(".role"), None)));
        assert_eq!(parse(" .role  "), Some((Cow::Borrowed(".role"), None)));
        assert_eq!(
            parse(" .set dry_run true"),
            Some((Cow::Borrowed(".set"), Some("dry_run true")))
        );
        assert_eq!(
            parse(" .set dry_run true  "),
            Some((Cow::Borrowed(".set"), Some("dry_run true")))
        );
        assert_eq!(
            parse(".prompt \nabc\n"),
            Some((Cow::Borrowed(".prompt"), Some("abc")))
        );
    }

    #[test]
    fn parse_command_slash_is_chat_under_dot() {
        assert!(parse_command("/usr/bin", CommandPrefix::Dot).is_none());
        assert!(parse_command("/info", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn parse_command_dot_is_chat_under_slash() {
        assert!(parse_command(".info", CommandPrefix::Slash).is_none());
    }

    #[test]
    fn repl_cost_command_parses_and_is_listed_in_help() {
        assert_eq!(
            parse_command(".cost", CommandPrefix::Dot),
            Some((Cow::Borrowed(".cost"), None))
        );
        assert_eq!(
            parse_command("/cost", CommandPrefix::Slash),
            Some((Cow::Owned(".cost".to_string()), None))
        );
        let help = repl_help_text(CommandPrefix::Dot);
        assert!(
            help.lines().any(|line| line.starts_with(".cost ")
                && line.ends_with("Show cost: this session, its children, per model")),
            "{help}"
        );
    }

    #[test]
    fn repl_cost_command_runs_without_a_session() {
        run_async(async {
            let mut ctx = chat_capable_ctx(CommandPrefix::Dot);
            ctx.begin_run_stats();
            Box::pin(run_repl_command(&mut ctx, create_abort_signal(), ".cost"))
                .await
                .expect(".cost needs no session");
            assert!(
                ctx.cost_report()
                    .starts_with("Cost of this run (not persisted)\n")
            );
        });
    }

    #[test]
    fn parse_command_normalizes_slash_to_dot_under_slash_and_both() {
        for prefix in [CommandPrefix::Slash, CommandPrefix::Both] {
            assert_eq!(
                parse_command("/info", prefix),
                Some((Cow::Owned(".info".to_string()), None)),
                "{prefix}"
            );
            assert_eq!(
                parse_command("/set dry_run true", prefix),
                Some((Cow::Owned(".set".to_string()), Some("dry_run true"))),
                "{prefix}"
            );
        }
        assert_eq!(
            parse_command(".info", CommandPrefix::Both),
            Some((Cow::Borrowed(".info"), None))
        );
    }

    #[test]
    fn parse_command_mesh_dispatches_under_the_configured_prefix() {
        assert_eq!(
            parse_command("/mesh access trust abc", CommandPrefix::Slash),
            Some((Cow::Owned(".mesh".to_string()), Some("access trust abc")))
        );
        assert!(parse_command("/mesh status", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn repl_help_text_renders_slash_rows_and_prose() {
        let help = repl_help_text(CommandPrefix::Slash);
        assert!(
            help.lines().any(|line| line.starts_with("/help ")),
            "{help}"
        );
        assert!(
            help.lines().any(|line| line.starts_with("/info tools ")),
            "{help}"
        );
        assert!(!help.contains(".help"), "{help}");
        assert!(help.contains("/<name> [args...]"), "{help}");
        assert!(help.contains(r#""/macro <name>""#), "{help}");
        assert!(help.contains(r#""/list macros""#), "{help}");
        assert!(help.contains(r#""/redraw""#), "{help}");
        assert!(
            help.lines().any(|line| line.starts_with("!<command> ")
                && line.ends_with(
                    " Run a shell command (Ctrl+C interrupts; in the TUI the output shows in the transcript)"
                )),
            "{help}"
        );
        let suspend = "press Ctrl+Z to suspend to your shell";
        assert!(
            !help_text_for(CommandPrefix::Slash, false).contains(suspend),
            "{help}"
        );
        let tui_help = help_text_for(CommandPrefix::Slash, true);
        assert!(
            tui_help
                .lines()
                .any(|line| line == format!("For an interactive program in the TUI, {suspend}.")),
            "{tui_help}"
        );
    }

    fn slash_ctx() -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            command_prefix: CommandPrefix::Slash,
            ..Default::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    #[test]
    fn unknown_command_hint_follows_command_prefix() {
        let err = unknown_command(&slash_ctx()).unwrap_err().to_string();
        assert!(err.contains(r#""/help""#), "{err}");
        assert!(!err.contains(".help"), "{err}");
    }

    #[test]
    fn slash_command_runs_and_reports_errors_in_slash_form() {
        run_async(async {
            let mut ctx = slash_ctx();
            let abort_signal = create_abort_signal();

            let result = Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "/redraw bogus",
            ))
            .await;
            let err = result.expect_err("unknown sub-command must be rejected");
            assert!(err.to_string().contains(r#""/help""#), "{err}");

            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal,
                "/set dry_run true",
            ))
            .await
            .unwrap();
            assert!(ctx.app.config.dry_run, "the slash-form step must run");
        });
    }

    /// A dry-run context whose chat path completes offline, so a line that
    /// is NOT a command under the configured prefix can be told apart from
    /// an unknown command: the former succeeds and leaves the flags alone,
    /// the latter is an error naming the help command.
    fn chat_capable_ctx(prefix: CommandPrefix) -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            command_prefix: prefix,
            dry_run: true,
            clients: vec![ClientConfig::default()],
            memory: Some(false),
            workspace_instructions: Some(false),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        ctx.model = Model::new("openai", "test-model");
        ctx
    }

    #[test]
    fn usage_probe_set_command_prefix_switches_the_live_sigil_mid_session() {
        run_async(async {
            let mut ctx = chat_capable_ctx(CommandPrefix::Dot);
            let abort_signal = create_abort_signal();

            // Under dot, a slash-led line is plain chat: it completes on the
            // dry-run path and flips nothing.
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "/set temperature 0.9",
            ))
            .await
            .expect("a slash-led line is chat under dot, never an unknown command");
            assert_eq!(ctx.app.config.temperature, None);

            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                ".set command_prefix slash",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.command_prefix(), CommandPrefix::Slash);

            // The very next line already honours the new sigil...
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "/set temperature 0.5",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.app.config.temperature, Some(0.5));

            // ...and the old one is chat now, so the flag does not move.
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                ".set temperature 0.1",
            ))
            .await
            .expect("a dot-led line is chat under slash, never an unknown command");
            assert_eq!(ctx.app.config.temperature, Some(0.5));

            // Switching back is reachable in the new sigil and restores the
            // original detection.
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "/set command_prefix dot",
            ))
            .await
            .unwrap();
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal,
                ".set temperature 0.2",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.app.config.temperature, Some(0.2));
        });
    }

    #[test]
    fn usage_probe_both_accepts_either_sigil_and_leading_whitespace() {
        run_async(async {
            let mut ctx = chat_capable_ctx(CommandPrefix::Both);
            let abort_signal = create_abort_signal();

            for (line, expected) in [
                ("/set temperature 0.3", Some(0.3)),
                ("  .set temperature 0.4", Some(0.4)),
                ("\t/set temperature 0.6", Some(0.6)),
            ] {
                Box::pin(run_repl_command(&mut ctx, abort_signal.clone(), line))
                    .await
                    .unwrap_or_else(|err| panic!("{line:?}: {err}"));
                assert_eq!(ctx.app.config.temperature, expected, "{line:?}");
            }

            // A bare path-looking line is still chat when its first non-space
            // char is not a sigil at all.
            Box::pin(run_repl_command(&mut ctx, abort_signal, "usr/bin/env"))
                .await
                .expect("a sigil-less line is chat");
            assert_eq!(ctx.app.config.temperature, Some(0.6));
        });
    }

    #[test]
    fn usage_probe_set_command_prefix_refuses_bogus_values_and_the_marker_form_follows_the_sigil() {
        run_async(async {
            let mut ctx = chat_capable_ctx(CommandPrefix::Dot);
            let abort_signal = create_abort_signal();

            // A bogus value is refused naming the three accepted values and
            // the live prefix does not move, so the next dot-led line still
            // runs as a command.
            let err = Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                ".set command_prefix bogus",
            ))
            .await
            .expect_err("a bogus command_prefix value must be refused");
            let text = err.to_string();
            assert!(
                text.contains("dot") && text.contains("slash") && text.contains("both"),
                "{text}"
            );
            assert_eq!(ctx.command_prefix(), CommandPrefix::Dot);

            // The config-file aliases are honoured at the prompt as well.
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                ".set command_prefix either",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.command_prefix(), CommandPrefix::Both);
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "/set command_prefix /",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.command_prefix(), CommandPrefix::Slash);

            // The `.info` row reports the value that is live now, not the
            // one the session started with.
            let info = ctx.sysinfo(&ctx.app.config).unwrap();
            let row = info
                .lines()
                .find(|line| line.trim_start().starts_with("command_prefix"))
                .unwrap_or_else(|| panic!("no command_prefix row in:\n{info}"));
            assert!(row.trim_end().ends_with("slash"), "{row}");

            // The multi-line marker form is parsed with the configured sigil:
            // a slash command inside the markers runs...
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "::: /set temperature 0.3 :::",
            ))
            .await
            .unwrap();
            assert_eq!(ctx.app.config.temperature, Some(0.3));

            // ...and the retired dot form inside the markers is chat, so the
            // flag does not move and nothing is reported as unknown.
            Box::pin(run_repl_command(
                &mut ctx,
                abort_signal.clone(),
                "::: .set temperature 0.8 :::",
            ))
            .await
            .expect("a dot-led line is chat under slash, even inside ::: markers");
            assert_eq!(ctx.app.config.temperature, Some(0.3));

            // A slash-led line that is not a known command is still an
            // unknown command under slash, and the hint names `/help`.
            let err = Box::pin(run_repl_command(
                &mut ctx,
                abort_signal,
                "/definitely-not-a-command",
            ))
            .await
            .expect_err("an unknown slash command must be refused");
            let text = err.to_string();
            assert!(
                text.contains(r#""/help""#) && !text.contains(".help"),
                "{text}"
            );
        });
    }

    #[test]
    fn unquote_word_strips_only_a_matched_pair_of_quotes() {
        assert_eq!(unquote_word("'my db'"), "my db");
        assert_eq!(unquote_word("\"it's db\""), "it's db");
        assert_eq!(unquote_word("'my db\""), "'my db\"");
        assert_eq!(unquote_word("'"), "'");
        assert_eq!(unquote_word("\""), "\"");
        assert_eq!(unquote_word(""), "");
    }

    #[test]
    fn test_split_args_text() {
        assert_eq!(split_args_text("", false), (vec![], ""));
        assert_eq!(
            split_args_text("file.txt", false),
            (vec!["file.txt".into()], "")
        );
        assert_eq!(
            split_args_text("file.txt --", false),
            (vec!["file.txt".into()], "")
        );
        assert_eq!(
            split_args_text("file.txt -- hello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt -- \thello", false),
            (vec!["file.txt".into()], "\thello")
        );
        assert_eq!(
            split_args_text("file.txt --\nhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt --\r\nhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text("file.txt --\rhello", false),
            (vec!["file.txt".into()], "hello")
        );
        assert_eq!(
            split_args_text(r#"file1.txt 'file2.txt' "file3.txt""#, false),
            (
                vec!["file1.txt".into(), "file2.txt".into(), "file3.txt".into()],
                ""
            )
        );
        assert_eq!(
            split_args_text(r#"./file1.txt 'file1 - Copy.txt' file\ 2.txt"#, false),
            (
                vec![
                    "./file1.txt".into(),
                    "file1 - Copy.txt".into(),
                    "file 2.txt".into()
                ],
                ""
            )
        );
        assert_eq!(
            split_args_text(r#".\file.txt C:\dir\file.txt"#, true),
            (vec![".\\file.txt".into(), "C:\\dir\\file.txt".into()], "")
        );
        assert_eq!(
            split_args_text("résumé.png -- héllo", false),
            (vec!["résumé.png".to_string()], "héllo")
        );
        assert_eq!(
            split_args_text("📷.png 'my 📷.png' -- what is 📷?", false),
            (
                vec!["📷.png".to_string(), "my 📷.png".to_string()],
                "what is 📷?"
            )
        );
    }

    #[test]
    fn repl_commands_has_92_entries() {
        assert_eq!(REPL_COMMANDS.len(), 92);
    }

    #[test]
    fn run_command_is_listed_in_help_and_builtin_names() {
        let help = repl_help_text(CommandPrefix::Dot);
        assert!(help.lines().any(|line| line.starts_with(".run ")), "{help}");
        assert!(builtin_command_names().contains(&"run"));
    }

    #[test]
    fn mesh_verbs_and_repl_commands_never_drift() {
        let top_level = || mesh::COMMANDS.iter().filter(|spec| spec.group.is_empty());
        let expected: Vec<(String, &str)> =
            std::iter::once((".mesh".to_string(), mesh::OVERVIEW_SUMMARY))
                .chain(top_level().map(|spec| (format!(".mesh {}", spec.verb), spec.summary)))
                .chain(
                    mesh::GROUPS
                        .iter()
                        .map(|group| (format!(".mesh {}", group.name), group.summary)),
                )
                .collect();
        let rows: Vec<(String, &str)> = REPL_COMMANDS
            .iter()
            .filter(|cmd| cmd.name == ".mesh" || cmd.name.starts_with(".mesh "))
            .map(|cmd| (cmd.name.to_string(), cmd.description))
            .collect();
        assert_eq!(rows.len(), 20);
        assert_eq!(rows, expected);
    }

    /// The production code of this file as one string, for the scans that pin the order
    /// of the REPL's mesh calls.
    fn repl_production() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("repl")
            .join("mod.rs");
        source_scan::production_code(&path).join("\n")
    }

    /// Where `needle` sits in `source`, which must hold it exactly once.
    fn unique_at(source: &str, needle: &str, file: &str) -> usize {
        let first = source
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from {file}"));
        assert_eq!(source.rfind(needle), Some(first), "{needle} not unique");
        first
    }

    fn assert_in_order(what: &str, positions: &[usize]) {
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{what}: out of order at {positions:?}"
        );
    }

    #[test]
    fn the_envoy_sees_the_context_replaced_by_the_command_before_the_digest_observes_it() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let source = strip(&repl_production());
        let command = strip(
            &[
                "run_repl_",
                "command(ctx, self.abort_signal.clone(), &line)",
            ]
            .concat(),
        );
        let refresh = strip(&["self.mesh_host.", "refresh(&ctx.app)"].concat());
        let observe = strip(&["self.mesh_host.digest.lock().", "observe_session(ctx)"].concat());
        let idle_stop = strip(&["idle.", "stop().await;"].concat());
        let mesh_stop = strip(&["self.mesh_host.stop_envoy_and_", "node(mesh).await"].concat());
        let run_start = strip(&["pub async fn run(", "&mut self)"].concat());
        let replay_checked = strip(&["if let Err(err) = replay::", "render("].concat());
        let replay_propagated =
            strip(&["replay::", "render(app.as_ref(), &compressed, &active)?"].concat());

        let position = |needle: &str| {
            let first = source
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing"));
            assert_eq!(source.rfind(needle), Some(first), "{needle} not unique");
            first
        };
        // The autostart block refreshes the same hooks, so the refresh is located
        // relative to the per-turn command rather than as a unique needle.
        let position_after = |start: usize, needle: &str| {
            start
                + source[start..]
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} missing after {start}"))
        };
        let command_at = position(&command);
        let refresh_at = position_after(command_at, &refresh);
        let observe_at = position(&observe);
        assert!(
            command_at < refresh_at,
            "envoy refresh must follow the command"
        );
        assert!(
            refresh_at < observe_at,
            "digest must observe after the envoy refresh"
        );
        let mesh_stop_at = position(&mesh_stop);
        assert!(
            position(&idle_stop) < mesh_stop_at,
            "the idle driver must stop before the envoy and the node on shutdown"
        );
        let run_at = position(&run_start);
        let replay_at = position(&replay_checked);
        assert!(
            run_at < replay_at && replay_at < mesh_stop_at,
            "the history replay in Repl::run must precede the node's stop"
        );
        assert!(
            !source[run_at..mesh_stop_at].contains(&replay_propagated),
            "a replay failure in Repl::run must not skip the shutdown"
        );

        // The full-screen UI's host keeps the REPL's orders: at start, after every line,
        // and on the way out.
        let shared = strip(include_str!("../config/mesh_host.rs"));
        let in_shared = |needle: &str| unique_at(&shared, &strip(needle), "config/mesh_host.rs");
        assert_in_order(
            "the shared host installs the prefix and the hooks, then starts the idle driver and the envoy",
            &[
                in_shared(&["pub(crate) fn ", "install(app: &Arc<AppState>)"].concat()),
                in_shared(&["install_live_", "prefix(app.mesh.command_prefix());"].concat()),
                in_shared(&[".set_hook_", "sink("].concat()),
                in_shared(&[".set_digest_", "hook("].concat()),
                in_shared(&["fn start_", "workers("].concat()),
                in_shared(&["IdleDriver::", "start("].concat()),
                in_shared(&["EnvoyRunner::", "start("].concat()),
                in_shared(&["envoy.", "attach();"].concat()),
            ],
        );
        assert_in_order(
            "the shared host's refresh points the envoy, then the hooks, at the new app state",
            &[
                in_shared(&["fn ", "refresh(&self"].concat()),
                in_shared(&["self.envoy.", "refresh(app);"].concat()),
                in_shared(&["self.hooks.", "refresh(app);"].concat()),
            ],
        );
        assert_in_order(
            "the node must stop after the envoy on shutdown",
            &[
                in_shared(&["async fn stop_envoy_and_", "node("].concat()),
                in_shared(&["self.envoy.", "stop().await;"].concat()),
                in_shared(&["if let Err(err) = mesh.", "stop().await"].concat()),
                in_shared(&["mesh.clear_hook_", "sink();"].concat()),
            ],
        );
        let host = strip(include_str!("../tui/mesh_host.rs"));
        let in_host = |needle: &str| unique_at(&host, &strip(needle), "tui/mesh_host.rs");
        assert_in_order(
            "the TUI host's start installs the shared host and then starts its workers",
            &[
                in_host(&["pub(super) fn ", "start(ctx: &RequestContext)"].concat()),
                in_host(&["MeshHost::", "install(&ctx.app)"].concat()),
                in_host(&[".start_", "workers(notes.clone())"].concat()),
                in_host(&["fn auto", "start("].concat()),
            ],
        );
        assert_in_order(
            "the TUI host's line end runs the shared host's turn end",
            &[
                in_host(&["pub(super) fn after_", "line(&self"].concat()),
                in_host(&["self.after_", "turn(ctx, &self.notes, exiting);"].concat()),
            ],
        );
        assert_in_order(
            "the shared host's digest must observe after its envoy and hook refresh",
            &[
                in_shared(&["fn after_", "turn_then("].concat()),
                in_shared(&["self.", "refresh(&ctx.app);"].concat()),
                in_shared(
                    &[
                        "let mut digest = self.digest.",
                        "lock(); digest.observe_session(ctx);",
                    ]
                    .concat(),
                ),
            ],
        );
        assert_in_order(
            "the TUI host's shutdown keeps the REPL's stop order",
            &[
                in_host(&["async fn shut", "down(&self, ctx: &RequestContext)"].concat()),
                in_host(&["ctx.app.mesh.clear_", "notifier();"].concat()),
                in_host(&["ctx.app.mesh.clear_digest_", "hook();"].concat()),
                in_host(
                    &[
                        "let digest_shutdown = self.digest.lock().shut",
                        "down(); digest_shutdown.await;",
                    ]
                    .concat(),
                ),
                in_host(&["idle.", "stop().await;"].concat()),
                in_host(
                    &[
                        "self.stop_envoy_and_",
                        "node(Arc::clone(&ctx.app.mesh)).await;",
                    ]
                    .concat(),
                ),
                in_host(&["fn leave_", "behind(&self)"].concat()),
            ],
        );
    }

    #[test]
    fn repl_run_seeds_the_digest_session_after_autostart_and_before_the_first_turn() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let source = strip(&repl_production());
        let run_start = strip(&["pub async fn run(", "&mut self)"].concat());
        let autostart = strip(&["mesh::auto", "start(&mut ctx).await"].concat());
        let seed = strip(&["digest.lock().", "observe_session(&self.ctx.read());"].concat());
        let first_turn = strip(
            &[
                "let sig = { let _keyboard = LineEditorGuard::hold(); self.editor.",
                "read_line(&self.prompt) };",
            ]
            .concat(),
        );

        let position = |needle: &str| {
            let first = source
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing"));
            assert_eq!(source.rfind(needle), Some(first), "{needle} not unique");
            first
        };
        let seed_at = position(&seed);
        assert!(
            position(&run_start) < position(&autostart) && position(&autostart) < seed_at,
            "the seed follows the autostart inside Repl::run"
        );
        assert!(
            seed_at < position(&first_turn),
            "the seed precedes the turn loop"
        );

        // The full-screen UI seeds after its join and before its loop takes the first line.
        let run_loop = strip(include_str!("../tui/run_loop.rs"));
        let in_run_loop = |needle: &str| unique_at(&run_loop, &strip(needle), "tui/run_loop.rs");
        let tui_join = in_run_loop(&["mesh.auto", "start(ctx, tx.clone())"].concat());
        let tui_seed = in_run_loop(&["mesh.observe_", "session(ctx);"].concat());
        let tui_loop = in_run_loop(&["run_loop(&mut ", "shell, ctx).await"].concat());
        assert!(
            tui_join < tui_seed && tui_seed < tui_loop,
            "tui::run seeds the digest after the join and before the loop"
        );
    }

    #[test]
    fn the_mesh_autostarts_inside_repl_run_before_the_first_prompt() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let source = strip(&repl_production());
        let run_start = strip(&["pub async fn run(", "&mut self)"].concat());
        let gate = strip(&["if mesh::autostart_", "wanted(&self.ctx.read()) {"].concat());
        let autostart = strip(&["mesh::auto", "start(&mut ctx).await"].concat());
        let surfaced = strip(
            &[
                "if let Err(err) = result { render_command_",
                "error(MeshVerbError::wrap(err), self.command_prefix()); println!() }",
            ]
            .concat(),
        );
        let banner = strip(&["emit_pause_", "banner(&self.ctx.read());"].concat());
        let read_line = strip(&["self.editor.", "read_line(&self.prompt)"].concat());

        let position = |needle: &str| {
            let first = source
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing"));
            assert_eq!(source.rfind(needle), Some(first), "{needle} not unique");
            first
        };
        let run_at = position(&run_start);
        let gate_at = position(&gate);
        let autostart_at = position(&autostart);
        let surfaced_at = position(&surfaced);
        let banner_at = position(&banner);
        assert!(
            run_at < gate_at && gate_at < autostart_at,
            "Repl::run joins only when config.yaml enables the mesh"
        );
        assert!(
            autostart_at < surfaced_at && surfaced_at < banner_at,
            "an autostart failure is rendered and the REPL goes on to its banner"
        );
        assert!(
            banner_at < position(&read_line),
            "the join must settle before the first prompt is read"
        );

        // The full-screen UI joins inside tui::run under the same gate, before its loop
        // takes the first line, and its host hands a refusal back as a notice, except
        // one for want of a session, which it holds back as a note.
        let run_loop = strip(include_str!("../tui/run_loop.rs"));
        let in_run_loop = |needle: &str| unique_at(&run_loop, &strip(needle), "tui/run_loop.rs");
        let tui_run = in_run_loop(&["pub async fn run(", "mut ctx: RequestContext)"].concat());
        let tui_gate =
            in_run_loop(&["if crate::repl::mesh::autostart_", "wanted(&ctx) {"].concat());
        let tui_join = in_run_loop(&["mesh.auto", "start(ctx, tx.clone())"].concat());
        let tui_loop = in_run_loop(&["run_loop(&mut ", "shell, ctx).await"].concat());
        assert!(
            tui_run < tui_gate && tui_gate < tui_join && tui_join < tui_loop,
            "tui::run joins only when config.yaml enables the mesh, before its loop"
        );
        let host = strip(include_str!("../tui/mesh_host.rs"));
        let in_host = |needle: &str| unique_at(&host, &strip(needle), "tui/mesh_host.rs");
        let host_join = in_host(&autostart);
        let host_held = in_host(
            &[
                "if let Err(err) = result { if err.root_cause().to_string() == MESH_NEEDS_",
                "SESSION { host.session_note.store(true, Ordering::SeqCst);",
            ]
            .concat(),
        );
        let host_surfaced = in_host(
            &[
                "} else { let text = command_",
                "error_text(&MeshVerbError::wrap(err),",
            ]
            .concat(),
        );
        assert!(
            host_join < host_held && host_held < host_surfaced,
            "an autostart failure in the TUI other than the session refusal is rendered as a notice"
        );
        assert_in_order(
            "the TUI host's join brackets autostart like a turn and refreshes like the REPL",
            &[
                in_host(&["fn auto", "start("].concat()),
                in_host(&["publish_mesh_snapshot(&ctx, TurnState::", "working_now());"].concat()),
                in_host(&["mesh::auto", "start(&mut ctx).await;"].concat()),
                in_host(&["host.", "refresh(&ctx.app);"].concat()),
                in_host(&["publish_mesh_snapshot(&ctx, TurnState::", "idle_now());"].concat()),
                in_host(&["fn observe_", "session("].concat()),
            ],
        );
    }

    /// Every REPL path that enters a session passes `mesh::after_session_entered` once the
    /// session is in use and its history replayed, and every path that exits one passes
    /// `mesh::before_session_left` first, reporting a refused stop only after the exit.
    /// The paths, in source order: the `.session` arm (its graph-agent bail first), the
    /// `.agent <name> [session]` arm, `.exit session`, `.exit agent`, and a macro run from
    /// the prompt, which joins once its steps are done. The enumeration is closed against
    /// the production code of this file: every `use_session`, `use_agent`, `exit_session`,
    /// `exit_agent_session`, `exit_agent` and `macro_execute` call is one of those, the
    /// REPL's own shutdown stops the node before its `exit_session`, and `.fork`, the one
    /// session switch, re-keys the running node onto the fork instead of leaving.
    #[test]
    fn every_session_enter_and_leave_path_passes_the_mesh_join_and_leave_sites() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let source = strip(&repl_production());
        let position = |needle: &str| {
            let first = source
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing"));
            assert_eq!(source.rfind(needle), Some(first), "{needle} not unique");
            first
        };
        let position_after = |start: usize, needle: &str| {
            start
                + source[start..]
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} missing after {start}"))
        };
        let count = |needle: &str| source.matches(needle).count();
        let join_site = strip(&["mesh::after_session_", "entered(ctx).await;"].concat());
        let leave_site = strip(&["let left = mesh::before_session_", "left(ctx).await;"].concat());
        let reported = strip(&[".await?; left", "?; }"].concat());
        let replayed =
            strip(&["replay::render(app.as_ref(), &compressed, &act", "ive)?; }"].concat());

        // The transitions themselves, each named once here and nowhere else.
        let use_session = position(&strip(
            &[
                "ctx.use_",
                "session(app.as_ref(), args, abort_signal.clone())",
            ]
            .concat(),
        ));
        let use_agent = position(&strip(
            &[
                "ctx.use_",
                "agent(app.as_ref(), agent_name, session_name, abort_signal.clone())",
            ]
            .concat(),
        ));
        let agent_session_exited = position(&strip(&["ctx.exit_agent_", "session()?;"].concat()));
        let session_exited = position(&strip(&["} else { ctx.exit_", "session()?; }"].concat()));
        let agent_exited = position(&strip(&["ctx.exit_", "agent(app.as_ref())?;"].concat()));
        let macro_run = position(&strip(
            &[
                "Box::pin(macro_",
                "execute(ctx, name, args, abort_signal)).await;",
            ]
            .concat(),
        ));
        let shutdown_stop = position(&strip(
            &["self.mesh_host.stop_envoy_and_", "node(mesh).await"].concat(),
        ));
        let shutdown_exit = position(&strip(&["self.ctx.write().exit_", "session();"].concat()));
        assert_eq!(count(&strip("ctx.use_session(")), 1, "one `.session` entry");
        assert_eq!(count(&strip("ctx.use_agent(")), 1, "one `.agent` entry");
        assert_eq!(
            count(&strip("exit_session()")),
            2,
            "`.exit session` and the REPL's shutdown"
        );
        assert_eq!(count(&strip("exit_agent_session()")), 1);
        assert_eq!(count(&strip("exit_agent(app.as_ref())")), 1);
        assert_eq!(
            count(&strip("macro_execute(ctx")),
            1,
            "every macro run from the prompt goes through run_macro_from_prompt"
        );
        assert_eq!(
            count(&strip("run_macro_from_prompt(ctx,")),
            3,
            "`.macro <name>`, `.macro <name> <args>` for a macro that is not enabled, and the macro's own name"
        );
        assert_eq!(
            count(&join_site),
            3,
            "the join site: .session, .agent, a macro from the prompt"
        );
        assert_eq!(
            count(&leave_site),
            2,
            "the leave site: .exit session, .exit agent"
        );

        // `.session`: graph bail, use_session, replay, join, banner.
        let session_arm = position(&strip(&["\".sess", "ion\" => {"].concat()));
        // The same bail guards `.undo`, so it is located relative to the arm.
        let graph_bail = position_after(
            session_arm,
            &strip(&["bail!(\"{}\", graph::no_session_", "block_text(&name));"].concat()),
        );
        let session_replayed = position_after(use_session, &replayed);
        let session_join = position_after(use_session, &join_site);
        let session_banner = position_after(use_session, &strip("emit_pause_banner(ctx); }"));
        assert!(
            session_arm < graph_bail && graph_bail < use_session,
            "a graph agent bails before any session or mesh code"
        );
        assert!(
            use_session < session_replayed
                && session_replayed < session_join
                && session_join < session_banner,
            "the `.session` join follows the entered session's replay and precedes the banner"
        );

        // `.agent <name> [session]`: use_agent, replay, join, banner (only with a session).
        let agent_replayed = position_after(use_agent, &replayed);
        let agent_join = position_after(use_agent, &join_site);
        let agent_banner = position_after(
            use_agent,
            &strip("if ctx.session.is_some() { emit_pause_banner(ctx); }"),
        );
        assert!(
            session_join < use_agent
                && use_agent < agent_replayed
                && agent_replayed < agent_join
                && agent_join < agent_banner,
            "the `.agent` join follows the entered session's replay and precedes the banner"
        );
        assert!(
            !source[use_agent..agent_join].contains(&strip("exit_session")),
            "nothing between use_agent and the join exits the session"
        );

        // `.exit session`: leave, exit (agent session or plain), report.
        let exit_session_arm = position(&strip(
            &[
                "Some(\"session\") => { let left = mesh::before_session_",
                "left(ctx).await;",
            ]
            .concat(),
        ));
        let exit_session_left = position_after(exit_session_arm, &leave_site);
        let exit_session_reported = position_after(exit_session_arm, &reported);
        assert!(
            exit_session_arm < exit_session_left
                && exit_session_left < agent_session_exited
                && agent_session_exited < session_exited
                && session_exited < exit_session_reported,
            "the mesh is left before the session is exited; a refused stop is reported after"
        );

        // `.exit agent`: leave, exit_agent (which takes the agent's session out), report.
        let exit_agent_arm = position(&strip(
            &[
                "Some(\"agent\") => { let left = mesh::before_session_",
                "left(ctx).await;",
            ]
            .concat(),
        ));
        let exit_agent_left = position_after(exit_agent_arm, &leave_site);
        let exit_agent_reported = position_after(exit_agent_arm, &reported);
        assert!(
            exit_session_reported < exit_agent_arm
                && exit_agent_arm < exit_agent_left
                && exit_agent_left < agent_exited
                && agent_exited < exit_agent_reported,
            "the mesh is left before the agent takes its session out; a refused stop is reported after"
        );
        let rag_arm = position(&strip(
            &["Some(\"rag\") => { ctx.exit_", "rag()?; }"].concat(),
        ));
        assert!(rag_arm < exit_agent_arm, "arm order: session, rag, agent");
        assert!(
            !source[exit_session_left..exit_agent_reported]
                .contains(&strip("set_mesh_enabled_for_session")),
            "leaving on an exit does not touch the in-memory `mesh.enabled`"
        );

        // A macro from the prompt: its steps run first, the join gate asks once it is done.
        let macro_join = position_after(macro_run, &join_site);
        let macro_result = position_after(macro_run, &strip("result }"));
        assert!(
            exit_agent_reported < macro_run && macro_run < macro_join && macro_join < macro_result,
            "a macro from the prompt joins the session its steps left entered before its result is reported"
        );

        // The REPL's shutdown and the one session switch.
        assert!(
            shutdown_stop < shutdown_exit && shutdown_exit < session_arm,
            "Repl::run stops the node before exiting the session it served"
        );
        let rekey = position(&strip(
            &["ctx.app.mesh.re", "key(pending.rekey.clone()).await"].concat(),
        ));
        let committed = position(&strip(&["ctx.commit_", "fork(pending)"].concat()));
        assert!(
            rekey < committed,
            "`.fork` re-keys the node before switching the session"
        );
        assert_eq!(count(&strip("commit_fork(")), 1);

        // The full-screen UI's exit work stops the node, under its output capture, before
        // it cancels the background tasks and exits the session the node served.
        let control = strip(include_str!("../tui/control.rs"));
        let in_control = |needle: &str| unique_at(&control, needle, "tui/control.rs");
        let exit_work = in_control(&strip(&["pub(super) fn spawn_", "exit("].concat()));
        let tui_stop = in_control(&strip(&["mesh.shut", "down(&ctx).await;"].concat()));
        let capture = exit_work
            + control[exit_work..]
                .find(&strip(&["FdRedirect::", "begin("].concat()))
                .expect("the exit work captures its output");
        let cancel = in_control(&strip(
            &[
                "ctx.cancel_background_",
                "tasks_and_wait(EXIT_CANCEL_WAIT).await;",
            ]
            .concat(),
        ));
        let tui_exit = in_control(&strip(&["let result = ctx.exit_", "session();"].concat()));
        assert!(
            capture < tui_stop && tui_stop < cancel && cancel < tui_exit,
            "the TUI's exit work stops the node before exiting the session it served"
        );
    }

    #[test]
    fn one_shot_entry_points_never_autostart_the_mesh() {
        let main = source_scan::production_code(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join("main.rs"),
        )
        .join("\n");
        assert!(
            main.contains("fn main() -> Result<()>"),
            "the scan does not reach main.rs's entry point"
        );
        assert!(
            !main.contains("autostart"),
            "main.rs must reach the mesh autostart only through Repl::run and tui::run"
        );
        let code_lines_naming_autostart = include_str!("../tui/run_loop.rs")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//") && line.contains("autostart"))
            .count();
        assert_eq!(
            code_lines_naming_autostart, 2,
            "the gate and the join in tui::run are run_loop.rs's only autostart code lines"
        );
    }

    #[test]
    fn redraw_without_history_fails_and_rejects_unknown_args() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "redraw");
            let abort_signal = create_abort_signal();

            let result =
                Box::pin(run_repl_command(&mut ctx, abort_signal.clone(), ".redraw")).await;
            let err = result.expect_err("nothing to redraw without a session or last message");
            assert!(err.to_string().contains("Nothing to redraw"), "{err}");

            let result = Box::pin(run_repl_command(&mut ctx, abort_signal, ".redraw bogus")).await;
            let err = result.expect_err("unknown sub-command must be rejected");
            assert!(err.to_string().contains("Unknown command"), "{err}");
        });
    }

    #[test]
    fn redraw_reprints_the_last_message_without_a_session() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "redraw");
            ctx.macro_flag = true;
            let input = Input::from_str(&ctx, "what time is it", None).unwrap();
            ctx.last_message = Some(LastMessage::new(input, "noon".to_string()));
            let abort_signal = create_abort_signal();

            let result = Box::pin(run_repl_command(&mut ctx, abort_signal, ".redraw")).await;

            assert!(result.is_ok(), "{result:?}");
        });
    }

    #[test]
    fn redraw_session_without_a_session_fails() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "redraw");
            let abort_signal = create_abort_signal();

            let result =
                Box::pin(run_repl_command(&mut ctx, abort_signal, ".redraw session")).await;

            let err = result.expect_err("no session to replay");
            assert!(err.to_string().contains(".redraw"), "{err}");
        });
    }

    #[test]
    fn runs_inside_a_macro_bails_like_mesh() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "runs-macro");
            ctx.macro_flag = true;
            for line in [".runs show 1", ".mesh status"] {
                let result =
                    Box::pin(run_repl_command(&mut ctx, create_abort_signal(), line)).await;
                let err = result.expect_err("a macro cannot run it");
                assert!(
                    err.to_string().contains("you are in a macro"),
                    "{line}: {err}"
                );
            }
        });
    }

    #[test]
    fn list_usage_names_runs() {
        run_async(async {
            let ctx = ctx_with_hooks(&[], "list-usage");
            let usage = list_output(&ctx, None).await.unwrap();
            assert!(usage.contains("|runs [GROUP]>"), "{usage}");
        });
    }

    #[test]
    fn list_todo_prints_the_markdown_list() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "list-todo");
            with_app_config(&mut ctx, |config| config.auto_continue = true);
            ctx.edit_todos(|t| t.init("Ship X"));
            ctx.edit_todos(|t| t.add("Implement", None)).unwrap();
            ctx.edit_todos(|t| t.add("Old approach", None)).unwrap();
            ctx.edit_todos(|t| t.add("Prototype", Some(2))).unwrap();
            ctx.edit_todos(|t| t.remove(2, "switched to the event bus"))
                .unwrap();

            assert_eq!(
                list_output(&ctx, Some("todo")).await.unwrap(),
                format!("{}\n", ctx.todo().list().render_markdown())
            );
            let usage = list_output(&ctx, None).await.unwrap();
            assert!(usage.contains("|todo|"), "{usage}");
        });
    }

    #[tokio::test]
    #[serial]
    async fn list_runs_and_list_runs_group_print_the_runs_list() {
        let daemon = crate::runs::engine::test_daemon::TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();
        let cache_dir = paths.dir().parent().unwrap().to_path_buf();
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &cache_dir);
        let ctx = ctx_with_hooks(&[], "list-runs");

        for (args, group) in [
            ("runs", None),
            ("runs default", Some("default")),
            ("runs  reviews ", Some("reviews")),
        ] {
            assert_eq!(
                list_output(&ctx, Some(args)).await.unwrap(),
                runs::list_text(paths, group).await.unwrap(),
                "{args}"
            );
        }
    }

    #[test]
    fn redraw_session_with_an_empty_session_succeeds() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "redraw");
            ctx.session = Some(Session::default());
            let abort_signal = create_abort_signal();

            let result =
                Box::pin(run_repl_command(&mut ctx, abort_signal, ".redraw session")).await;

            assert!(result.is_ok(), "{result:?}");
        });
    }

    #[test]
    fn redraw_session_replays_a_populated_session() {
        run_async(async {
            let mut ctx = ctx_with_hooks(&[], "redraw");
            let input = Input::from_str(&ctx, "what time is it", None).unwrap();
            let mut session = Session::default();
            session.add_message(&input, "noon").unwrap();
            ctx.session = Some(session);
            let abort_signal = create_abort_signal();

            let result =
                Box::pin(run_repl_command(&mut ctx, abort_signal, ".redraw session")).await;

            assert!(result.is_ok(), "{result:?}");
        });
    }

    #[test]
    fn repl_help_mentions_ctrl_l_and_redraw_together() {
        let help = repl_help_text(CommandPrefix::Dot);

        let lines: Vec<&str> = help
            .lines()
            .filter(|line| line.contains("Ctrl+L") && line.contains("\".redraw\""))
            .collect();
        assert_eq!(lines.len(), 1, "{help}");
    }

    #[test]
    fn parse_prompt_call_args_splits_on_first_equals_and_unquotes() {
        let words = vec![
            "path=notes.txt".to_string(),
            r#"style="a b""#.to_string(),
            "expr=a=b".to_string(),
        ];

        let args = parse_prompt_call_args(&words).unwrap();

        assert_eq!(args["path"], "notes.txt");
        assert_eq!(args["style"], "a b");
        assert_eq!(args["expr"], "a=b");
    }

    #[test]
    fn parse_prompt_call_args_rejects_words_without_equals() {
        let err = parse_prompt_call_args(&["positional".to_string()])
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "Invalid prompt argument 'positional': arguments must be key=value pairs"
        );
    }

    #[test]
    fn prompt_arg_inquire_label_sanitizes_all_components() {
        assert_eq!(
            prompt_arg_inquire_label("srv", "summarize", "path"),
            "Prompt 'summarize' on 'srv' requires 'path':"
        );
        assert_eq!(
            prompt_arg_inquire_label("s\u{1b}[31mrv", "sum\u{1b}]0;x\u{7}marize", "pa\u{7}th"),
            "Prompt 'summarize' on 'srv' requires 'pa th':"
        );
    }

    /// The arguments a `.prompt` call leaves out are asked for through
    /// the context's prompter, one Input question per key in declaration
    /// order; a cancel on any of them ends the call with the key named.
    #[test]
    fn missing_prompt_args_are_asked_through_the_prompter() {
        let mut ctx = repl_ctx();
        let prompter = Arc::new(ScriptedPrompter::new(vec![
            PromptAnswer::Text("notes.txt".to_string()),
            PromptAnswer::Text("terse".to_string()),
        ]));
        ctx.prompter = prompter.clone();

        let filled = prompt_missing_args(
            &ctx,
            "srv",
            "summarize",
            vec!["path".to_string(), "style".to_string()],
        )
        .unwrap();

        assert_eq!(
            filled,
            vec![
                ("path".to_string(), "notes.txt".to_string()),
                ("style".to_string(), "terse".to_string()),
            ]
        );
        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|req| req.action == PromptAction::Input));
        assert_eq!(
            requests[0].question,
            "Prompt 'summarize' on 'srv' requires 'path':"
        );
        assert_eq!(
            requests[1].question,
            "Prompt 'summarize' on 'srv' requires 'style':"
        );
        assert!(
            prompt_missing_args(&ctx, "srv", "summarize", Vec::new())
                .unwrap()
                .is_empty()
        );

        ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
        let err =
            prompt_missing_args(&ctx, "srv", "summarize", vec!["path".to_string()]).unwrap_err();
        assert_eq!(err.to_string(), "Failed to read prompt argument 'path'");
        assert_eq!(
            err.root_cause().to_string(),
            "Operation was canceled by the user"
        );
    }

    /// With no human to fill them in, the missing arguments end the call
    /// before anything reaches the server.
    #[test]
    fn missing_prompt_args_with_no_human_end_the_call() {
        let mut ctx = repl_ctx();
        ctx.prompter = Arc::new(crate::prompt::HeadlessPrompter);

        let err =
            prompt_missing_args(&ctx, "srv", "summarize", vec!["path".to_string()]).unwrap_err();

        assert!(err.is::<crate::prompt::NeedsHuman>(), "{err:?}");
        assert_eq!(
            err.to_string(),
            "The input prompt needs a human and none is attached to this run; \
             run it without --headless or --acp-server"
        );
    }

    fn ctx_with_claude_clients(clients: &str) -> RequestContext {
        let mut ctx = repl_ctx();
        with_app_config(&mut ctx, |config| {
            config.clients = serde_yaml::from_str(clients).unwrap();
        });
        ctx
    }

    /// A named client is signed in even when the current model belongs to
    /// another one. The paste flow's terminal check names the client it
    /// was started for, and stops before any URL or browser.
    #[test]
    #[serial]
    fn authenticate_with_a_name_runs_the_flow_for_that_client() {
        let _headless = crate::testing::AtomicFlagGuard::set(&crate::utils::HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = crate::config::conflict::prompt_script::install_non_interactive();
        let mut ctx = ctx_with_claude_clients(
            "- type: claude\n  name: work\n  auth: oauth\n- type: claude\n  name: home\n  auth: oauth\n",
        );
        let prompter = Arc::new(ScriptedPrompter::refusing());
        ctx.prompter = prompter.clone();
        assert_ne!(ctx.current_model().client_name(), "home");

        let err = run_async(repl_command(&mut ctx, ".authenticate  home ")).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'home' with OAuth non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    fn authenticate_rejects_a_client_without_oauth_or_unknown() {
        let mut ctx = ctx_with_claude_clients("- type: claude\n  name: keyed\n");

        for name in ["keyed", "nosuch"] {
            let err =
                run_async(repl_command(&mut ctx, &format!(".authenticate {name}"))).unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("Client '{name}' not found or doesn't support OAuth")
            );
        }
    }

    #[test]
    fn authenticate_with_a_second_word_is_refused_with_the_usage() {
        let mut ctx = ctx_with_claude_clients("- type: claude\n  name: work\n  auth: oauth\n");

        let err = run_async(repl_command(&mut ctx, ".authenticate work extra")).unwrap_err();

        assert_eq!(err.to_string(), ctx.render_hints(AUTHENTICATE_USAGE));
        assert!(err.to_string().starts_with("Usage: "), "{err}");
    }

    #[test]
    fn authenticate_without_a_name_still_checks_the_current_models_client() {
        let mut ctx = ctx_with_claude_clients(
            "- type: claude\n  name: work\n  auth: oauth\n- type: claude\n  name: keyed\n  api_key: sk-test\n",
        );
        ctx.model = Model::new("keyed", "claude-test");

        let err = run_async(repl_command(&mut ctx, ".authenticate")).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Client 'keyed' doesn't either support OAuth or isn't configured to use it (i.e. uses an API key instead)"
        );
    }

    fn client_add_ctx(
        vault: &crate::vault::Vault,
        prompter: Arc<ScriptedPrompter>,
    ) -> RequestContext {
        let mut app = AppState::test_default();
        app.vault = Arc::new(vault.clone());
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        ctx.prompter = prompter;
        ctx
    }

    /// The answers that add a generic OpenAI-compatible client on a server
    /// nobody listens on, keeping the default model. Each of `names` is
    /// typed in turn at the name question.
    fn generic_client_answers(names: &[&str]) -> Vec<PromptAnswer> {
        let mut answers = vec![PromptAnswer::Selected("openai-compatible".to_string())];
        answers.extend(
            names
                .iter()
                .map(|name| PromptAnswer::Text(name.to_string())),
        );
        answers.extend([
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text("sk-lab".to_string()),
            PromptAnswer::Text("llama3.3".to_string()),
            PromptAnswer::Confirmed(false),
        ]);
        answers
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_add_appends_to_the_config_and_leaves_the_session_alone() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-add");
        let store = crate::testing::TempLocalVault::new("repl-client-add");
        let path = guard.path.join("config.yaml");
        assert_eq!(paths::config_file(), path);
        std::fs::write(&path, "clients:\n- type: openai\n").unwrap();
        let prompter = Arc::new(ScriptedPrompter::new(generic_client_answers(&["lab box"])));
        let ctx = client_add_ctx(&store.vault, prompter.clone());
        let model_before = ctx.current_model().id();
        let mut notices = Vec::new();

        add_client(&ctx, &mut |line| notices.push(line.to_string()))
            .await
            .unwrap();

        assert_eq!(prompter.requests().len(), 6);
        assert!(
            prompter.requests()[4]
                .help
                .as_deref()
                .unwrap()
                .starts_with("Fetch models failed: ")
        );
        assert_eq!(
            notices,
            [format!(
                "Added client 'lab-box' to {}.\nRestart coyote for the change to take effect.",
                path.display()
            )]
        );
        let edited = std::fs::read_to_string(&path).unwrap();
        assert!(edited.contains("  name: lab-box\n"), "{edited}");
        assert_eq!(ctx.current_model().id(), model_before);
        assert!(ctx.app.config.clients.is_empty());
    }

    /// The names already taken are read from the file on every run, so a
    /// client added earlier in the session is a clash for the next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_add_twice_in_a_session_asks_again_for_a_taken_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-add-twice");
        let store = crate::testing::TempLocalVault::new("repl-client-add-twice");
        std::fs::write(guard.path.join("config.yaml"), "clients:\n- type: openai\n").unwrap();
        let first = Arc::new(ScriptedPrompter::new(generic_client_answers(&["lab box"])));
        let mut ctx = client_add_ctx(&store.vault, first);
        add_client(&ctx, &mut |_| {}).await.unwrap();
        let second = Arc::new(ScriptedPrompter::new(generic_client_answers(&[
            "lab box", "lab-2",
        ])));
        ctx.prompter = second.clone();

        add_client(&ctx, &mut |_| {}).await.unwrap();

        let questions: Vec<String> = second
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            questions[1..3],
            [
                "Provider Name (required):".to_string(),
                crate::prompt::reask(
                    "The name clashes with the existing client 'lab-box'.",
                    "Provider Name (required):"
                ),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_add_without_a_config_file_points_to_the_cli() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-add-missing");
        let store = crate::testing::TempLocalVault::new("repl-client-add-missing");
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let mut ctx = client_add_ctx(&store.vault, prompter.clone());

        let err = repl_command(&mut ctx, ".client add").await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "There is no config file at {}; run `coyote --add-client` to create one",
                guard.path.join("config.yaml").display()
            )
        );
        assert!(prompter.requests().is_empty());
        assert!(!guard.path.join("config.yaml").exists());
    }

    /// Inside a sandbox the refusal comes first, even with no config file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_add_in_a_sandbox_refuses_before_checking_for_the_file() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-add-sandbox");
        let store = crate::testing::TempLocalVault::new("repl-client-add-sandbox");
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let mut ctx = client_add_ctx(&store.vault, prompter.clone());

        let err = repl_command(&mut ctx, ".client add").await.unwrap_err();

        assert_eq!(err.to_string(), SANDBOX_REFUSAL);
        assert!(prompter.requests().is_empty());
        assert!(!guard.path.join("config.yaml").exists());
    }

    /// The usage line goes through `println!`, which the test harness
    /// captures before it reaches fd 1, so only its side effects are checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_without_exactly_add_only_prints_the_usage() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-usage");
        let store = crate::testing::TempLocalVault::new("repl-client-usage");
        let path = guard.path.join("config.yaml");
        let original = "clients:\n- type: openai\n";
        std::fs::write(&path, original).unwrap();
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let mut ctx = client_add_ctx(&store.vault, prompter.clone());

        for line in [
            ".client",
            ".client foo",
            ".client add extra",
            ".client remove",
            ".client remove openai extra",
        ] {
            repl_command(&mut ctx, line).await.unwrap();
        }
        assert!(prompter.requests().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_remove_asks_then_removes_the_named_client() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-remove");
        let store = crate::testing::TempLocalVault::new("repl-client-remove");
        let path = guard.path.join("config.yaml");
        let original = "clients:\n- type: openai\n- type: claude\n";
        std::fs::write(&path, original).unwrap();
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]));
        let mut ctx = client_add_ctx(&store.vault, prompter.clone());

        repl_command(&mut ctx, ".client remove claude")
            .await
            .unwrap();

        let questions: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            questions,
            [format!("Remove client 'claude' from '{}'?", path.display())]
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "clients:\n- type: openai\n"
        );
        assert_eq!(
            std::fs::read_to_string(guard.path.join("config.yaml.bak")).unwrap(),
            original
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn client_remove_of_an_unknown_client_fails_without_asking() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = crate::testing::TestConfigDirGuard::new("repl-client-remove-unknown");
        let store = crate::testing::TempLocalVault::new("repl-client-remove-unknown");
        let path = guard.path.join("config.yaml");
        let original = "clients:\n- type: openai\n";
        std::fs::write(&path, original).unwrap();
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let mut ctx = client_add_ctx(&store.vault, prompter.clone());

        let err = repl_command(&mut ctx, ".client remove groq")
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "There is no client 'groq' in '{}'; its clients are 'openai'",
                path.display()
            )
        );
        assert!(prompter.requests().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn parse_repl_install_routes_categories_to_builtins() {
        assert_eq!(
            parse_repl_install(Some("agents")),
            ReplInstallDispatch::Builtins(AssetCategory::Agents)
        );
    }

    #[test]
    fn parse_repl_install_routes_other_values_to_unified_dispatch() {
        assert_eq!(
            parse_repl_install(Some("https://github.com/x/y")),
            ReplInstallDispatch::Unified("https://github.com/x/y")
        );
        assert_eq!(
            parse_repl_install(Some("my-bundle")),
            ReplInstallDispatch::Unified("my-bundle")
        );
    }

    #[test]
    fn parse_repl_install_empty_args_ask_for_usage() {
        assert_eq!(parse_repl_install(None), ReplInstallDispatch::Usage);
        assert_eq!(parse_repl_install(Some("  ")), ReplInstallDispatch::Usage);
    }

    #[test]
    fn parse_repl_install_rejects_extra_tokens_after_a_category() {
        assert_eq!(
            parse_repl_install(Some("agents --force")),
            ReplInstallDispatch::Usage
        );
        assert_eq!(
            parse_repl_install(Some("agents extra")),
            ReplInstallDispatch::Usage
        );
    }

    #[test]
    fn parse_repl_install_routes_help_from_any_position() {
        assert_eq!(
            parse_repl_install(Some("--help")),
            ReplInstallDispatch::Help
        );
        assert_eq!(parse_repl_install(Some("-h")), ReplInstallDispatch::Help);
        assert_eq!(
            parse_repl_install(Some("agents --help")),
            ReplInstallDispatch::Help
        );
        assert_eq!(
            parse_repl_install(Some("owner/repo --help")),
            ReplInstallDispatch::Help
        );
    }

    #[test]
    fn parse_repl_uninstall_routes_run_help_and_usage() {
        assert_eq!(
            parse_repl_uninstall(Some("my-bundle --yes")),
            ReplUninstallDispatch::Run("my-bundle".to_string(), true)
        );
        assert_eq!(
            parse_repl_uninstall(Some("my-bundle")),
            ReplUninstallDispatch::Run("my-bundle".to_string(), false)
        );
        assert_eq!(
            parse_repl_uninstall(Some("--help")),
            ReplUninstallDispatch::Help
        );
        assert_eq!(
            parse_repl_uninstall(Some("my-bundle -h")),
            ReplUninstallDispatch::Help
        );
        assert_eq!(
            parse_repl_uninstall(Some("--force my-bundle")),
            ReplUninstallDispatch::Usage
        );
        assert_eq!(parse_repl_uninstall(None), ReplUninstallDispatch::Usage);
    }

    #[test]
    fn parse_repl_save_session_routes_name_and_scope_in_either_order() {
        assert_eq!(
            parse_repl_save_session(None),
            ReplSaveSessionDispatch::Run {
                name: None,
                scope: None
            }
        );
        assert_eq!(
            parse_repl_save_session(Some("notes")),
            ReplSaveSessionDispatch::Run {
                name: Some("notes".to_string()),
                scope: None
            }
        );
        assert_eq!(
            parse_repl_save_session(Some("notes --workspace")),
            ReplSaveSessionDispatch::Run {
                name: Some("notes".to_string()),
                scope: Some(SessionScope::Workspace)
            }
        );
        assert_eq!(
            parse_repl_save_session(Some("--global notes")),
            ReplSaveSessionDispatch::Run {
                name: Some("notes".to_string()),
                scope: Some(SessionScope::Global)
            }
        );
        assert_eq!(
            parse_repl_save_session(Some("--workspace")),
            ReplSaveSessionDispatch::Run {
                name: None,
                scope: Some(SessionScope::Workspace)
            }
        );
    }

    #[test]
    fn parse_repl_save_session_rejects_conflicts_and_unknown_flags_but_joins_spaced_names() {
        assert_eq!(
            parse_repl_save_session(Some("--workspace --global")),
            ReplSaveSessionDispatch::Conflict
        );
        assert_eq!(
            parse_repl_save_session(Some("notes --force")),
            ReplSaveSessionDispatch::Usage
        );
        assert_eq!(
            parse_repl_save_session(Some("one two")),
            ReplSaveSessionDispatch::Run {
                name: Some("one two".to_string()),
                scope: None
            }
        );
        assert_eq!(
            parse_repl_save_session(Some("--help")),
            ReplSaveSessionDispatch::Help
        );
        assert_eq!(
            parse_repl_save_session(Some("notes -h")),
            ReplSaveSessionDispatch::Help
        );
        assert_eq!(
            parse_repl_save_session(Some("--workspace --global -h")),
            ReplSaveSessionDispatch::Help
        );
        assert_eq!(
            parse_repl_save_session(Some("--global notes --global")),
            ReplSaveSessionDispatch::Run {
                name: Some("notes".to_string()),
                scope: Some(SessionScope::Global)
            }
        );
    }

    #[test]
    fn repl_save_session_help_text_covers_the_full_surface() {
        let help = repl_save_session_help();
        for needle in [
            "--workspace",
            "--global",
            "[name]",
            "never deletes the old file",
        ] {
            assert!(help.contains(needle), "save session help missing {needle}");
        }
    }

    #[test]
    #[serial]
    fn repl_save_session_help_names_the_workspace_config_dir_the_process_runs_with() {
        let _override = EnvVarGuard::set(get_env_name("workspace_config_dir"), ".cfg-help");

        let help = repl_save_session_help();

        assert!(
            help.contains("  --workspace   Save under .cfg-help/ in the current workspace\n"),
            "{help}"
        );
    }

    // `-h/--help` wins from ANY
    // position — including when it is preceded by a token that would
    // otherwise route to Usage (unknown `-` flag) or Conflict (both scope
    // flags) — while, absent help, an unknown `-` token still routes to
    // Usage even when a valid scope flag is present, and a repeated
    // identical flag stays idempotent for `--workspace` too.
    #[test]
    fn save_session_help_prescan_beats_usage_and_conflict() {
        for input in [
            "--bogus -h",
            "-h --bogus",
            "notes --bogus --help",
            "--workspace --global notes -h",
            "--help --workspace --global",
            "one -h two",
        ] {
            assert_eq!(
                parse_repl_save_session(Some(input)),
                ReplSaveSessionDispatch::Help,
                "help must win for {input:?}"
            );
        }

        assert_eq!(
            parse_repl_save_session(Some("--workspace --bogus notes")),
            ReplSaveSessionDispatch::Usage
        );
        assert_eq!(
            parse_repl_save_session(Some("-x")),
            ReplSaveSessionDispatch::Usage
        );
        assert_eq!(
            parse_repl_save_session(Some("--workspace notes --workspace")),
            ReplSaveSessionDispatch::Run {
                name: Some("notes".to_string()),
                scope: Some(SessionScope::Workspace)
            }
        );
        // Non-flag tokens join into ONE name even when a flag sits between them.
        assert_eq!(
            parse_repl_save_session(Some("one --global two")),
            ReplSaveSessionDispatch::Run {
                name: Some("one two".to_string()),
                scope: Some(SessionScope::Global)
            }
        );
    }

    #[test]
    fn repl_install_and_uninstall_help_text_cover_the_full_surface() {
        let install = repl_install_help();
        for needle in [
            "--git-host",
            "--filter",
            "--force",
            "#ref",
            "owner/repo",
            ".list bundles",
        ] {
            assert!(install.contains(needle), "install help missing {needle}");
        }
        let uninstall = repl_uninstall_help();
        for needle in ["--yes", ".list bundles", "<bundle-name>"] {
            assert!(
                uninstall.contains(needle),
                "uninstall help missing {needle}"
            );
        }
    }

    #[test]
    fn builtin_command_names_are_sorted_deduped_first_words_without_dots() {
        let names = builtin_command_names();
        assert!(!names.is_empty());
        for name in &names {
            assert!(!name.starts_with('.'), "'{name}' should not keep the dot");
            assert!(!name.contains(' '), "'{name}' should be a single word");
        }
        assert!(
            names.windows(2).all(|w| w[0] < w[1]),
            "names should be sorted and deduplicated: {names:?}"
        );
        assert!(names.contains(&"help"));
        assert!(names.contains(&"macro"));
    }

    #[test]
    fn repl_commands_all_start_with_dot() {
        for cmd in REPL_COMMANDS.iter() {
            assert!(
                cmd.name.starts_with('.'),
                "Command '{}' should start with '.'",
                cmd.name
            );
        }
    }

    #[test]
    fn repl_commands_no_empty_descriptions() {
        for cmd in REPL_COMMANDS.iter() {
            assert!(
                !cmd.description.is_empty(),
                "Command '{}' has empty description",
                cmd.name
            );
        }
    }

    #[test]
    fn repl_commands_help_is_always_available() {
        let help = REPL_COMMANDS.iter().find(|c| c.name == ".help").unwrap();
        assert!(help.is_valid(StateFlags::empty()));
        assert!(help.is_valid(StateFlags::ROLE));
        assert!(help.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn repl_commands_compress_session_describes_keep_last_as_upper_bound() {
        let compress = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".compress session")
            .unwrap();
        assert!(
            compress
                .description
                .contains("upper bound on trailing messages to keep")
        );
    }

    #[test]
    fn repl_commands_exit_is_always_available() {
        let exit = REPL_COMMANDS.iter().find(|c| c.name == ".exit").unwrap();
        assert!(exit.is_valid(StateFlags::empty()));
        assert!(exit.is_valid(StateFlags::all()));
    }

    #[test]
    fn repl_commands_info_role_requires_role() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".info role")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::SESSION_EMPTY));
    }

    #[test]
    fn repl_commands_session_blocked_when_already_in_session() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".session").unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::SESSION));
        assert!(!cmd.is_valid(StateFlags::SESSION_EMPTY));
    }

    #[test]
    fn repl_commands_exit_session_requires_session() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".exit session")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::SESSION));
        assert!(cmd.is_valid(StateFlags::SESSION_EMPTY));
        assert!(!cmd.is_valid(StateFlags::empty()));
    }

    #[test]
    fn repl_commands_exit_agent_requires_agent() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".exit agent")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::AGENT));
        assert!(!cmd.is_valid(StateFlags::empty()));
    }

    #[test]
    fn repl_commands_agent_only_when_bare() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".agent").unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::SESSION));
        assert!(!cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn repl_commands_role_blocked_in_session_or_agent() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".role").unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::SESSION));
        assert!(!cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn command_allowed_follows_the_command_table() {
        assert!(command_allowed(".role", StateFlags::empty()));
        assert!(!command_allowed(".role", StateFlags::SESSION));
        assert!(command_allowed(".rag attach", StateFlags::empty()));
        assert!(!command_allowed(".rag attach", StateFlags::AGENT));
    }

    #[test]
    fn command_allowed_refuses_a_name_the_table_does_not_list() {
        assert!(!command_allowed(".nosuch", StateFlags::empty()));
        assert!(!command_allowed(".rag atta", StateFlags::empty()));
    }

    /// `help_usage` for `.<cmd> help` with nothing named 'help' on disk.
    fn fresh_help_usage(cmd: &str) -> Option<&'static str> {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        help_usage(&repl_ctx(), cmd, Some("help"))
    }

    #[test]
    #[serial]
    fn mcp_help_selects_the_mcp_usage() {
        assert_eq!(fresh_help_usage(".mcp"), Some(MCP_USAGE));
    }

    #[test]
    #[serial]
    fn tool_help_selects_the_tool_usage() {
        assert_eq!(fresh_help_usage(".tool"), Some(TOOL_USAGE));
    }

    #[test]
    #[serial]
    fn skill_help_selects_the_skill_usage() {
        assert_eq!(fresh_help_usage(".skill"), Some(SKILL_USAGE));
    }

    #[test]
    #[serial]
    fn vault_help_selects_the_vault_usage() {
        assert_eq!(fresh_help_usage(".vault"), Some(VAULT_USAGE));
    }

    #[test]
    #[serial]
    fn client_help_selects_the_client_usage() {
        assert_eq!(fresh_help_usage(".client"), Some(CLIENT_USAGE));
    }

    #[test]
    #[serial]
    fn model_help_selects_the_model_usage() {
        assert_eq!(fresh_help_usage(".model"), Some(MODEL_USAGE));
    }

    #[test]
    #[serial]
    fn role_help_selects_the_role_usage() {
        assert_eq!(fresh_help_usage(".role"), Some(ROLE_USAGE));
    }

    #[test]
    #[serial]
    fn rag_help_selects_the_rag_usage() {
        assert_eq!(fresh_help_usage(".rag"), Some(RAG_USAGE));
    }

    #[test]
    #[serial]
    fn session_help_selects_the_session_usage() {
        assert_eq!(fresh_help_usage(".session"), Some(SESSION_USAGE));
    }

    #[test]
    #[serial]
    fn agent_help_selects_the_agent_usage() {
        assert_eq!(fresh_help_usage(".agent"), Some(AGENT_USAGE));
    }

    /// Dispatches `line` with fd 1 captured. The capture holds the
    /// `io::stdout()` lock, so it has to live on the thread that runs the
    /// command; `run_async` cannot host it. Text sent through `println!`
    /// lands in libtest's buffer instead.
    #[cfg(unix)]
    fn repl_command_capturing_stdout(
        ctx: &mut RequestContext,
        line: &str,
    ) -> (Result<bool>, String) {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, || {
                    let (saved, mut reader) = crate::testing::capture_stdout();
                    let result = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(repl_command(ctx, line));
                    drop(saved);
                    (result, crate::testing::read_all(&mut reader))
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn help_through_dispatch_prints_the_usage_and_creates_nothing() {
        let commands = [
            ("mcp", MCP_USAGE),
            ("tool", TOOL_USAGE),
            ("skill", SKILL_USAGE),
            ("vault", VAULT_USAGE),
            ("client", CLIENT_USAGE),
            ("model", MODEL_USAGE),
            ("role", ROLE_USAGE),
            ("rag", RAG_USAGE),
            ("session", SESSION_USAGE),
            ("agent", AGENT_USAGE),
        ];
        for (prefix, mark) in [(CommandPrefix::Dot, '.'), (CommandPrefix::Slash, '/')] {
            for (name, usage) in commands {
                let _guard = crate::testing::TestConfigDirGuard::new("repl");
                let mut ctx = repl_ctx();
                with_app_config(&mut ctx, |config| config.command_prefix = prefix);
                let model_id = ctx.current_model().id();
                let line = format!("{mark}{name} help");

                let (result, out) = repl_command_capturing_stdout(&mut ctx, &line);

                assert!(result.is_ok(), "{line}: {result:?}");
                let rendered = ctx.render_hints(usage);
                assert!(out.contains(rendered.as_ref()), "{line}: {out:?}");
                if mark == '/' {
                    assert!(!out.contains(&format!(".{name}")), "{line}: {out:?}");
                }
                assert!(!paths::has_role("help"), "{line}");
                assert!(!ctx.resolve_session_file("help").0.exists(), "{line}");
                assert!(!ctx.rag_file("help").exists(), "{line}");
                assert!(ctx.role.is_none(), "{line}");
                assert!(ctx.session.is_none(), "{line}");
                assert!(ctx.rag.is_none(), "{line}");
                assert!(ctx.agent.is_none(), "{line}");
                assert_eq!(ctx.current_model().id(), model_id, "{line}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn clear_todo_clears_a_list_holding_only_removed_items() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = repl_ctx();
        with_app_config(&mut ctx, |config| config.auto_continue = true);
        ctx.edit_todos(|t| t.init("Ship feature"));
        ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
        ctx.edit_todos(|t| t.remove(1, "not needed")).unwrap();
        assert!(ctx.todo().list().model_view_is_empty());

        let (result, out) = repl_command_capturing_stdout(&mut ctx, ".clear todo");

        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Todo list cleared."), "{out:?}");
        assert!(ctx.todo().list().is_empty());
    }

    #[test]
    #[serial]
    fn help_usage_ignores_other_arguments_and_commands() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let ctx = repl_ctx();

        assert_eq!(help_usage(&ctx, ".role", None), None);
        assert_eq!(help_usage(&ctx, ".role", Some("help me write")), None);
        assert_eq!(help_usage(&ctx, ".mcp", Some("helper")), None);
        assert_eq!(help_usage(&ctx, ".info", Some("help")), None);
    }

    #[test]
    #[serial]
    fn role_help_uses_a_role_named_help() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let role_path = paths::role_file("help");
        std::fs::create_dir_all(role_path.parent().unwrap()).unwrap();
        std::fs::write(&role_path, "You answer questions about help.").unwrap();
        run_async(async {
            let mut ctx = repl_ctx();
            assert_eq!(help_usage(&ctx, ".role", Some("help")), None);

            repl_command(&mut ctx, ".role help").await.unwrap();

            assert_eq!(ctx.role.as_ref().map(|role| role.name()), Some("help"));
        });
    }

    #[test]
    #[serial]
    fn skill_help_uses_a_skill_named_help() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let skill_path = paths::skill_file("help");
        std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
        std::fs::write(&skill_path, "---\nname: help\ndescription: d\n---\nbody\n").unwrap();

        assert_eq!(help_usage(&repl_ctx(), ".skill", Some("help")), None);
    }

    #[test]
    #[serial]
    fn session_help_uses_a_session_named_help() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let ctx = repl_ctx();
        let (session_path, _) = ctx.resolve_session_file("help");
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(&session_path, "messages: []\n").unwrap();

        assert_eq!(help_usage(&ctx, ".session", Some("help")), None);
    }

    #[test]
    #[serial]
    fn rag_help_uses_a_rag_named_help() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let ctx = repl_ctx();
        let rag_path = ctx.rag_file("help");
        std::fs::create_dir_all(rag_path.parent().unwrap()).unwrap();
        std::fs::write(&rag_path, "").unwrap();

        assert_eq!(help_usage(&ctx, ".rag", Some("help")), None);
    }

    #[test]
    #[serial]
    fn agent_help_uses_an_agent_named_help() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        write_config_agent("help");

        assert_eq!(help_usage(&repl_ctx(), ".agent", Some("help")), None);
    }

    /// The model registry is fixed for the whole test process, so a model
    /// literally named 'help' cannot be planted; this pins that the gate
    /// resolves model ids the way `.model` does.
    #[test]
    fn model_help_defers_to_a_model_the_model_command_resolves() {
        let mut ctx = repl_ctx();
        let id = "test-seeded:chat";
        assert!(has_named_entity(&ctx, ".model", id));
        assert!(!has_named_entity(&ctx, ".model", "help"));

        run_async(repl_command(&mut ctx, &format!(".model {id}"))).unwrap();

        assert_eq!(ctx.current_model().id(), id);
    }

    #[test]
    fn repl_commands_prompt_always_available() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".prompt").unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(cmd.is_valid(StateFlags::SESSION));
        assert!(cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn repl_commands_temp_role_blocked_in_session_or_agent() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".temp-role")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::SESSION));
        assert!(!cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn repl_commands_rag_blocked_in_agent() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".rag").unwrap();
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn repl_commands_starter_requires_agent() {
        let cmd = REPL_COMMANDS.iter().find(|c| c.name == ".starter").unwrap();
        assert!(cmd.is_valid(StateFlags::AGENT));
        assert!(!cmd.is_valid(StateFlags::empty()));
    }

    #[test]
    fn repl_commands_clear_todo_always_available() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".clear todo")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::AGENT));
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(cmd.is_valid(StateFlags::SESSION));
        assert!(cmd.is_valid(StateFlags::ROLE));
    }

    #[test]
    fn repl_commands_edit_role_requires_role_not_session() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".edit role")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::ROLE | StateFlags::SESSION));
    }

    #[test]
    fn repl_commands_exit_rag_requires_rag_not_agent() {
        let cmd = REPL_COMMANDS
            .iter()
            .find(|c| c.name == ".exit rag")
            .unwrap();
        assert!(cmd.is_valid(StateFlags::RAG));
        assert!(!cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::RAG | StateFlags::AGENT));
    }

    #[test]
    fn parse_command_plain_text_returns_none() {
        assert!(parse_command("hello world", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn parse_command_empty_returns_none() {
        assert!(parse_command("", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn parse_command_whitespace_only_returns_none() {
        assert!(parse_command("   ", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn parse_command_dot_only() {
        assert_eq!(
            parse_command(".", CommandPrefix::Dot),
            Some((Cow::Borrowed("."), None))
        );
    }

    /// A command inside the multi-line fence is a command on every
    /// surface: the dispatcher runs it and the UI shows it as one.
    #[test]
    fn a_fenced_command_is_classified_as_a_command() {
        assert_eq!(unfence("::: .info :::"), ".info ");
        assert_eq!(unfence(":::\n.info session\n:::"), ".info session\n");
        assert_eq!(unfence(".info"), ".info");
        assert_eq!(unfence("::: unterminated"), "::: unterminated");
        assert!(is_command("::: .info :::", CommandPrefix::Dot));
        assert!(is_command(".info", CommandPrefix::Dot));
        assert!(is_command("!ls", CommandPrefix::Dot));
        assert!(is_command("::: !ls :::", CommandPrefix::Dot));
        assert!(!is_command("::: plain chat :::", CommandPrefix::Dot));
        assert!(!is_command("::: .info :::", CommandPrefix::Slash));
        assert!(!is_command("ls!", CommandPrefix::Dot));
    }

    #[test]
    fn command_head_unwraps_multiline_fence() {
        let head = |line| command_head(line, CommandPrefix::Dot);
        assert_eq!(
            head("::: .mesh access trust abc :::").as_deref(),
            Some(".mesh")
        );
        assert_eq!(head(":::\n.mesh status\n:::").as_deref(), Some(".mesh"));
    }

    #[test]
    fn command_head_returns_command_token_without_args() {
        let head = |line| command_head(line, CommandPrefix::Dot);
        assert_eq!(head(".model x").as_deref(), Some(".model"));
        assert_eq!(head("  .mesh").as_deref(), Some(".mesh"));
    }

    #[test]
    fn command_head_prose_returns_none() {
        assert_eq!(command_head("hello world", CommandPrefix::Dot), None);
        assert_eq!(command_head("::: echo .mesh :::", CommandPrefix::Dot), None);
    }

    #[test]
    fn try_extract_shell_command_strips_bang() {
        assert_eq!(try_extract_shell_command("!ls"), Some("ls"));
        assert_eq!(try_extract_shell_command("!ls -la"), Some("ls -la"));
    }

    #[test]
    fn try_extract_shell_command_trims_inner_whitespace() {
        assert_eq!(try_extract_shell_command("!   echo hi"), Some("echo hi"));
        assert_eq!(try_extract_shell_command("! ls"), Some("ls"));
    }

    #[test]
    fn try_extract_shell_command_only_bang_yields_empty() {
        assert_eq!(try_extract_shell_command("!"), Some(""));
        assert_eq!(try_extract_shell_command("!   "), Some(""));
    }

    #[test]
    fn try_extract_shell_command_rejects_leading_whitespace() {
        assert!(try_extract_shell_command(" !ls").is_none());
        assert!(try_extract_shell_command("\t!ls").is_none());
    }

    #[test]
    fn try_extract_shell_command_rejects_inline_bang() {
        assert!(try_extract_shell_command("echo !foo").is_none());
        assert!(try_extract_shell_command("hello world").is_none());
    }

    #[test]
    fn try_extract_shell_command_strips_one_leading_bang() {
        assert_eq!(try_extract_shell_command("!!ls"), Some("!ls"));
    }

    #[test]
    fn try_extract_shell_command_preserves_pipes_and_redirects() {
        assert_eq!(
            try_extract_shell_command("!ls -la | grep yaml"),
            Some("ls -la | grep yaml")
        );
        assert_eq!(
            try_extract_shell_command("!cat foo.txt > /tmp/out"),
            Some("cat foo.txt > /tmp/out")
        );
        assert_eq!(
            try_extract_shell_command(r#"!echo "$HOME""#),
            Some(r#"echo "$HOME""#)
        );
    }

    #[test]
    fn split_first_arg_none_input() {
        assert!(split_first_arg(None).is_none());
    }

    #[test]
    fn split_first_arg_single_word() {
        assert_eq!(split_first_arg(Some("role")), Some(("role", None)));
    }

    #[test]
    fn split_first_arg_two_words() {
        assert_eq!(
            split_first_arg(Some("role test-role")),
            Some(("role", Some("test-role")))
        );
    }

    #[test]
    fn split_first_arg_with_extra_spaces() {
        assert_eq!(
            split_first_arg(Some("session  my-session")),
            Some(("session", Some("my-session")))
        );
    }

    #[test]
    fn repl_command_is_valid_pass_always_true() {
        let cmd = ReplCommand::new(".test", "desc", AssertState::pass());
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(cmd.is_valid(StateFlags::all()));
    }

    #[test]
    fn repl_command_is_valid_respects_true() {
        let cmd = ReplCommand::new(".test", "desc", AssertState::True(StateFlags::ROLE));
        assert!(cmd.is_valid(StateFlags::ROLE));
        assert!(!cmd.is_valid(StateFlags::empty()));
    }

    #[test]
    fn repl_command_is_valid_respects_false() {
        let cmd = ReplCommand::new(".test", "desc", AssertState::False(StateFlags::AGENT));
        assert!(cmd.is_valid(StateFlags::empty()));
        assert!(!cmd.is_valid(StateFlags::AGENT));
    }

    #[test]
    fn multiline_regex_captures_content_between_markers() {
        let input = ":::\nhello world\n:::";
        let captures = MULTILINE_RE.captures(input).unwrap().unwrap();
        let content = captures.get(1).unwrap().as_str();
        assert_eq!(content.trim(), "hello world");
    }

    #[test]
    fn multiline_regex_does_not_match_single_marker() {
        let input = ":::\nhello world";
        let result = MULTILINE_RE.captures(input).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn multiline_regex_does_not_match_plain_text() {
        let input = "hello world";
        let result = MULTILINE_RE.captures(input).unwrap();
        assert!(result.is_none());
    }

    fn banner_ctx() -> RequestContext {
        use crate::config::{AppState, WorkingMode};
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    #[test]
    fn pause_banner_text_paused_with_incomplete_todos() {
        let mut ctx = banner_ctx();
        ctx.edit_todos(|t| t.add("write code", None)).unwrap();
        ctx.edit_todos(|t| t.add("run tests", None)).unwrap();
        ctx.edit_todos(|t| t.pause("Which database?"));

        let text = pause_banner_text(&ctx).unwrap();
        assert!(text.contains("Which database?"), "{text}");
        assert!(text.contains("2 incomplete todo(s) preserved"), "{text}");
    }

    #[test]
    fn pause_banner_text_none_when_all_todos_complete() {
        let mut ctx = banner_ctx();
        let id = ctx.edit_todos(|t| t.add("write code", None)).unwrap();
        ctx.edit_todos(|t| t.mark_done(id)).unwrap();
        ctx.edit_todos(|t| t.pause("Which database?"));

        assert_eq!(pause_banner_text(&ctx), None);
    }

    #[test]
    fn pause_banner_text_none_when_unpaused() {
        let mut ctx = banner_ctx();
        ctx.edit_todos(|t| t.add("write code", None)).unwrap();

        assert_eq!(pause_banner_text(&ctx), None);
    }

    #[test]
    fn latch_prompt_interrupt_stays_clear_at_idle_prompt() {
        let abort = create_abort_signal();
        let supervisor = RwLock::new(Supervisor::new(4, 3));

        let cancelled = latch_prompt_interrupt(&abort, &supervisor);

        assert!(!cancelled, "nothing was running, so nothing was cancelled");
        assert!(
            !abort.aborted_ctrlc(),
            "ctrl-c with nothing to cancel must not latch as an interruption"
        );
    }

    #[test]
    fn latch_prompt_interrupt_latches_when_cancelling_active_children() {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        // Keep the runtime alive so the spawned task is never polled and the
        // child counts as running.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let join_handle = rt.spawn(async {
            Ok(AgentResult {
                id: "done".into(),
                agent_name: "test".into(),
                output: "result".into(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        let child_signal = create_abort_signal();
        let mut sup = Supervisor::new(4, 3);
        sup.register(AgentHandle {
            id: "a1".to_string(),
            agent_name: "explore".to_string(),
            depth: 1,
            inbox: Arc::new(Inbox::new()),
            abort_signal: child_signal.clone(),
            join_handle,
            child_supervisor: None,
            session_id: None,
            child_session_root: None,
            succeeded: Default::default(),
            started_at: std::time::Instant::now(),
        })
        .unwrap();
        let supervisor = RwLock::new(sup);
        let abort = create_abort_signal();

        let cancelled = latch_prompt_interrupt(&abort, &supervisor);

        assert!(cancelled, "a live child was cancelled");
        assert!(
            abort.aborted_ctrlc(),
            "cancelling live work is an interruption"
        );
        assert!(
            child_signal.aborted_ctrlc(),
            "the child must still be cancelled"
        );
    }

    /// A REPL ctx holding a named session, with sessions saved under a temp dir for the
    /// guard's lifetime. Callers must be `#[serial]`: the sessions dir is process env.
    fn fork_ctx(tag: &str) -> (RequestContext, TempDir, EnvVarGuard) {
        let sessions_dir = TempDir::new(tag);
        let env = EnvVarGuard::set(get_env_name("sessions_dir"), &sessions_dir.path);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        let mut session = Session::default();
        session.set_name("original".to_string());
        ctx.session = Some(session);
        (ctx, sessions_dir, env)
    }

    #[test]
    #[serial]
    fn fork_command_with_mesh_off_writes_fork_and_switches_to_it() {
        let (mut ctx, sessions_dir, _env) = fork_ctx("repl-fork-mesh-off");
        run_async(async {
            let result = Box::pin(run_repl_command(
                &mut ctx,
                create_abort_signal(),
                ".fork branch",
            ))
            .await;

            result.expect("forking with the mesh off must succeed");
        });

        assert!(sessions_dir.path.join("original.yaml").exists());
        assert!(sessions_dir.path.join("branch.yaml").exists());
        let live = ctx.session.as_ref().unwrap();
        assert_eq!(live.name(), "branch");
        assert!(live.mesh_instance_id().is_some());
    }

    /// The rekey is refused hermetically by giving the ctx's session a lineage id other
    /// than the one the node serves: `MeshRuntime::rekey` bails on that mismatch before it
    /// takes any lock or touches the transport, so no second process or pre-held lock is
    /// needed. The fork's own id is minted inside `prepare_fork`, so holding its lock ahead
    /// of time is not an option.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn fork_command_with_refused_rekey_leaves_context_and_node_on_original() {
        let (mut ctx, sessions_dir, _env) = fork_ctx("repl-fork-refused");
        let original_id = ctx
            .session
            .as_mut()
            .unwrap()
            .ensure_mesh_instance_id()
            .to_string();
        run_async(async {
            let started = started_runtime("repl-fork-refused-node").await;
            let served_id = started.runtime.instance_id().await;
            assert_ne!(served_id, original_id);
            ctx.app.mesh.install(started.runtime.clone()).unwrap();

            let err = Box::pin(run_repl_command(
                &mut ctx,
                create_abort_signal(),
                ".fork branch",
            ))
            .await
            .expect_err("a refused rekey must fail the fork");

            let err = format!("{err:#}");
            assert!(
                err.contains("Could not fork 'original' into 'branch'"),
                "{err}"
            );
            assert!(err.contains("you are still in 'original'"), "{err}");
            assert!(
                err.contains(&format!("serving instance {served_id}")),
                "{err}"
            );
            assert_eq!(started.runtime.instance_id().await, served_id);

            assert!(ctx.app.mesh.stop().await.unwrap());
            started.relay_handle.abort();
        });

        let live = ctx.session.as_ref().unwrap();
        assert_eq!(live.name(), "original");
        assert_eq!(live.mesh_instance_id(), Some(original_id.as_str()));
        assert!(sessions_dir.path.join("original.yaml").exists());
        assert!(
            !sessions_dir.path.join("branch.yaml").exists(),
            "the fork file must be removed when the rekey is refused"
        );
    }

    /// Polls `done` until it holds, failing if it never does.
    async fn wait_until(done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the bridge task must settle promptly");
    }

    /// Only the signal half is testable here: SIGINT is process-global, so
    /// the ctrl-c arm cannot be exercised hermetically.
    #[tokio::test]
    async fn turn_interrupt_bridge_retires_once_signal_latched() {
        let abort = create_abort_signal();
        let guard = spawn_turn_interrupt_bridge(&abort);
        tokio::task::yield_now().await;
        assert!(!guard.is_finished(), "the bridge waits while the turn runs");

        abort.set_ctrlc();

        wait_until(|| guard.is_finished()).await;
    }

    /// The spawned task holds the only other clone of the signal, so the
    /// strong count falling back to one shows the aborted future was dropped.
    #[tokio::test]
    async fn turn_interrupt_bridge_aborts_pending_task_on_drop() {
        let abort = create_abort_signal();
        let guard = spawn_turn_interrupt_bridge(&abort);
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&abort), 2);

        drop(guard);

        wait_until(|| Arc::strong_count(&abort) == 1).await;
        assert!(
            !abort.aborted_ctrlc(),
            "dropping the bridge is not an interrupt"
        );
    }

    /// Registers a child whose task sleeps `for_secs`; returns its abort
    /// signal. With zero seconds the child is already finished on return.
    async fn register_agent(ctx: &mut RequestContext, id: &str, for_secs: u64) -> AbortSignal {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        let abort = create_abort_signal();
        let id_owned = id.to_string();
        let join_handle = tokio::spawn(async move {
            if for_secs > 0 {
                tokio::time::sleep(Duration::from_secs(for_secs)).await;
            }
            Ok(AgentResult {
                id: id_owned,
                agent_name: "explore".to_string(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        if for_secs == 0 {
            while !join_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        }
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(AgentHandle {
                id: id.to_string(),
                agent_name: "explore".to_string(),
                depth: 1,
                inbox: Arc::new(Inbox::new()),
                abort_signal: abort.clone(),
                join_handle,
                child_supervisor: None,
                session_id: None,
                child_session_root: None,
                succeeded: Default::default(),
                started_at: std::time::Instant::now(),
            })
            .unwrap();
        abort
    }

    async fn register_running_agent(ctx: &mut RequestContext, id: &str) -> AbortSignal {
        register_agent(ctx, id, 60).await
    }

    fn register_running_job(ctx: &mut RequestContext, id: &str) {
        use crate::function::jobs::RingBuf;
        use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus};

        let join_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(JobResult {
                output: json!(null),
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(JobHandle {
                id: id.to_string(),
                tool: "execute_command".to_string(),
                started_at: std::time::Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(parking_lot::Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(parking_lot::Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
    }

    /// A session-bearing REPL ctx with a supervisor that allows jobs, so
    /// both task kinds can be registered on it.
    fn interruptible_ctx(marker: &str) -> RequestContext {
        let mut ctx = ctx_with_hooks(&["turn.interrupted", "agent.interrupted"], marker);
        ctx.session = Some(Session::default());
        ctx.supervisor = Some(Arc::new(RwLock::new(
            Supervisor::new(4, 3).with_max_concurrent_jobs(4),
        )));
        ctx
    }

    /// Latches Ctrl-C on the turn's abort signal during the first completion
    /// and answers it with `first`; every later call answers with no text
    /// and no tool results.
    fn ctrl_c_on_first_call_runner(
        first: (&'static str, Vec<ToolResult>),
        seen: SeenInputs,
    ) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
    {
        let mut first = Some(first);
        completion_runner(move |input, _ctx, abort| {
            seen.lock().push(input.clone());
            let reply = match first.take() {
                Some((text, results)) => {
                    abort.set_ctrlc();
                    Ok((text.to_string(), results))
                }
                None => Ok((String::new(), vec![])),
            };
            boxed_completion(async move { reply })
        })
    }

    /// Answers every completion with no text and no tool results, never
    /// touching the abort signal: a turn that finishes normally.
    fn scripted_plain_runner()
    -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
    {
        completion_runner(move |_input, _ctx, _abort| {
            boxed_completion(async move { Ok((String::new(), vec![])) })
        })
    }

    fn hook_count(marker: &str, event: &str) -> usize {
        test_sink::snapshot()
            .iter()
            .filter(|capture| capture.hook_name == format!("{marker}-{event}"))
            .count()
    }

    #[test]
    #[serial]
    fn ctrl_c_during_a_tool_round_ends_the_turn_without_guardrail_phantoms() {
        let _sink = test_sink::install();
        let marker = "soft-ctrlc-tool-round-k4m";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);
            let child_abort = register_running_agent(&mut ctx, "a1").await;
            let round = vec![ToolResult::new(
                ToolCall::new(
                    "agent__collect".into(),
                    json!({"id": "a1"}),
                    Some("id-1".into()),
                ),
                json!({"status": "interrupted", "id": "a1"}),
            )];
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_on_first_call_runner(("", round), Arc::clone(&seen));
            let abort_signal = create_abort_signal();
            let input = Input::from_str(&ctx, "collect a1", None).unwrap();

            ask_with_branch_with_runner(&mut ctx, abort_signal, input, false, None, &mut runner)
                .await
                .unwrap();

            assert_eq!(
                seen.lock().len(),
                1,
                "the tool loop must stop after the interrupted round"
            );
            let exchange = exchange(&ctx);
            let roles: Vec<MessageRole> = exchange.iter().map(|(role, _)| *role).collect();
            assert_eq!(
                roles,
                [MessageRole::User, MessageRole::Tool, MessageRole::Assistant]
            );
            assert_eq!(exchange[0].1, "collect a1");
            assert_eq!(exchange[2].1, TURN_INTERRUPTED_TEXT);
            assert!(
                exchange
                    .iter()
                    .all(|(_, text)| !text.contains("[SYSTEM GUARDRAIL]")),
                "the guardrail must not inject reminders into an interrupted turn"
            );
            assert!(
                !child_abort.aborted_ctrlc(),
                "the child must be left running"
            );
            assert_eq!(
                ctx.supervisor.as_ref().unwrap().read().is_finished("a1"),
                Some(false)
            );
            assert!(
                ctx.last_message
                    .as_ref()
                    .is_some_and(|v| v.continuous && v.output.is_empty()),
                "the marker is bookkeeping, not a reply to continue"
            );
            assert!(
                ctx.has_recoverable_interruption(),
                ".recover stays available after a Ctrl-C"
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
        // Shape pin: the fixture child is a bare sleep task, so no agent
        // loop could have fired agent.interrupted in the first place.
        assert_eq!(hook_count(marker, "agent.interrupted"), 0);
    }

    #[test]
    #[serial]
    fn ctrl_c_during_the_stream_leaves_background_tasks_alive() {
        let _sink = test_sink::install();
        let marker = "soft-ctrlc-stream-p9z";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);
            let child_abort = register_running_agent(&mut ctx, "a1").await;
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_on_first_call_runner(("partial", vec![]), Arc::clone(&seen));
            let abort_signal = create_abort_signal();
            let input = Input::from_str(&ctx, "tell me", None).unwrap();

            ask_with_branch_with_runner(&mut ctx, abort_signal, input, false, None, &mut runner)
                .await
                .unwrap();

            assert_eq!(
                seen.lock().len(),
                1,
                "no guardrail prompt may follow the interrupt"
            );
            assert_eq!(
                exchange(&ctx),
                [
                    (MessageRole::User, "tell me".to_string()),
                    (MessageRole::Assistant, "partial".to_string())
                ]
            );
            assert!(
                !child_abort.aborted_ctrlc(),
                "the child must be left running"
            );
            assert_eq!(
                ctx.supervisor.as_ref().unwrap().read().is_finished("a1"),
                Some(false)
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    /// An agent handle whose task runs until `abort` reads ctrl-c, yielding
    /// between checks so it finishes on the first poll after the cancel.
    fn abort_aware_agent_handle(
        id: &str,
        depth: usize,
        abort: &AbortSignal,
    ) -> crate::supervisor::AgentHandle {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        let signal = abort.clone();
        let id_owned = id.to_string();
        let join_handle = tokio::spawn(async move {
            while !signal.aborted_ctrlc() {
                tokio::task::yield_now().await;
            }
            Ok(AgentResult {
                id: id_owned,
                agent_name: "explore".to_string(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        AgentHandle {
            id: id.to_string(),
            agent_name: "explore".to_string(),
            depth,
            inbox: Arc::new(Inbox::new()),
            abort_signal: abort.clone(),
            join_handle,
            child_supervisor: None,
            session_id: None,
            child_session_root: None,
            succeeded: Default::default(),
            started_at: std::time::Instant::now(),
        }
    }

    /// Registers an agent that runs until it is cancelled; returns its
    /// abort signal.
    fn register_abort_aware_agent(ctx: &mut RequestContext, id: &str) -> AbortSignal {
        let abort = create_abort_signal();
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(abort_aware_agent_handle(id, 1, &abort))
            .unwrap();
        abort
    }

    /// Registers a job that runs until it is cancelled; returns its abort
    /// signal.
    fn register_abort_aware_job(ctx: &mut RequestContext, id: &str) -> AbortSignal {
        use crate::function::jobs::RingBuf;
        use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus};

        let abort = create_abort_signal();
        let signal = abort.clone();
        let join_handle = tokio::spawn(async move {
            while !signal.aborted_ctrlc() {
                tokio::task::yield_now().await;
            }
            Ok(JobResult {
                output: json!(null),
                exit_code: None,
                output_bytes_captured: 0,
            })
        });
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(JobHandle {
                id: id.to_string(),
                tool: "execute_command".to_string(),
                started_at: std::time::Instant::now(),
                join_handle,
                abort_signal: abort.clone(),
                state: Arc::new(parking_lot::Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(parking_lot::Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
        abort
    }

    fn sessionless_interruptible_ctx(marker: &str) -> RequestContext {
        let mut ctx = interruptible_ctx(marker);
        ctx.session = None;
        ctx
    }

    /// Yields until the supervisor reports no active task, failing after a
    /// bounded number of polls rather than a wall-clock budget.
    async fn yield_until_no_active_tasks(ctx: &RequestContext) {
        let supervisor = ctx.supervisor.clone().unwrap();
        for _ in 0..10_000 {
            if !supervisor.read().has_active_tasks() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the cancelled tasks never finished");
    }

    /// Drives one tool round that Ctrl-C interrupts, with an abort-aware
    /// agent `a1` and job `j1` registered on `ctx`; returns their signals.
    async fn interrupt_a_tool_round_over_agent_and_job(
        ctx: &mut RequestContext,
    ) -> (AbortSignal, AbortSignal) {
        let agent_abort = register_abort_aware_agent(ctx, "a1");
        let job_abort = register_abort_aware_job(ctx, "j1");
        let round = vec![ToolResult::new(
            ToolCall::new(
                "agent__collect".into(),
                json!({"id": "a1"}),
                Some("id-1".into()),
            ),
            json!({"status": "interrupted", "id": "a1"}),
        )];
        let seen: SeenInputs = Default::default();
        let mut runner = ctrl_c_on_first_call_runner(("", round), Arc::clone(&seen));
        let input = Input::from_str(ctx, "collect a1", None).unwrap();

        ask_with_branch_with_runner(ctx, create_abort_signal(), input, false, None, &mut runner)
            .await
            .unwrap();

        assert_eq!(
            seen.lock().len(),
            1,
            "the tool loop must stop after the interrupted round"
        );
        assert!(
            ctx.last_message
                .as_ref()
                .is_some_and(|v| v.continuous && v.output.is_empty()),
            "the interrupted round closes with the bookkeeping marker"
        );
        (agent_abort, job_abort)
    }

    #[test]
    #[serial]
    fn sessionless_ctrl_c_in_a_tool_round_cancels_background_tasks_at_once() {
        let _sink = test_sink::install();
        let marker = "sessionless-ctrlc-tool-round-v3n";
        run_async(async {
            let mut ctx = sessionless_interruptible_ctx(marker);

            let (agent_abort, job_abort) =
                interrupt_a_tool_round_over_agent_and_job(&mut ctx).await;

            assert!(agent_abort.aborted_ctrlc(), "the agent must be cancelled");
            assert!(job_abort.aborted_ctrlc(), "the job must be cancelled");
            assert_eq!(
                ctx.supervisor.as_ref().unwrap().read().is_finished("a1"),
                Some(true),
                "the turn waits for the cancelled agent before it returns"
            );
            yield_until_no_active_tasks(&ctx).await;
            let sup = ctx.supervisor.as_ref().unwrap().read();
            assert!(sup.has_agent("a1"), "a finished agent stays collectable");
            assert!(sup.has_job("j1"), "a finished job stays collectable");
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    #[test]
    #[serial]
    fn sessionless_interrupt_in_the_full_screen_ui_leaves_background_tasks_running() {
        let _sink = test_sink::install();
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let marker = "sessionless-tui-interrupt-k4q";
        run_async(async {
            let mut ctx = sessionless_interruptible_ctx(marker);
            turn_notice_sink::drain();

            let (agent_abort, job_abort) =
                interrupt_a_tool_round_over_agent_and_job(&mut ctx).await;

            assert!(!agent_abort.aborted(), "the agent must be left running");
            assert!(!job_abort.aborted(), "the job must be left running");
            let notices = turn_notice_sink::drain();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(
                notices[0].starts_with("Turn interrupted; 2 background task(s) still running"),
                "{notices:?}"
            );
            {
                let sup = ctx.supervisor.as_ref().unwrap().read();
                assert_eq!(sup.is_finished("a1"), Some(false));
                assert!(sup.has_active_tasks());
            }
            agent_abort.set_ctrlc();
            job_abort.set_ctrlc();
            yield_until_no_active_tasks(&ctx).await;
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    #[test]
    #[serial]
    fn session_ctrl_c_in_a_tool_round_leaves_abort_aware_tasks_alive() {
        let _sink = test_sink::install();
        let marker = "session-ctrlc-tool-round-w8d";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);

            let (agent_abort, job_abort) =
                interrupt_a_tool_round_over_agent_and_job(&mut ctx).await;

            assert!(!agent_abort.aborted(), "the agent must be left running");
            assert!(!job_abort.aborted(), "the job must be left running");
            let roles: Vec<MessageRole> = exchange(&ctx).iter().map(|(role, _)| *role).collect();
            assert_eq!(
                roles,
                [MessageRole::User, MessageRole::Tool, MessageRole::Assistant]
            );
            let sup = ctx.supervisor.as_ref().unwrap().read();
            assert_eq!(sup.is_finished("a1"), Some(false));
            assert!(sup.has_active_tasks());
            drop(sup);
            assert_eq!(
                interrupted_turn_notice(&ctx).as_deref(),
                Some(
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j1 (job). Press Ctrl-C again to cancel them, or type to continue."
                )
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    #[test]
    fn sessionless_cancel_counts_the_tasks_it_cancelled() {
        run_async(async {
            let mut ctx = sessionless_interruptible_ctx("sessionless-notice-count");
            let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
            let job_abort = register_abort_aware_job(&mut ctx, "j2");
            // Already finished before the interrupt, so it is not counted.
            register_agent(&mut ctx, "a0", 0).await;
            let abort_signal = create_abort_signal();

            let notice = cancel_sessionless_turn_tasks(&ctx, &abort_signal).await;

            assert_eq!(
                turn_notice_sink::drain(),
                ["Turn interrupted; cancelling 2 background task(s)."]
            );
            assert_eq!(notice, None, "every agent stopped in time");
            assert!(abort_signal.aborted_ctrlc());
            assert!(agent_abort.aborted_ctrlc() && job_abort.aborted_ctrlc());
            yield_until_no_active_tasks(&ctx).await;
        });
    }

    /// An agent that ignores its cancel outlives the wait, so the notice
    /// after it names that agent and the budget it outlived.
    #[tokio::test(start_paused = true)]
    async fn sessionless_cancel_names_the_agents_still_running_when_the_wait_gives_up() {
        use crate::supervisor::{AgentExitStatus, AgentResult};

        let mut ctx = sessionless_interruptible_ctx("sessionless-notice-timeout");
        let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
        let mut stuck = abort_aware_agent_handle("a2", 1, &create_abort_signal());
        stuck.join_handle = tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok(AgentResult {
                id: "a2".to_string(),
                agent_name: "explore".to_string(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(stuck)
            .unwrap();
        let abort_signal = create_abort_signal();
        let start = tokio::time::Instant::now();

        let notice = cancel_sessionless_turn_tasks(&ctx, &abort_signal).await;

        assert!(start.elapsed() >= EXIT_CANCEL_WAIT);
        assert_eq!(
            turn_notice_sink::drain(),
            ["Turn interrupted; cancelling 2 background task(s)."]
        );
        assert_eq!(
            notice.as_deref(),
            Some(
                "1 background agent(s) still running after 5s: a2. Press Ctrl-C again at the idle prompt to cancel them."
            )
        );
        assert!(agent_abort.aborted_ctrlc());
        let sup = ctx.supervisor.as_ref().unwrap().read();
        assert_eq!(sup.is_finished("a1"), Some(true));
        assert_eq!(sup.is_finished("a2"), Some(false));
    }

    #[test]
    fn sessionless_still_running_notice_spells_the_wait_in_seconds() {
        let names = ["a1".to_string(), "a2".to_string()];
        assert_eq!(
            sessionless_still_running_notice(&names, Duration::from_secs(7)),
            "2 background agent(s) still running after 7s: a1, a2. Press Ctrl-C again at the idle prompt to cancel them."
        );
    }

    /// Latches Ctrl-C during the first completion and fails it the way the
    /// client does when a request is aborted mid-stream or before the first
    /// token.
    fn ctrl_c_aborts_the_request_runner(
        seen: SeenInputs,
    ) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
    {
        completion_runner(move |input, _ctx, abort| {
            seen.lock().push(input.clone());
            abort.set_ctrlc();
            boxed_completion(async move { Err(anyhow!("Aborted.")) })
        })
    }

    /// Drives one request that Ctrl-C aborts, with an abort-aware agent `a1`
    /// and job `j1` registered on `ctx`; returns their signals.
    async fn abort_a_request_over_agent_and_job(
        ctx: &mut RequestContext,
    ) -> (AbortSignal, AbortSignal) {
        let agent_abort = register_abort_aware_agent(ctx, "a1");
        let job_abort = register_abort_aware_job(ctx, "j1");
        let seen: SeenInputs = Default::default();
        let mut runner = ctrl_c_aborts_the_request_runner(Arc::clone(&seen));
        let input = Input::from_str(ctx, "tell me", None).unwrap();

        let err = ask_with_branch_with_runner(
            ctx,
            create_abort_signal(),
            input,
            false,
            None,
            &mut runner,
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "Aborted.");
        assert_eq!(seen.lock().len(), 1, "an aborted request is not retried");
        (agent_abort, job_abort)
    }

    #[test]
    #[serial]
    fn sessionless_ctrl_c_that_aborts_the_request_cancels_background_tasks() {
        let _sink = test_sink::install();
        let marker = "sessionless-ctrlc-request-k7p";
        run_async(async {
            let mut ctx = sessionless_interruptible_ctx(marker);

            let (agent_abort, job_abort) = abort_a_request_over_agent_and_job(&mut ctx).await;

            assert!(agent_abort.aborted_ctrlc(), "the agent must be cancelled");
            assert!(job_abort.aborted_ctrlc(), "the job must be cancelled");
            assert_eq!(
                ctx.supervisor.as_ref().unwrap().read().is_finished("a1"),
                Some(true),
                "the turn waits for the cancelled agent before it returns"
            );
            yield_until_no_active_tasks(&ctx).await;
            assert_eq!(
                turn_notice_sink::drain(),
                ["Turn interrupted; cancelling 2 background task(s)."]
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    #[test]
    #[serial]
    fn session_ctrl_c_that_aborts_the_request_leaves_background_tasks_alive() {
        let _sink = test_sink::install();
        let marker = "session-ctrlc-request-b2x";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);

            let (agent_abort, job_abort) = abort_a_request_over_agent_and_job(&mut ctx).await;

            assert!(!agent_abort.aborted(), "the agent must be left running");
            assert!(!job_abort.aborted(), "the job must be left running");
            assert!(ctx.supervisor.as_ref().unwrap().read().has_active_tasks());
            assert_eq!(
                turn_notice_sink::drain(),
                [
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j1 (job). Press Ctrl-C again to cancel them, or type to continue."
                ]
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    /// The graph's route call goes through the quiet transport, so a Ctrl-C
    /// there ends the turn as an error before the chat branch runs; it still
    /// prints the two-stage notice and checkpoints nothing.
    #[test]
    #[serial]
    fn session_ctrl_c_that_aborts_the_route_call_prints_the_two_stage_notice() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let name = unique("repl_route_abort");
        write_graph_agent(&name, SESSION_BLOCK);
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            ctx.supervisor = Some(Arc::new(RwLock::new(
                Supervisor::new(4, 3).with_max_concurrent_jobs(4),
            )));
            let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
            let job_abort = register_abort_aware_job(&mut ctx, "j1");
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_aborts_the_request_runner(Arc::clone(&seen));

            let err = turn(&mut ctx, "what happened?", None, &mut runner)
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains("Aborted."), "{err:#}");
            assert_eq!(route_calls(&seen.lock()), 1);
            assert_eq!(seen.lock().len(), 1, "the chat branch never ran");
            assert!(!agent_abort.aborted(), "the agent must be left running");
            assert!(!job_abort.aborted(), "the job must be left running");
            assert_eq!(
                turn_notice_sink::drain(),
                [
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j1 (job). Press Ctrl-C again to cancel them, or type to continue."
                ]
            );
            assert!(
                ctx.session.as_ref().unwrap().messages().is_empty(),
                "the aborted route call checkpoints nothing"
            );
        });
    }

    #[test]
    fn sessionless_cancel_is_silent_with_nothing_running() {
        let ctx = banner_ctx();
        let abort_signal = create_abort_signal();
        assert_eq!(
            run_async(cancel_sessionless_turn_tasks(&ctx, &abort_signal)),
            None
        );

        run_async(async {
            let mut ctx = sessionless_interruptible_ctx("sessionless-notice-none");
            register_agent(&mut ctx, "a1", 0).await;
            let abort_signal = create_abort_signal();

            assert_eq!(
                cancel_sessionless_turn_tasks(&ctx, &abort_signal).await,
                None
            );
            assert!(
                !abort_signal.aborted_ctrlc(),
                "nothing was running, so nothing latches"
            );
            assert!(turn_notice_sink::drain().is_empty());
        });
    }

    /// Live work one supervisor level down has no top-level id to count, so
    /// the notice names it as background work, the way the two-stage notice
    /// does.
    #[test]
    fn sessionless_cancel_names_grandchild_only_activity_as_background_work() {
        use crate::supervisor::{AgentExitStatus, AgentResult};

        run_async(async {
            let ctx = sessionless_interruptible_ctx("sessionless-notice-grandchild");
            let grandchild_abort = create_abort_signal();
            let mut child_sup = Supervisor::new(4, 3);
            child_sup
                .register(abort_aware_agent_handle("g1", 2, &grandchild_abort))
                .unwrap();
            let mut parent = abort_aware_agent_handle("a1", 1, &create_abort_signal());
            parent.join_handle = tokio::spawn(async {
                Ok(AgentResult {
                    id: "a1".to_string(),
                    agent_name: "explore".to_string(),
                    output: String::new(),
                    exit_status: AgentExitStatus::Completed,
                    session_id: None,
                })
            });
            while !parent.join_handle.is_finished() {
                tokio::task::yield_now().await;
            }
            parent.child_supervisor = Some(Arc::new(RwLock::new(child_sup)));
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(parent)
                .unwrap();
            let abort_signal = create_abort_signal();

            let notice = cancel_sessionless_turn_tasks(&ctx, &abort_signal).await;

            assert_eq!(
                turn_notice_sink::drain(),
                ["Turn interrupted; cancelling the background work."]
            );
            assert_eq!(notice, None, "the top-level agent had already stopped");
            assert!(grandchild_abort.aborted_ctrlc());
            yield_until_no_active_tasks(&ctx).await;
        });
    }

    /// A step that latches Ctrl-C and then fails, the way the RAG lookup's
    /// abortable search fails on a press.
    async fn ctrl_c_fails_the_step(abort_signal: AbortSignal) -> Result<()> {
        abort_signal.set_ctrlc();
        Err(anyhow!("Aborted."))
    }

    #[test]
    fn sessionless_ctrl_c_that_fails_the_rag_lookup_cancels_background_tasks() {
        run_async(async {
            let mut ctx = sessionless_interruptible_ctx("sessionless-rag-abort");
            let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
            let job_abort = register_abort_aware_job(&mut ctx, "j1");
            let abort_signal = create_abort_signal();

            let err = interruptible_step(
                &ctx,
                &abort_signal,
                ctrl_c_fails_the_step(abort_signal.clone()),
            )
            .await
            .unwrap_err();

            assert_eq!(err.to_string(), "Aborted.");
            assert!(agent_abort.aborted_ctrlc(), "the agent must be cancelled");
            assert!(job_abort.aborted_ctrlc(), "the job must be cancelled");
            assert_eq!(
                turn_notice_sink::drain(),
                ["Turn interrupted; cancelling 2 background task(s)."]
            );
            yield_until_no_active_tasks(&ctx).await;
        });
    }

    #[test]
    fn session_ctrl_c_that_fails_the_rag_lookup_prints_the_two_stage_notice() {
        run_async(async {
            let mut ctx = interruptible_ctx("session-rag-abort");
            let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
            let job_abort = register_abort_aware_job(&mut ctx, "j1");
            let abort_signal = create_abort_signal();

            let err = interruptible_step(
                &ctx,
                &abort_signal,
                ctrl_c_fails_the_step(abort_signal.clone()),
            )
            .await
            .unwrap_err();

            assert_eq!(err.to_string(), "Aborted.");
            assert!(!agent_abort.aborted(), "the agent must be left running");
            assert!(!job_abort.aborted(), "the job must be left running");
            assert_eq!(
                turn_notice_sink::drain(),
                [
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j1 (job). Press Ctrl-C again to cancel them, or type to continue."
                ]
            );
        });
    }

    /// A step that fails without a press, or succeeds after one, is not an
    /// interrupt of the turn and prints nothing.
    #[test]
    fn interruptible_step_is_silent_unless_ctrl_c_failed_it() {
        run_async(async {
            let mut ctx = interruptible_ctx("rag-step-silent");
            let agent_abort = register_abort_aware_agent(&mut ctx, "a1");
            let abort_signal = create_abort_signal();

            let failed: Result<()> = Err(anyhow!("search failed"));
            let err = interruptible_step(&ctx, &abort_signal, async { failed })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "search failed");

            let latched = abort_signal.clone();
            let ok = interruptible_step(&ctx, &abort_signal, async move {
                latched.set_ctrlc();
                Ok(7)
            })
            .await
            .unwrap();
            assert_eq!(ok, 7);

            assert!(turn_notice_sink::drain().is_empty());
            assert!(!agent_abort.aborted(), "nothing was cancelled");
        });
    }

    /// Every way a Ctrl-C ends the turn (the interrupted arm, an aborted
    /// request, an aborted graph turn, an aborted RAG lookup) prints through
    /// the one notice helper that branches on the session, so the sessionless
    /// notices reach the same notice channel as the two-stage one, and the
    /// idle-prompt second press keeps its hint.
    #[test]
    fn every_interrupt_path_prints_through_one_notice_channel() {
        let source = include_str!("../turn/driver.rs").replace("\r\n", "\n");
        let production = &source[..source.find("\n#[cfg(test)]\n").unwrap()];
        let notice = "emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);";
        let arm = format!(
            "            if interrupted {{\n                {notice}\n            }} else {{\n"
        );
        assert_eq!(production.matches(&arm).count(), 1);
        let rag = "                let embeddings = input.use_embeddings(abort_signal.clone());\n                interruptible_step(ctx, &abort_signal, embeddings).await?;\n";
        assert_eq!(production.matches(rag).count(), 1);
        assert_eq!(production.matches(".use_embeddings(").count(), 1);
        let step = &production[production.find("async fn interruptible_step<").unwrap()..];
        let step = &step[..step.find("\n}\n").unwrap()];
        assert!(
            step.contains("emit_turn_notice(ctx, turn_interrupt_notice(ctx, abort_signal).await);"),
            "{step}"
        );
        let graph = format!(
            "                    Err(err) => {{\n                        if abort_signal.aborted_ctrlc() {{\n                            {notice}\n                        }}\n                        return Err(err);\n                    }}\n                }};\n                match turn {{\n"
        );
        assert_eq!(production.matches(&graph).count(), 1);
        let aborted = format!(
            "                        if abort_signal.aborted_ctrlc() {{\n                            {notice}\n                        }}\n                        ctx.on_chat_completion_error(app.as_ref(), &input);\n                        return Err(err);\n"
        );
        assert_eq!(production.matches(&aborted).count(), 1);
        assert_eq!(production.matches(notice).count(), 3);
        assert_eq!(production.matches("emit_turn_notice(").count(), 6);
        let helper = &production[production.find("async fn turn_interrupt_notice(").unwrap()..];
        let helper = &helper[..helper.find("\n}\n").unwrap()];
        assert!(
            helper.contains(
                "    if ctx.session.is_none() && !crate::tui::active() {\n        cancel_sessionless_turn_tasks(ctx, abort_signal).await\n    } else {\n        interrupted_turn_notice(ctx)\n    }"
            ),
            "{helper}"
        );
        assert_eq!(
            production
                .matches("cancel_sessionless_turn_tasks(ctx,")
                .count(),
            1
        );
        let printer = &production[production.find("fn emit_turn_notice(").unwrap()..];
        let printer = &printer[..printer.find("\n}\n").unwrap()];
        assert!(printer.contains("emit_notice("), "{printer}");
        assert!(printer.contains("NoticeKind::Interrupted"), "{printer}");
        assert_eq!(
            CANCELLED_TASKS_HINT,
            "Cancelled the background task(s) left running by the interrupted turn."
        );
    }

    /// The welcome banner names both stages of Ctrl-C in the spelling the
    /// interrupt notices use, so the hint and the notices read as one rule.
    #[test]
    fn welcome_interrupt_hint_names_both_ctrl_c_stages() {
        assert!(WELCOME_INTERRUPT_HINT.is_ascii());
        let mut lines = WELCOME_INTERRUPT_HINT.lines();
        let first = lines.next().unwrap();
        let second = lines.next().unwrap();
        assert!(lines.next().is_none(), "exactly two lines");
        for line in [first, second] {
            assert!(line.len() <= 83, "{} columns: {line}", line.len());
        }
        assert!(first.contains("Ctrl-C") && first.contains("interrupt the turn"));
        assert!(first.contains("another prompt"));
        assert!(second.contains("again at the idle prompt") && second.contains("cancel"));
        assert!(second.contains("background work"));
        assert!(second.starts_with("In a session, "));
    }

    #[test]
    fn interrupted_turn_notice_is_silent_without_unfinished_tasks() {
        let ctx = banner_ctx();
        assert_eq!(interrupted_turn_notice(&ctx), None);

        run_async(async {
            let mut ctx = interruptible_ctx("notice-none");
            register_agent(&mut ctx, "a1", 0).await;
            assert_eq!(
                ctx.supervisor.as_ref().unwrap().read().is_finished("a1"),
                Some(true)
            );
            assert_eq!(
                interrupted_turn_notice(&ctx),
                None,
                "a finished task is not running"
            );
        });
    }

    #[test]
    fn interrupted_turn_notice_lists_running_agents_and_jobs() {
        run_async(async {
            let mut ctx = interruptible_ctx("notice-list");
            // Registered out of id order so the sorted listing is a claim.
            register_running_job(&mut ctx, "j2");
            register_running_agent(&mut ctx, "a1").await;

            assert_eq!(
                interrupted_turn_notice(&ctx).as_deref(),
                Some(
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j2 (job). Press Ctrl-C again to cancel them, or type to continue."
                )
            );
        });
    }

    /// Live work one supervisor level down has no top-level id to list, but
    /// `latch_prompt_interrupt` would cancel it on the next Ctrl-C, so the
    /// notice must still say so.
    #[test]
    fn interrupted_turn_notice_names_grandchild_only_activity() {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        run_async(async {
            let ctx = interruptible_ctx("notice-grandchild");
            let grandchild = tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(AgentResult {
                    id: "g1".to_string(),
                    agent_name: "worker".to_string(),
                    output: String::new(),
                    exit_status: AgentExitStatus::Completed,
                    session_id: None,
                })
            });
            let mut child_sup = Supervisor::new(4, 3);
            child_sup
                .register(AgentHandle {
                    id: "g1".to_string(),
                    agent_name: "worker".to_string(),
                    depth: 2,
                    inbox: Arc::new(Inbox::new()),
                    abort_signal: create_abort_signal(),
                    join_handle: grandchild,
                    child_supervisor: None,
                    session_id: None,
                    child_session_root: None,
                    succeeded: Default::default(),
                    started_at: std::time::Instant::now(),
                })
                .unwrap();
            // The parent's own task is already finished, so the only live
            // work sits in its child supervisor.
            let parent_task = tokio::spawn(async {
                Ok(AgentResult {
                    id: "a1".to_string(),
                    agent_name: "explore".to_string(),
                    output: String::new(),
                    exit_status: AgentExitStatus::Completed,
                    session_id: None,
                })
            });
            while !parent_task.is_finished() {
                tokio::task::yield_now().await;
            }
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(AgentHandle {
                    id: "a1".to_string(),
                    agent_name: "explore".to_string(),
                    depth: 1,
                    inbox: Arc::new(Inbox::new()),
                    abort_signal: create_abort_signal(),
                    join_handle: parent_task,
                    child_supervisor: Some(Arc::new(RwLock::new(child_sup))),
                    session_id: None,
                    child_session_root: None,
                    succeeded: Default::default(),
                    started_at: std::time::Instant::now(),
                })
                .unwrap();
            assert_eq!(
                pending_tasks(&ctx).iter().filter(|t| !t.finished).count(),
                0
            );

            assert_eq!(
                interrupted_turn_notice(&ctx).as_deref(),
                Some(
                    "Turn interrupted; background work is still running. Press Ctrl-C again to cancel it, or type to continue."
                )
            );
        });
    }

    /// The guardrail's force-terminate arm must stay as dark as its inject
    /// arm on an interrupted turn: with the reminder budget already spent,
    /// a turn that ran the guardrail would `cancel_recursive` the very
    /// tasks the user chose to leave running and reset the counter.
    #[test]
    #[serial]
    fn usage_probe_ctrl_c_in_a_tool_round_skips_the_guardrail_force_terminate_arm() {
        use crate::function::agents::PENDING_TASKS_GUARDRAIL_MAX;

        let _sink = test_sink::install();
        let marker = "soft-ctrlc-force-terminate-q2w";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);
            let child_abort = register_running_agent(&mut ctx, "a1").await;
            register_running_job(&mut ctx, "j1");
            ctx.pending_tasks_guardrail_count = PENDING_TASKS_GUARDRAIL_MAX;
            let round = vec![ToolResult::new(
                ToolCall::new(
                    "agent__collect".into(),
                    json!({"id": "a1"}),
                    Some("id-1".into()),
                ),
                json!({"status": "interrupted", "id": "a1"}),
            )];
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_on_first_call_runner(("", round), Arc::clone(&seen));
            let input = Input::from_str(&ctx, "collect a1", None).unwrap();

            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(seen.lock().len(), 1);
            assert!(
                !child_abort.aborted(),
                "the force-terminate arm must not cancel the child"
            );
            let sup = ctx.supervisor.as_ref().unwrap().read();
            assert_eq!(sup.is_finished("a1"), Some(false));
            assert!(sup.has_job("j1"), "the job handle must stay registered");
            assert!(
                sup.list_tasks().iter().all(|(_, _, finished)| !finished),
                "both tasks must still be running"
            );
            drop(sup);
            assert_eq!(
                ctx.pending_tasks_guardrail_count, PENDING_TASKS_GUARDRAIL_MAX,
                "the guardrail did not run, so its counter is untouched"
            );
            assert_eq!(
                interrupted_turn_notice(&ctx).as_deref(),
                Some(
                    "Turn interrupted; 2 background task(s) still running: a1 (agent), j1 (job). Press Ctrl-C again to cancel them, or type to continue."
                )
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
        assert_eq!(hook_count(marker, "agent.interrupted"), 0);
    }

    /// An interrupted tool round is committed to the autosaving session file
    /// in exactly one write, every tool_use id keeps its tool_result, and the
    /// closing marker is the deliberate-interrupt text: the persisted session
    /// never reads as an error checkpoint, so a resumed copy does not offer
    /// `.recover`, and the live ctx offers it no more than any completed
    /// turn already does (`record_chat_completion` marks every finished
    /// exchange continuous).
    #[test]
    #[serial]
    fn usage_probe_ctrl_c_in_a_tool_round_flushes_once_and_keeps_recover_dark() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let _sink = test_sink::install();
        let marker = "soft-ctrlc-flush-h7t";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);
            register_running_agent(&mut ctx, "a1").await;
            let path = ctx.session_file_for("soft-ctrlc", SessionScope::Workspace);
            let session = ctx.session.as_mut().unwrap();
            session.save("soft-ctrlc", &path, false).unwrap();
            session.set_save_session(Some(true));
            let writes_before = Session::save_temp_seq();
            let round = vec![
                ToolResult::new(
                    ToolCall::new(
                        "agent__collect".into(),
                        json!({"id": "a1"}),
                        Some("id-1".into()),
                    ),
                    json!({"status": "interrupted", "id": "a1"}),
                ),
                ToolResult::new(
                    ToolCall::new("fs_ls".into(), json!({"path": "."}), Some("id-2".into())),
                    json!("src"),
                ),
            ];
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_on_first_call_runner(("", round), Arc::clone(&seen));
            let input = Input::from_str(&ctx, "collect a1", None).unwrap();

            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(seen.lock().len(), 1);
            assert_eq!(
                Session::save_temp_seq() - writes_before,
                1,
                "the interrupted turn lands on disk in one write"
            );
            assert!(!ctx.session.as_ref().unwrap().dirty());
            let mut plain = interruptible_ctx("soft-ctrlc-flush-plain");
            let mut plain_runner = scripted_plain_runner();
            let plain_input = Input::from_str(&plain, "collect a1", None).unwrap();
            ask_with_branch_with_runner(
                &mut plain,
                create_abort_signal(),
                plain_input,
                false,
                None,
                &mut plain_runner,
            )
            .await
            .unwrap();
            assert_eq!(
                ctx.has_recoverable_interruption(),
                plain.has_recoverable_interruption(),
                "a Ctrl-C turn offers .recover exactly as much as a completed turn"
            );

            let on_disk: Session =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let exchange: Vec<&Message> = on_disk
                .messages()
                .iter()
                .skip_while(|m| m.role.is_system())
                .collect();
            assert_eq!(exchange.len(), 3, "User + Tool + Assistant(marker)");
            assert_eq!(exchange[0].role, MessageRole::User);
            let MessageContent::ToolCalls(rounds) = &exchange[1].content else {
                panic!("the second message must carry the tool rounds");
            };
            let mut ids: Vec<Option<&str>> = rounds
                .tool_results
                .iter()
                .map(|result| result.call.id.as_deref())
                .collect();
            ids.sort();
            assert_eq!(
                ids,
                [Some("id-1"), Some("id-2")],
                "every tool_use id keeps its tool_result"
            );
            assert_eq!(exchange[2].role, MessageRole::Assistant);
            assert_eq!(exchange[2].content.to_text(), TURN_INTERRUPTED_TEXT);
            assert!(
                !on_disk.has_interrupted_error_checkpoint(),
                "the persisted marker must not read as an error checkpoint"
            );
            assert!(
                !ctx.session
                    .as_ref()
                    .unwrap()
                    .has_interrupted_error_checkpoint(),
                "the live session must not read as an error checkpoint either"
            );
            let mut resumed = repl_ctx();
            resumed.session = Some(on_disk);
            assert!(
                !resumed.has_recoverable_interruption(),
                ".recover must stay dark on a session resumed after a Ctrl-C"
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
    }

    /// A stream interrupt with no partial text still closes the turn with an
    /// empty Assistant text, leaves a running job alone, lists it in the
    /// notice in id order regardless of registration order, and does not
    /// light `.recover`.
    #[test]
    #[serial]
    fn usage_probe_ctrl_c_during_an_empty_stream_keeps_a_job_alive_and_recover_dark() {
        let _sink = test_sink::install();
        let marker = "soft-ctrlc-empty-stream-m3v";
        run_async(async {
            let mut ctx = interruptible_ctx(marker);
            register_running_job(&mut ctx, "j9");
            let agent_abort = register_running_agent(&mut ctx, "a5").await;
            let seen: SeenInputs = Default::default();
            let mut runner = ctrl_c_on_first_call_runner(("", vec![]), Arc::clone(&seen));
            let input = Input::from_str(&ctx, "tell me", None).unwrap();

            ask_with_branch_with_runner(
                &mut ctx,
                create_abort_signal(),
                input,
                false,
                None,
                &mut runner,
            )
            .await
            .unwrap();

            assert_eq!(seen.lock().len(), 1);
            assert_eq!(
                exchange(&ctx),
                [
                    (MessageRole::User, "tell me".to_string()),
                    (MessageRole::Assistant, String::new())
                ]
            );
            assert!(
                !ctx.session
                    .as_ref()
                    .unwrap()
                    .has_interrupted_error_checkpoint(),
                "a stream interrupt must not write the error-checkpoint marker"
            );
            assert!(!agent_abort.aborted());
            let sup = ctx.supervisor.as_ref().unwrap().read();
            assert!(sup.has_job("j9"));
            assert!(
                sup.list_tasks().iter().all(|(_, _, finished)| !finished),
                "both tasks must still be running"
            );
            drop(sup);
            assert_eq!(
                interrupted_turn_notice(&ctx).as_deref(),
                Some(
                    "Turn interrupted; 2 background task(s) still running: a5 (agent), j9 (job). Press Ctrl-C again to cancel them, or type to continue."
                ),
                "ids are listed sorted, not in registration order"
            );
        });
        assert_eq!(hook_count(marker, "turn.interrupted"), 1);
        assert_eq!(hook_count(marker, "agent.interrupted"), 0);
    }

    /// A supervisor holding one agent that runs until its abort signal is
    /// set; the signal is returned so a test can tell whether a cancel
    /// reached it.
    fn supervisor_with_cancellable_agent() -> (Arc<RwLock<Supervisor>>, AbortSignal) {
        use crate::supervisor::mailbox::Inbox;
        use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};

        let child_signal = create_abort_signal();
        let signal = child_signal.clone();
        let join_handle = tokio::spawn(async move {
            crate::utils::wait_abort_signal(&signal).await;
            Ok(AgentResult {
                id: "a1".into(),
                agent_name: "explore".into(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        let mut sup = Supervisor::new(4, 3);
        sup.register(AgentHandle {
            id: "a1".to_string(),
            agent_name: "explore".to_string(),
            depth: 1,
            inbox: Arc::new(Inbox::new()),
            abort_signal: child_signal.clone(),
            join_handle,
            child_supervisor: None,
            session_id: None,
            child_session_root: None,
            succeeded: Default::default(),
            started_at: std::time::Instant::now(),
        })
        .unwrap();
        (Arc::new(RwLock::new(sup)), child_signal)
    }

    #[test]
    #[serial]
    fn exit_session_with_nothing_attached_leaves_background_work_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            assert!(ctx.child_session_root.is_none());
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".exit session").await.unwrap();

            assert!(
                !child_signal.aborted_ctrlc(),
                "with no session to settle the exit cancels nothing"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
        });
    }

    #[test]
    #[serial]
    fn exit_session_with_a_session_attached_cancels_background_work() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            let mut session = Session::default();
            session.set_save_session(Some(false));
            ctx.session = Some(session);
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".exit session").await.unwrap();

            assert!(ctx.session.is_none());
            assert!(
                child_signal.aborted_ctrlc(),
                "the attached session's exit cancels"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(true));
        });
    }

    #[test]
    #[serial]
    fn exit_session_with_only_a_process_root_cancels_background_work_and_drops_the_root() {
        use crate::config::child_sessions::{ChildSessionRoot, RootFile};
        use crate::utils::process::ProcessStamp;

        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
            root.ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
                .unwrap();
            ctx.child_session_root = Some(Arc::new(root.clone()));
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".exit session").await.unwrap();

            assert!(
                child_signal.aborted_ctrlc(),
                "a sessionless process root still has children to settle"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(true));
            assert!(!root.dir().exists());
            assert!(ctx.child_session_root.is_none());
        });
    }

    #[test]
    #[serial]
    fn exit_agent_with_a_session_attached_cancels_background_work() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            let mut session = Session::default();
            session.set_save_session(Some(false));
            ctx.session = Some(session);
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".exit agent").await.unwrap();

            assert!(ctx.session.is_none());
            assert!(
                child_signal.aborted_ctrlc(),
                "leaving the agent settles the session, so it cancels first"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(true));
        });
    }

    #[test]
    #[serial]
    fn exit_agent_with_nothing_attached_leaves_background_work_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            assert!(ctx.child_session_root.is_none());
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".exit agent").await.unwrap();

            assert!(!child_signal.aborted_ctrlc());
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
        });
    }

    #[test]
    #[serial]
    fn empty_session_with_a_session_attached_cancels_background_work() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            let mut session = Session::default();
            session.set_save_session(Some(false));
            ctx.session = Some(session);
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".empty session").await.unwrap();

            assert!(
                ctx.session
                    .as_ref()
                    .is_some_and(|session| session.messages().is_empty()),
                "the session stays attached, emptied"
            );
            assert!(
                child_signal.aborted_ctrlc(),
                "children would write under the directory the empty removes"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(true));
        });
    }

    #[test]
    #[serial]
    fn empty_session_with_nothing_attached_leaves_background_work_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            assert!(ctx.child_session_root.is_none());
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            let err = repl_command(&mut ctx, ".empty session").await.unwrap_err();

            assert_eq!(err.to_string(), "No session");
            assert!(!child_signal.aborted_ctrlc());
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
        });
    }

    #[test]
    #[serial]
    fn empty_session_with_only_a_process_root_leaves_background_work_alone() {
        use crate::config::child_sessions::{ChildSessionRoot, RootFile};
        use crate::utils::process::ProcessStamp;

        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
            root.ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
                .unwrap();
            ctx.child_session_root = Some(Arc::new(root.clone()));
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            let err = repl_command(&mut ctx, ".empty session").await.unwrap_err();

            assert_eq!(err.to_string(), "No session");
            assert!(
                !child_signal.aborted_ctrlc(),
                "an empty that bails removes nothing, so it cancels nothing"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
            assert!(root.dir().exists());
        });
    }

    #[test]
    #[serial]
    fn session_attach_with_a_process_root_cancels_background_work_and_settles_the_root() {
        use crate::config::child_sessions::{ChildSessionRoot, RootFile};
        use crate::utils::process::ProcessStamp;

        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
            root.ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
                .unwrap();
            ctx.child_session_root = Some(Arc::new(root.clone()));
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".session attach-test")
                .await
                .unwrap();

            assert!(
                child_signal.aborted_ctrlc(),
                "the attach settles the process root the children run under"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(true));
            assert!(!root.dir().exists());
            assert!(ctx.child_session_root.is_none());
            assert!(ctx.session.is_some());
        });
    }

    #[test]
    #[serial]
    fn session_attach_with_no_root_leaves_background_work_alone() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            assert!(ctx.session.is_none());
            assert!(ctx.child_session_root.is_none());
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".session attach-test-2")
                .await
                .unwrap();

            assert!(
                !child_signal.aborted_ctrlc(),
                "with no root to settle the attach cancels nothing"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
            assert!(ctx.session.is_some());
        });
    }

    #[test]
    #[serial]
    fn session_attach_while_attached_with_a_uid_root_leaves_background_work_alone() {
        use crate::config::child_sessions::ChildSessionRoot;

        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            let mut session = Session::default();
            session.set_save_session(Some(false));
            ctx.session = Some(session);
            let root = ChildSessionRoot::Uid(uuid::Uuid::new_v4());
            ctx.child_session_root = Some(Arc::new(root));
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            let err = repl_command(&mut ctx, ".session attach-test-3")
                .await
                .unwrap_err();

            assert!(err.to_string().starts_with("Already in a session"), "{err}");
            assert!(
                !child_signal.aborted_ctrlc(),
                "a refused attach settles nothing, so it cancels nothing"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
            assert!(ctx.session.is_some());
            assert!(ctx.child_session_root.is_some());
        });
    }

    /// `.fork` is not an exit: the session stays attached and its children
    /// keep running, so nothing is cancelled and nothing waits on them. The
    /// cached process root an attached session never has is still settled
    /// as a defensive mirror of the attach, without a drain.
    #[test]
    #[serial]
    fn usage_probe_fork_leaves_background_work_alone_while_settling_a_process_root() {
        use crate::config::child_sessions::{ChildSessionRoot, RootFile};
        use crate::utils::process::ProcessStamp;

        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = repl_ctx();
            let app = ctx.app.config.clone();
            let mut session = Session::new_from_ctx(&ctx, &app, "fork-src").unwrap();
            session.set_save_session(Some(true));
            ctx.session = Some(session);
            let path = ctx.session_file_for("fork-src", SessionScope::Global);
            let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
            root.ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
                .unwrap();
            ctx.child_session_root = Some(Arc::new(root.clone()));
            let (supervisor, child_signal) = supervisor_with_cancellable_agent();
            ctx.supervisor = Some(Arc::clone(&supervisor));

            repl_command(&mut ctx, ".fork fork-dst").await.unwrap();

            assert!(
                !child_signal.aborted_ctrlc(),
                "a fork keeps the session and its children; nothing is cancelled"
            );
            assert_eq!(supervisor.read().is_finished("a1"), Some(false));
            assert_eq!(ctx.session.as_ref().map(Session::name), Some("fork-dst"));
            assert!(
                ctx.session_file_for("fork-dst", SessionScope::Global)
                    .is_file()
            );
            assert!(
                path.is_file(),
                "the source session's file is saved and stays"
            );
            assert!(
                !root.dir().exists(),
                "the inherited process root is settled"
            );
            assert!(ctx.child_session_root.is_none());

            child_signal.set_ctrlc();
        });
    }

    /// Every session exit runs behind a live editor loop, so the ordering
    /// is pinned by source scrape: the cancel-and-wait must precede the
    /// exit, or the empty, that settles the session's child directory.
    #[test]
    fn session_exits_cancel_and_wait_before_settling_the_session() {
        let source = include_str!("mod.rs").replace("\r\n", "\n");
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()];
        let call = "cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await";
        assert_eq!(EXIT_CANCEL_WAIT, Duration::from_secs(5));
        assert!(production.contains("const EXIT_CANCEL_WAIT: Duration = Duration::from_secs(5);"));
        // The sessionless interrupt's wait lives with the turn loop.
        assert_eq!(production.matches(&format!("{call};")).count(), 5);
        let driver = include_str!("../turn/driver.rs").replace("\r\n", "\n");
        let driver = &driver[..driver.find("\n#[cfg(test)]\n").unwrap()];
        assert_eq!(driver.matches(&format!("{call};")).count(), 1);

        let finished = production.find("top_level_agent_finished(").unwrap();
        let before_finished = &production[..finished];
        let wait_at = before_finished.rfind(call).unwrap();
        let exit_at = before_finished.rfind("exit_session()").unwrap();
        assert!(wait_at < exit_at, "the REPL exit waits before it exits");
        assert!(
            !before_finished[wait_at..].contains(" fn "),
            "the wait and the exit sit in the same fn"
        );
        let signal_only = format!("cancel_background_tasks{}", "();");
        assert!(
            !production.contains(&signal_only),
            "the signal-only cancel has no place at an exit seam"
        );

        let either_guard = "if ctx.session.is_some() || ctx.child_session_root.is_some() {";
        let session_guard = "if ctx.session.is_some() {";
        let guarded_wait_before = |arm: &str, guard: &str, settles: &str| {
            let arm_guard = arm.find(guard).unwrap();
            let arm_wait = arm_guard + arm[arm_guard..].find(&format!("{call};")).unwrap();
            assert_eq!(
                arm[arm_guard + guard.len()..arm_wait].trim(),
                "ctx.",
                "the guard wraps the wait"
            );
            assert!(arm_wait < arm.find(settles).unwrap(), "{arm}");
        };

        let exit_match = production.find("\".exit\" => match args {").unwrap();
        let arm_start = exit_match
            + production[exit_match..]
                .find("Some(\"session\") => {")
                .unwrap();
        let arm_len = production[arm_start..].find("Some(\"rag\") =>").unwrap();
        let arm = &production[arm_start..arm_start + arm_len];
        guarded_wait_before(arm, either_guard, "exit_agent_session()");
        guarded_wait_before(arm, either_guard, "exit_session()");

        let agent_start = exit_match
            + production[exit_match..]
                .find("Some(\"agent\") => {")
                .unwrap();
        let agent_len = production[agent_start..]
            .find("Some(_) => unknown_command")
            .unwrap();
        guarded_wait_before(
            &production[agent_start..agent_start + agent_len],
            either_guard,
            "exit_agent(",
        );

        let empty_start = production.find("\".empty\" => match args {").unwrap();
        let empty_len = production[empty_start..].find("_ =>").unwrap();
        guarded_wait_before(
            &production[empty_start..empty_start + empty_len],
            session_guard,
            "empty_session()",
        );

        let session_start = production.find("\".session\" => {").unwrap();
        let session_len = production[session_start..].find("\".install\" =>").unwrap();
        guarded_wait_before(
            &production[session_start..session_start + session_len],
            "if ctx.session.is_none() && ctx.child_session_root.is_some() {",
            "use_session(",
        );
    }

    struct ImageDir(std::path::PathBuf);

    impl ImageDir {
        fn new() -> Self {
            Self::new_in(&env::temp_dir())
        }

        fn new_in(parent: &Path) -> Self {
            let dir = parent.join(unique("coyote-repl-images"));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn png(&self, name: &str) -> String {
            self.png_of_width(name, 2)
        }

        /// Images of different widths encode differently, so a test can
        /// tell which one landed where.
        fn png_of_width(&self, name: &str, width: u32) -> String {
            let path = self.0.join(name);
            let mut bytes = io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(width, 2)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            std::fs::write(&path, bytes.into_inner()).unwrap();
            path.to_str().unwrap().to_string()
        }

        fn file(&self, name: &str, contents: &str) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path.to_str().unwrap().to_string()
        }

        /// Noise does not compress, so this PNG stays a little over 4 MB of
        /// base64, under the per-image limit.
        fn noisy_png(&self, name: &str) -> String {
            let path = self.0.join(name);
            let mut state: u32 = 0x9E37_79B9;
            let pixels = image::RgbImage::from_fn(1100, 1000, |_, _| {
                let mut channel = || {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                };
                image::Rgb([channel(), channel(), channel()])
            });
            pixels
                .save_with_format(&path, image::ImageFormat::Png)
                .unwrap();
            path.to_str().unwrap().to_string()
        }
    }

    impl Drop for ImageDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Moves the process into `dir` until dropped. The cwd is
    /// process-global, so tests using it must be `#[serial]`.
    struct CurrentDirGuard(std::path::PathBuf);

    impl CurrentDirGuard {
        fn enter(dir: &Path) -> Self {
            let previous = env::current_dir().unwrap();
            env::set_current_dir(dir).unwrap();
            Self(previous)
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            let _ = env::set_current_dir(&self.0);
        }
    }

    fn model_with_vision(supports_vision: bool) -> Model {
        let mut data = ModelData::new(if supports_vision { "eyes" } else { "blind" });
        data.supports_vision = supports_vision;
        Model::from_config("openai", &[data]).remove(0)
    }

    fn image_ctx(supports_vision: bool) -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            dry_run: true,
            clients: vec![ClientConfig::default()],
            memory: Some(false),
            workspace_instructions: Some(false),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        ctx.model = model_with_vision(supports_vision);
        ctx
    }

    fn image_session_ctx(supports_vision: bool) -> RequestContext {
        let mut ctx = image_ctx(supports_vision);
        let mut session = Session::default();
        session.set_model(model_with_vision(supports_vision));
        ctx.session = Some(session);
        ctx
    }

    fn session_message_count(ctx: &RequestContext) -> usize {
        ctx.session.as_ref().unwrap().messages().len()
    }

    async fn repl_line(
        ctx: &mut RequestContext,
        line: &str,
        prefix: CommandPrefix,
    ) -> Result<bool> {
        Box::pin(run_repl_command_with_prefix(
            ctx,
            create_abort_signal(),
            line,
            prefix,
        ))
        .await
    }

    fn sent_input(ctx: &RequestContext) -> &Input {
        &ctx.last_message.as_ref().expect("a message was sent").input
    }

    /// The sent message's parts: text as is, each image as `image:<file name>`.
    fn sent_parts(ctx: &RequestContext) -> Vec<String> {
        let input = sent_input(ctx);
        let data_urls = input.data_urls();
        match input.message_content() {
            MessageContent::Array(parts) => parts
                .into_iter()
                .map(|part| match part {
                    crate::client::MessageContentPart::Text { text } => text,
                    crate::client::MessageContentPart::ImageUrl { image_url } => {
                        let path = &data_urls[&crate::utils::sha256(&image_url.url)];
                        format!("image:{}", image_file_names(std::slice::from_ref(path)))
                    }
                })
                .collect(),
            MessageContent::Text(text) => vec![text],
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[test]
    fn route_image_line_queues_a_line_of_only_images_on_any_model() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let ctx = image_ctx(false);

        assert_eq!(
            route_image_line(&ctx, &shot),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_attaches_the_same_image_twice() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &format!("{shot} {shot}")),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot.clone(), shot],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_recognizes_quoted_paths() {
        let dir = ImageDir::new();
        let shot = dir.png("My Shot.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &format!("\"{shot}\"")),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_recognizes_percent_encoded_file_urls() {
        let dir = ImageDir::new();
        let shot = dir.png("My Shot.png");
        let url_path = shot.replace('\\', "/").replace(' ', "%20");
        let url = if url_path.starts_with('/') {
            format!("file://{url_path}")
        } else {
            format!("file:///{url_path}")
        };
        let ctx = image_ctx(true);

        let Some(PlainLineRoute::QueueImages { paths, .. }) = route_image_line(&ctx, &url) else {
            panic!("{url} was not queued");
        };
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("My Shot.png"), "{paths:?}");
    }

    #[test]
    #[cfg(not(windows))]
    fn route_image_line_recognizes_backslash_escaped_spaces() {
        let dir = ImageDir::new();
        let shot = dir.png("My Shot.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &shot.replace(' ', "\\ ")),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_attaches_images_after_an_apostrophe() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let ctx = image_ctx(true);

        for line in [format!("what's in {shot}"), format!("don't crop {shot}")] {
            assert_eq!(
                route_image_line(&ctx, &line),
                Some(PlainLineRoute::Send {
                    text: format!("{line} {IMAGE_SLOT}"),
                    images: vec![shot.clone()],
                    notice: Some("Attached 1 image(s): shot.png".into()),
                })
            );
        }
    }

    #[test]
    fn route_image_line_joins_a_raw_path_with_unescaped_spaces() {
        let dir = ImageDir::new();
        let nebula = dir.png("JWST Carina Nebula - lower res.png");
        let ctx = image_ctx(true);

        let line = format!("what is in {nebula} please");
        assert_eq!(
            route_image_line(&ctx, &line),
            Some(PlainLineRoute::Send {
                text: format!("what is in {nebula} {IMAGE_SLOT} please"),
                images: vec![nebula.clone()],
                notice: Some("Attached 1 image(s): JWST Carina Nebula - lower res.png".into()),
            })
        );
        assert!(starts_with_image_path(&nebula));
    }

    #[test]
    fn route_image_line_queues_two_raw_paths_with_spaces() {
        let dir = ImageDir::new();
        let first = dir.png("My First Shot.png");
        let second = dir.png("My Second Shot.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &format!("{first} {second}")),
            Some(PlainLineRoute::QueueImages {
                paths: vec![first, second],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_prefers_the_longest_raw_path() {
        let dir = ImageDir::new();
        dir.png("shot.png");
        let longer = dir.png("shot.png 2.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &longer),
            Some(PlainLineRoute::QueueImages {
                paths: vec![longer],
                ignored: 0
            })
        );
    }

    #[test]
    fn route_image_line_leaves_prose_without_image_names_alone() {
        let ctx = image_ctx(true);

        let line = "please look at the nebula picture in my wallpapers folder";
        assert_eq!(route_image_line(&ctx, line), None);
        assert!(!starts_with_image_path(line));
    }

    #[test]
    fn route_image_line_treats_a_misnamed_file_as_text() {
        let dir = ImageDir::new();
        let fake = dir.file("fake.png", "not really a png");
        let ctx = image_ctx(true);

        assert_eq!(route_image_line(&ctx, &fake), None);
        assert!(!starts_with_image_path(&fake));
    }

    fn token_texts(line: &str) -> Vec<String> {
        image_detection_tokens(line)
            .into_iter()
            .map(|token| token.text)
            .collect()
    }

    #[test]
    fn image_detection_tokens_only_quote_at_token_start() {
        assert_eq!(
            token_texts("what's 'a b.png' \"c d.png\" `e.png`"),
            vec!["what's", "a b.png", "c d.png", "e.png"]
        );
        assert_eq!(token_texts("  "), Vec::<String>::new());
        assert_eq!(token_texts("'unclosed x"), vec!["unclosed x"]);
    }

    #[test]
    fn image_detection_tokens_record_the_bytes_they_came_from() {
        let line = "say 'a b.png' n\u{202F}x";
        let spans: Vec<&str> = image_detection_tokens(line)
            .into_iter()
            .map(|token| &line[token.span])
            .collect();

        assert_eq!(spans, vec!["say", "'a b.png'", "n\u{202F}x"]);
    }

    #[test]
    #[cfg(not(windows))]
    fn image_detection_tokens_honour_escaped_spaces() {
        let line = r"/a/My\ Shot.png -- hi";
        assert_eq!(token_texts(line), vec!["/a/My Shot.png", "--", "hi"]);
        assert_eq!(
            image_detection_tokens(line)[0].span,
            0..r"/a/My\ Shot.png".len()
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn route_image_line_accepts_shell_escaped_punctuation() {
        let dir = ImageDir::new();
        let ctx = image_ctx(true);
        for (name, escaped) in [
            ("My Shot (2).png", r"My\ Shot\ \(2\).png"),
            ("Bob's.png", r"Bob\'s.png"),
        ] {
            let shot = dir.png(name);
            let line = shot.replace(name, escaped);

            assert_eq!(
                route_image_line(&ctx, &line),
                Some(PlainLineRoute::QueueImages {
                    paths: vec![shot],
                    ignored: 0
                }),
                "{line}"
            );
        }
    }

    #[test]
    fn queueing_on_a_non_vision_model_says_the_model_cannot_take_images() {
        let ctx = image_ctx(false);
        let hint = ctx.render_hints(".clear images");

        assert_eq!(
            queued_images_message(&ctx, &["/tmp/shot.png".into()], 0),
            format!(
                "Attached 1 image(s): shot.png. Type your message, or {hint}. The current model does not accept images; switch models before sending, or use {hint}."
            )
        );
    }

    #[test]
    fn queueing_on_a_vision_model_omits_the_model_warning() {
        let ctx = image_ctx(true);
        let hint = ctx.render_hints(".clear images");

        assert_eq!(
            queued_images_message(&ctx, &["/tmp/shot.png".into()], 2),
            format!(
                "Attached 1 image(s): shot.png; 2 more ignored (at most {MAX_IMAGES_PER_LINE} per line). Type your message, or {hint}."
            )
        );
    }

    #[test]
    fn route_image_line_keeps_a_narrow_no_break_space_inside_the_path() {
        let dir = ImageDir::new();
        let shot = dir.png("Shot\u{202F}AM.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &shot),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot],
                ignored: 0
            })
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn route_image_line_accepts_escaped_spaces_beside_a_narrow_no_break_space() {
        let dir = ImageDir::new();
        let shot = dir.png("Screenshot 2025-01-01 at 10.00.00\u{202F}AM.png");
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &shot.replace(' ', "\\ ")),
            Some(PlainLineRoute::QueueImages {
                paths: vec![shot],
                ignored: 0
            })
        );
    }

    #[test]
    fn resolve_image_token_expands_the_home_directory() {
        let home = dirs::home_dir().expect("a home directory");
        let dir = ImageDir::new_in(&home);
        let shot = dir.png("shot.png");
        let relative = Path::new(&shot).strip_prefix(&home).unwrap();
        let token = format!("~/{}", relative.to_str().unwrap().replace('\\', "/"));

        let resolved = resolve_image_token(&token, Path::new("/elsewhere")).unwrap();

        assert_eq!(Path::new(&resolved), Path::new(&shot));
    }

    #[test]
    fn route_image_line_refuses_pending_images_on_a_non_vision_model() {
        let dir = ImageDir::new();
        let mut ctx = image_ctx(false);
        ctx.pending_images = vec![dir.png("queued.png")];

        assert_eq!(
            route_image_line(&ctx, "describe it"),
            Some(PlainLineRoute::Refuse(vision_unsupported_message(
                ctx.current_model()
            )))
        );
    }

    #[test]
    fn route_image_line_refuses_a_mixed_line_with_pending_images_on_a_non_vision_model() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let mut ctx = image_ctx(false);
        ctx.pending_images = vec![dir.png("queued.png")];
        let queued = ctx.pending_images.clone();

        let route = route_image_line(&ctx, &format!("what is in {shot}"));

        assert!(
            matches!(route, Some(PlainLineRoute::Refuse(_))),
            "{route:?}"
        );
        assert_eq!(ctx.pending_images, queued);
    }

    #[test]
    fn route_image_line_attaches_detected_images_after_pending_ones_on_a_vision_model() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let queued = dir.png("queued.png");
        let mut ctx = image_ctx(true);
        ctx.pending_images = vec![queued.clone()];
        let line = format!("what is in {shot}");

        assert_eq!(
            route_image_line(&ctx, &line),
            Some(PlainLineRoute::Send {
                text: format!("{IMAGE_SLOT} what is in {shot} {IMAGE_SLOT}"),
                images: vec![queued, shot],
                notice: Some("Attached 1 image(s): shot.png".into()),
            })
        );
    }

    #[test]
    fn route_image_line_sends_text_only_for_a_mixed_line_on_a_non_vision_model() {
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let ctx = image_ctx(false);
        let line = format!("what is in {shot}");

        assert_eq!(
            route_image_line(&ctx, &line),
            Some(PlainLineRoute::Send {
                text: line.clone(),
                images: vec![],
                notice: Some(
                    "Images not attached: the model 'openai:blind' does not accept images.".into()
                ),
            })
        );
    }

    #[test]
    fn route_image_line_sends_pending_images_with_a_plain_line() {
        let dir = ImageDir::new();
        let queued = dir.png("queued.png");
        let mut ctx = image_ctx(true);
        ctx.pending_images = vec![queued.clone()];

        assert_eq!(
            route_image_line(&ctx, "describe it"),
            Some(PlainLineRoute::Send {
                text: format!("{IMAGE_SLOT} describe it"),
                images: vec![queued],
                notice: None,
            })
        );
    }

    #[test]
    fn route_image_line_leaves_ordinary_text_alone() {
        let dir = ImageDir::new();
        let missing = dir.0.join("missing.png");
        let notes = dir.file("notes.txt", "hello");
        let ctx = image_ctx(true);

        assert_eq!(route_image_line(&ctx, "hello there"), None);
        assert_eq!(
            route_image_line(&ctx, &format!("look at {}", missing.display())),
            None
        );
        assert_eq!(route_image_line(&ctx, &notes), None);
    }

    #[test]
    fn route_image_line_caps_detected_images_per_line() {
        let dir = ImageDir::new();
        let shots: Vec<String> = (0..=MAX_IMAGES_PER_LINE)
            .map(|i| dir.png(&format!("shot{i}.png")))
            .collect();
        let ctx = image_ctx(true);

        assert_eq!(
            route_image_line(&ctx, &shots.join(" ")),
            Some(PlainLineRoute::QueueImages {
                paths: shots[..MAX_IMAGES_PER_LINE].to_vec(),
                ignored: 1
            })
        );

        let Some(PlainLineRoute::Send { images, notice, .. }) =
            route_image_line(&ctx, &format!("compare {}", shots.join(" ")))
        else {
            panic!("expected a send route");
        };
        assert_eq!(images, shots[..MAX_IMAGES_PER_LINE].to_vec());
        assert!(
            notice
                .unwrap()
                .contains("1 more image path(s) left as text"),
            "the extra path is announced"
        );
    }

    #[test]
    #[serial]
    fn an_images_only_line_over_the_cap_is_queued_not_sent() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shots: Vec<String> = (0..=MAX_IMAGES_PER_LINE)
            .map(|i| dir.png(&format!("shot{i}.png")))
            .collect();
        run_async(async {
            let mut ctx = image_ctx(true);

            repl_line(&mut ctx, &shots.join(" "), CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(ctx.pending_images, shots[..MAX_IMAGES_PER_LINE].to_vec());
            assert!(ctx.last_message.is_none());
        });
    }

    #[test]
    fn commands_and_shell_lines_are_not_image_paths() {
        for line in [".help", "/help", "!ls", "hello"] {
            assert!(!starts_with_image_path(line), "{line}");
        }
        assert!(parse_command("/help", CommandPrefix::Slash).is_some());
        assert_eq!(try_extract_shell_command("!ls"), Some("ls"));
    }

    #[test]
    #[serial]
    fn pasted_image_path_is_queued_under_every_command_prefix() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            for prefix in [
                CommandPrefix::Dot,
                CommandPrefix::Slash,
                CommandPrefix::Both,
            ] {
                let mut ctx = image_ctx(true);

                repl_line(&mut ctx, &shot, prefix).await.unwrap();

                assert_eq!(ctx.pending_images, vec![shot.clone()], "{prefix:?}");
                assert!(ctx.last_message.is_none(), "{prefix:?}");
                let app = ctx.app.config.clone();
                let vars = ctx.generate_prompt_context(&app);
                assert_eq!(vars.get("images").map(String::as_str), Some("1"));
            }
        });
    }

    #[test]
    #[serial]
    fn raw_pasted_path_with_spaces_is_queued_under_every_command_prefix() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let nebula = dir.png("JWST Carina Nebula - lower res.png");
        run_async(async {
            for prefix in [
                CommandPrefix::Dot,
                CommandPrefix::Slash,
                CommandPrefix::Both,
            ] {
                let mut ctx = image_ctx(true);

                repl_line(&mut ctx, &nebula, prefix).await.unwrap();

                assert_eq!(ctx.pending_images, vec![nebula.clone()], "{prefix:?}");
                assert!(ctx.last_message.is_none(), "{prefix:?}");
            }
        });
    }

    #[test]
    #[serial]
    fn raw_path_with_spaces_inside_a_question_is_sent_as_an_image() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let nebula = dir.png("JWST Carina Nebula - lower res.png");
        run_async(async {
            let mut ctx = image_ctx(true);

            repl_line(
                &mut ctx,
                &format!("what is in {nebula} please"),
                CommandPrefix::Slash,
            )
            .await
            .unwrap();

            assert_eq!(sent_input(&ctx).medias().len(), 1);
            assert!(ctx.pending_images.is_empty());
        });
    }

    #[test]
    #[serial]
    fn relative_dot_image_path_is_queued_under_the_dot_prefix() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let cwd = env::current_dir().unwrap();
        let dir = ImageDir::new_in(&cwd);
        let shot = dir.png("x.png");
        let relative = format!("./{}/x.png", dir.0.file_name().unwrap().to_str().unwrap());
        run_async(async {
            let mut ctx = image_ctx(true);

            repl_line(&mut ctx, &relative, CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(ctx.pending_images.len(), 1);
            assert_eq!(
                std::fs::canonicalize(&ctx.pending_images[0]).unwrap(),
                std::fs::canonicalize(&shot).unwrap()
            );
        });
    }

    #[test]
    #[serial]
    fn next_plain_line_carries_the_queued_image_and_empties_the_queue() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            let mut ctx = image_ctx(true);
            repl_line(&mut ctx, &shot, CommandPrefix::Dot)
                .await
                .unwrap();

            repl_line(&mut ctx, "describe it", CommandPrefix::Dot)
                .await
                .unwrap();

            let input = sent_input(&ctx);
            assert_eq!(input.text(), format!("{IMAGE_SLOT} describe it"));
            assert_eq!(input.medias().len(), 1);
            assert!(input.medias()[0].starts_with("data:image/png"));
            assert!(ctx.pending_images.is_empty());
        });
    }

    #[test]
    #[serial]
    fn an_image_queued_twice_is_sent_twice() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            let mut ctx = image_ctx(true);
            repl_line(&mut ctx, &format!("{shot} {shot}"), CommandPrefix::Dot)
                .await
                .unwrap();

            repl_line(&mut ctx, "describe it", CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(sent_input(&ctx).medias().len(), 2);
        });
    }

    #[test]
    #[serial]
    fn mixed_line_on_a_vision_model_sends_the_text_with_the_image() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let line = format!("what is in {shot}");
        run_async(async {
            let mut ctx = image_ctx(true);

            repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap();

            let input = sent_input(&ctx);
            assert_eq!(input.text(), format!("{line} {IMAGE_SLOT}"));
            assert_eq!(input.medias().len(), 1);
            assert!(input.medias()[0].starts_with("data:image/png"));
        });
    }

    #[test]
    #[serial]
    fn a_line_with_an_image_resumes_a_paused_auto_continue_before_its_turn_runs() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let line = format!("what is in {shot}");
        run_async(async {
            let mut ctx = image_ctx(true);
            let continuation = exhaust_and_pause_continues(&mut ctx);

            repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(ctx.todo().paused(), None);
            assert_eq!(ctx.todo().continues(), 0);
            assert_eq!(sent_input(&ctx).text(), continuation);
        });
    }

    #[test]
    #[serial]
    fn mixed_line_on_a_non_vision_model_sends_text_only() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let line = format!("what is in {shot}");
        run_async(async {
            let mut ctx = image_ctx(false);

            repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap();

            let input = sent_input(&ctx);
            assert_eq!(input.text(), line);
            assert!(input.medias().is_empty());
        });
    }

    /// Sends `line` on a vision model with `pasted` recorded as the draft's
    /// pasted images and returns the sent message's parts.
    fn send_with_pasted(pasted: &[String], line: &str) -> Vec<String> {
        run_async(async {
            let mut ctx = image_ctx(true);
            ctx.pasted_images = pasted.to_vec();

            repl_line(&mut ctx, line, CommandPrefix::Dot).await.unwrap();

            assert!(ctx.pasted_images.is_empty());
            sent_parts(&ctx)
        })
    }

    #[test]
    #[serial]
    fn pasted_images_are_sent_where_their_placeholders_stand() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let pasted = vec![dir.png_of_width("a.png", 2), dir.png_of_width("b.png", 3)];

        assert_eq!(
            send_with_pasted(
                &pasted,
                "Something here [Image #1] Something else [Image #2]"
            ),
            vec![
                "Something here",
                "image:a.png",
                "Something else",
                "image:b.png"
            ]
        );
    }

    #[test]
    #[serial]
    fn a_deleted_placeholder_drops_its_image() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let pasted = vec![dir.png_of_width("a.png", 2), dir.png_of_width("b.png", 3)];

        assert_eq!(
            send_with_pasted(&pasted, "only [Image #2] here"),
            vec!["only", "image:b.png", "here"]
        );
    }

    fn editor_with(text: &str, cursor: usize) -> Reedline {
        let mut editor = Reedline::create();
        editor.run_edit_commands(&[
            EditCommand::InsertString(text.into()),
            EditCommand::Move(reedline::MotionTarget::Position(cursor)),
        ]);
        editor
    }

    #[test]
    fn deleting_a_placeholder_removes_it_in_one_edit() {
        let mut editor = editor_with("see [Image #1] now", 14);
        delete_placeholder(&mut editor, PlaceholderDelete::Back, 1);
        assert_eq!(editor.current_buffer_contents(), "see  now");
        assert_eq!(editor.current_insertion_point(), 4);

        let mut editor = editor_with("see [Image #1] now", 4);
        delete_placeholder(&mut editor, PlaceholderDelete::Forward, 1);
        assert_eq!(editor.current_buffer_contents(), "see  now");
        assert_eq!(editor.current_insertion_point(), 4);
    }

    #[test]
    fn deleting_with_a_selection_deletes_the_selection() {
        let mut editor = editor_with("see [Image #1] now", 18);
        editor.run_edit_commands(&[EditCommand::MoveToPosition {
            position: 14,
            select: true,
        }]);
        assert!(editor.current_selection().is_some());
        delete_placeholder(&mut editor, PlaceholderDelete::Back, 1);
        assert_eq!(editor.current_buffer_contents(), "see [Image #1]");
    }

    #[test]
    fn deleting_with_no_placeholder_at_the_cursor_is_a_plain_keystroke() {
        let mut editor = editor_with("see [Image #1] now", 13);
        delete_placeholder(&mut editor, PlaceholderDelete::Back, 1);
        assert_eq!(editor.current_buffer_contents(), "see [Image #] now");

        let mut editor = editor_with("see [Image #1] now", 14);
        delete_placeholder(&mut editor, PlaceholderDelete::Forward, 1);
        assert_eq!(editor.current_buffer_contents(), "see [Image #1]now");

        let mut editor = editor_with("see [Image #1] now", 14);
        delete_placeholder(&mut editor, PlaceholderDelete::Back, 0);
        assert_eq!(editor.current_buffer_contents(), "see [Image #1 now");
    }

    #[test]
    #[serial]
    fn deleting_a_placeholder_keeps_later_placeholders_on_their_images() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let files = vec![dir.png_of_width("a.png", 2), dir.png_of_width("b.png", 3)];
        let mut ctx = image_ctx(true);
        let PasteOutcome::InsertText(placeholders) = handle_clipboard_paste(
            &mut ctx,
            ClipboardContent::ImageFiles(files.iter().map(Into::into).collect()),
        ) else {
            panic!("expected placeholders");
        };
        let mut editor = editor_with(&format!("{placeholders} please"), 10);

        delete_placeholder(
            &mut editor,
            PlaceholderDelete::Back,
            ctx.pasted_images.len(),
        );

        let line = editor.current_buffer_contents().to_string();
        assert_eq!(line, " [Image #2] please");
        assert_eq!(ctx.pasted_images, files);
        run_async(async {
            repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap();
            assert_eq!(sent_parts(&ctx), vec!["image:b.png", "please"]);
        });
    }

    #[test]
    #[serial]
    fn a_macro_step_does_not_reuse_the_lines_pasted_images() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let macro_file = crate::config::paths::macro_file("look");
        std::fs::create_dir_all(macro_file.parent().unwrap()).unwrap();
        std::fs::write(
            &macro_file,
            "isolated: false\nsteps:\n  - \"describe [Image #1]\"\n",
        )
        .unwrap();

        assert_eq!(
            send_with_pasted(&[dir.png("a.png")], ".macro look"),
            vec!["describe [Image #1]"]
        );
    }

    #[test]
    #[serial]
    fn an_unknown_placeholder_is_sent_as_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let pasted = vec![dir.png("a.png")];

        assert_eq!(
            send_with_pasted(&[], "what is [Image #7]"),
            vec!["what is [Image #7]"]
        );
        assert_eq!(
            send_with_pasted(&pasted, "[Image #7] then [Image #1]"),
            vec!["[Image #7] then", "image:a.png"]
        );
    }

    #[test]
    #[serial]
    fn a_line_of_only_placeholders_sends_the_images() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let pasted = vec![dir.png("a.png")];

        assert_eq!(send_with_pasted(&pasted, "[Image #1]"), vec!["image:a.png"]);
    }

    #[test]
    #[serial]
    fn a_dragged_image_follows_its_path() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");

        assert_eq!(
            send_with_pasted(&[], &format!("what is in {shot} please")),
            vec![
                format!("what is in {shot}"),
                "image:shot.png".into(),
                "please".into()
            ]
        );
    }

    #[test]
    #[serial]
    fn queued_images_lead_the_message() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let queued = dir.png_of_width("queued.png", 2);
        let pasted = dir.png_of_width("pasted.png", 3);
        let dragged = dir.png_of_width("dragged.png", 4);
        run_async(async {
            let mut ctx = image_ctx(true);
            ctx.pending_images = vec![queued];

            repl_line(&mut ctx, "what is this?", CommandPrefix::Dot)
                .await
                .unwrap();
            assert_eq!(sent_parts(&ctx), vec!["image:queued.png", "what is this?"]);

            ctx.pending_images = vec![dir.png_of_width("queued.png", 2)];
            ctx.pasted_images = vec![pasted];
            repl_line(
                &mut ctx,
                &format!("[Image #1] beside {dragged} and"),
                CommandPrefix::Dot,
            )
            .await
            .unwrap();
            assert_eq!(
                sent_parts(&ctx),
                vec![
                    "image:queued.png".to_string(),
                    "image:pasted.png".into(),
                    format!("beside {dragged}"),
                    "image:dragged.png".into(),
                    "and".into(),
                ]
            );
        });
    }

    #[test]
    #[serial]
    fn file_command_images_still_follow_the_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("a.png");
        run_async(async {
            let mut ctx = image_ctx(true);

            repl_line(&mut ctx, &format!(".file {shot} -- hi"), CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(sent_parts(&ctx), vec!["hi", "image:a.png"]);
        });
    }

    #[test]
    #[serial]
    fn every_submitted_line_clears_the_pasted_images() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("a.png");
        run_async(async {
            let mut ctx = image_ctx(true);
            ctx.pasted_images = vec![shot.clone()];
            repl_line(&mut ctx, ".clear images", CommandPrefix::Dot)
                .await
                .unwrap();
            assert!(ctx.pasted_images.is_empty());

            ctx.pasted_images = vec![shot.clone()];
            repl_line(&mut ctx, "no placeholder here", CommandPrefix::Dot)
                .await
                .unwrap();
            assert!(ctx.pasted_images.is_empty());
            assert!(sent_input(&ctx).medias().is_empty());

            let mut ctx = image_ctx(false);
            ctx.pasted_images = vec![shot.clone()];
            let err = repl_line(&mut ctx, "see [Image #1]", CommandPrefix::Dot)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("does not accept images"), "{err}");
            assert!(
                err.to_string().ends_with(
                    " Pasted images were discarded; paste them again after fixing this."
                ),
                "{err}"
            );
            assert!(ctx.pasted_images.is_empty());
            assert!(ctx.last_message.is_none());
        });
    }

    #[test]
    #[serial]
    fn too_many_pasted_images_are_refused_by_the_guard() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("a.png");
        let line = (1..=21)
            .map(|number| format!("[Image #{number}]"))
            .collect::<Vec<_>>()
            .join(" ");
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pasted_images = vec![shot; 21];

            let err = repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .starts_with("This message carries 21 images"),
                "{err}"
            );
            assert!(
                err.to_string().ends_with(
                    " Pasted images were discarded; paste them again after fixing this."
                ),
                "{err}"
            );
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn pasted_images_over_the_byte_limit_are_refused_by_the_guard() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let noisy = dir.noisy_png("noisy.png");
        let placeholders = |count: usize| {
            (1..=count)
                .map(|number| format!("[Image #{number}]"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let discarded = " Pasted images were discarded; paste them again after fixing this.";
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pasted_images = vec![noisy.clone(); 5];

            let err = repl_line(&mut ctx, &placeholders(5), CommandPrefix::Dot)
                .await
                .unwrap_err()
                .to_string();

            assert!(err.starts_with("This message carries 5 images"), "{err}");
            assert!(err.ends_with(&format!("per request.{discarded}")), "{err}");
            assert!(ctx.last_message.is_none());

            ctx.pending_images = vec![noisy.clone()];
            ctx.pasted_images = vec![noisy.clone(); 4];
            let err = repl_line(&mut ctx, &placeholders(4), CommandPrefix::Dot)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                err.ends_with(&format!(
                    "Paste fewer images or use .clear images.{discarded}"
                )),
                "{err}"
            );
            assert_eq!(ctx.pending_images, vec![noisy]);
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn a_placeholder_typed_twice_sends_its_image_twice() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let pasted = vec![dir.png("a.png")];

        assert_eq!(
            send_with_pasted(&pasted, "[Image #1] and [Image #1]"),
            vec!["image:a.png", "and", "image:a.png"]
        );
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pasted_images = pasted.clone();
            let line = ["[Image #1]"; 21].join(" ");

            let err = repl_line(&mut ctx, &line, CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .starts_with("This message carries 21 images"),
                "{err}"
            );
        });
    }

    #[test]
    fn route_image_line_ignores_a_placeholder_inside_a_dragged_path() {
        let dir = ImageDir::new();
        let shot = dir.png("[Image #1].png");
        let mut ctx = image_ctx(true);
        ctx.pasted_images = vec![dir.png("pasted.png")];
        let line = format!("look at '{shot}'");

        assert_eq!(
            route_image_line(&ctx, &line),
            Some(PlainLineRoute::Send {
                text: format!("look at '{shot}' {IMAGE_SLOT}"),
                images: vec![shot],
                notice: Some("Attached 1 image(s): [Image #1].png".into()),
            })
        );
    }

    #[test]
    fn route_image_line_ignores_a_placeholder_inside_a_path_past_the_limit() {
        let dir = ImageDir::new();
        let shots: Vec<String> = (0..MAX_IMAGES_PER_LINE)
            .map(|i| dir.png(&format!("shot{i}.png")))
            .collect();
        let extra = dir.png("[Image #1].png");
        let mut ctx = image_ctx(true);
        ctx.pasted_images = vec![dir.png("pasted.png")];
        let line = format!("compare {} '{extra}'", shots.join(" "));

        let Some(PlainLineRoute::Send { text, images, .. }) = route_image_line(&ctx, &line) else {
            panic!("expected a send route");
        };

        assert_eq!(images, shots);
        assert!(text.ends_with(&format!("'{extra}'")), "{text}");
    }

    #[test]
    #[serial]
    fn route_image_line_keeps_the_first_of_two_overlapping_images() {
        let dir = ImageDir::new();
        let name = "#1].png";
        dir.png(name);
        let _cwd = CurrentDirGuard::enter(&dir.0);
        let mut ctx = image_ctx(true);
        let pasted = dir.png("pasted.png");
        ctx.pasted_images = vec![pasted.clone()];
        let line = format!("[Image {name}");

        assert_eq!(
            route_image_line(&ctx, &line),
            Some(PlainLineRoute::Send {
                text: format!("{IMAGE_SLOT}{}", &name[3..]),
                images: vec![pasted],
                notice: None,
            })
        );
    }

    #[test]
    #[serial]
    fn a_placeholder_inside_a_dragged_path_does_not_split_the_message() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("[Image #1].png");

        assert_eq!(
            send_with_pasted(&[dir.png("pasted.png")], &format!("look at '{shot}'")),
            vec![format!("look at '{shot}'"), "image:[Image #1].png".into()]
        );
    }

    #[test]
    #[serial]
    fn an_unknown_placeholder_matching_a_new_number_stays_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let queued = dir.png_of_width("queued.png", 2);
        let pasted = dir.png_of_width("a.png", 3);
        run_async(async {
            let mut ctx = image_ctx(true);
            ctx.pending_images = vec![queued];
            ctx.pasted_images = vec![pasted];

            repl_line(&mut ctx, "[Image #2] then [Image #1]", CommandPrefix::Dot)
                .await
                .unwrap();

            assert_eq!(
                sent_parts(&ctx),
                vec!["image:queued.png", "[Image #2] then", "image:a.png"]
            );
        });
    }

    #[test]
    #[serial]
    fn mixed_line_on_a_non_vision_model_with_pasted_images_is_refused() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        let line = format!("what is in {shot}");
        run_async(async {
            let mut ctx = image_ctx(false);
            ctx.pasted_images = vec![shot.clone()];

            let err = repl_line(&mut ctx, &format!("{line} [Image #1]"), CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(err.to_string().contains("does not accept images"), "{err}");
            assert!(
                err.to_string().contains("Pasted images were discarded"),
                "{err}"
            );
            assert!(ctx.last_message.is_none());
        });
    }

    #[test]
    #[serial]
    fn missing_or_non_image_paths_are_sent_as_plain_text() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let missing = dir.0.join("missing.png").to_str().unwrap().to_string();
        let notes = dir.file("notes.txt", "hello");
        let fake = dir.file("fake.png", "not really a png");
        run_async(async move {
            for line in [missing, notes, fake] {
                let mut ctx = image_ctx(true);

                repl_line(&mut ctx, &line, CommandPrefix::Dot)
                    .await
                    .unwrap();

                let input = sent_input(&ctx);
                assert_eq!(input.text(), line);
                assert!(input.medias().is_empty());
                assert!(ctx.pending_images.is_empty());
            }
        });
    }

    #[test]
    #[serial]
    fn pending_images_on_a_non_vision_model_are_refused_before_sending() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        run_async(async {
            let mut ctx = image_session_ctx(false);
            ctx.pending_images = vec![dir.png("queued.png")];
            let queued = ctx.pending_images.clone();

            let err = repl_line(&mut ctx, "describe it", CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(err.to_string().contains("does not accept images"), "{err}");
            assert_eq!(ctx.pending_images, queued);
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn too_many_queued_images_are_refused_by_the_guard() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shots: Vec<String> = (0..21).map(|i| dir.png(&format!("shot{i}.png"))).collect();
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pending_images = shots.clone();
            let queued = ctx.pending_images.clone();

            let err = repl_line(&mut ctx, "describe them", CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .starts_with("This message carries 21 images"),
                "{err}"
            );
            assert!(
                err.to_string()
                    .ends_with("per request. Remove some with .clear images."),
                "{err}"
            );
            assert_eq!(ctx.pending_images, queued);
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn file_command_with_an_image_on_a_non_vision_model_fails_in_preflight() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            let mut ctx = image_session_ctx(false);

            let err = repl_line(&mut ctx, &format!(".file {shot} -- hi"), CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(err.to_string().contains("does not accept images"), "{err}");
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn file_command_with_an_image_never_reaches_a_graph_run_on_a_non_vision_model() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let name = unique("repl_graph_image");
        write_graph_agent(&name, "");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            let mut ctx = engage_graph_agent(repl_ctx(), &name).await;
            ctx.session
                .as_mut()
                .unwrap()
                .set_model(model_with_vision(false));
            let before = session_message_count(&ctx);

            let err = repl_line(&mut ctx, &format!(".file {shot} -- hi"), CommandPrefix::Dot)
                .await
                .unwrap_err();

            assert!(err.to_string().contains("does not accept images"), "{err}");
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), before);
        });
    }

    #[test]
    #[serial]
    fn clear_images_empties_the_queue() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        run_async(async {
            let mut ctx = image_ctx(true);
            ctx.pending_images = vec!["/a.png".into(), "/b.png".into()];

            repl_line(&mut ctx, ".clear images", CommandPrefix::Dot)
                .await
                .unwrap();
            assert!(ctx.pending_images.is_empty());

            repl_line(&mut ctx, ".clear images", CommandPrefix::Dot)
                .await
                .unwrap();
            assert!(ctx.pending_images.is_empty());
        });
    }

    #[test]
    fn clear_pending_images_reports_what_it_cleared() {
        let mut ctx = image_ctx(true);
        ctx.pending_images = vec!["/a.png".into(), "/b.png".into()];

        assert_eq!(
            clear_pending_images(&mut ctx),
            "Cleared 2 pending image(s)."
        );
        assert!(ctx.pending_images.is_empty());
        assert_eq!(clear_pending_images(&mut ctx), "No pending images.");
    }

    fn pasted_images() -> Vec<std::path::PathBuf> {
        match std::fs::read_dir(paths::cache_dir().join("pasted-images")) {
            Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn tiny_png() -> Vec<u8> {
        let mut bytes = io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    #[serial]
    fn pasting_image_data_saves_one_content_addressed_file_and_inserts_a_placeholder() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);

        assert_eq!(
            handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(tiny_png())),
            PasteOutcome::InsertText("[Image #1]".into())
        );
        let saved = pasted_images();
        assert_eq!(saved.len(), 1);
        assert_eq!(ctx.pasted_images, vec![saved[0].to_str().unwrap()]);

        assert_eq!(
            handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(tiny_png())),
            PasteOutcome::InsertText("[Image #2]".into())
        );
        assert_eq!(pasted_images(), saved);
        assert_eq!(ctx.pasted_images, vec![saved[0].to_str().unwrap(); 2]);
        assert!(ctx.pending_images.is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn pasted_images_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);

        handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(tiny_png()));

        let dir = paths::cache_dir().join("pasted-images");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&pasted_images()[0]), 0o600);
    }

    #[test]
    #[serial]
    fn a_truncated_pasted_image_is_rewritten() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);
        let bytes = tiny_png();
        handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(bytes.clone()));
        let saved = pasted_images();
        std::fs::write(&saved[0], &bytes[..bytes.len() / 2]).unwrap();

        handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(bytes.clone()));

        assert_eq!(pasted_images(), saved);
        assert_eq!(std::fs::read(&saved[0]).unwrap(), bytes);
    }

    fn age(path: &Path, by: Duration) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    fn mtime_age(path: &Path) -> Duration {
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        SystemTime::now().duration_since(mtime).unwrap_or_default()
    }

    #[test]
    #[serial]
    fn pasting_an_image_again_refreshes_its_mtime() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);
        handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(tiny_png()));
        let saved = pasted_images();
        age(&saved[0], STALE_PASTED_IMAGE_MAX_AGE * 2);

        handle_clipboard_paste(&mut ctx, ClipboardContent::ImagePng(tiny_png()));

        assert_eq!(pasted_images(), saved);
        assert!(fs::symlink_metadata(&saved[0]).unwrap().is_file());
        assert!(mtime_age(&saved[0]) < STALE_PASTED_IMAGE_MAX_AGE);
        sweep_stale_pasted_images();
        assert!(saved[0].exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn pasting_over_a_planted_symlink_replaces_it_with_the_image() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let decoy = vec![0u8; tiny_png().len()];
        let target = dir.0.join("target.png");
        fs::write(&target, &decoy).unwrap();
        age(&target, STALE_PASTED_IMAGE_MAX_AGE * 2);
        let cache = pasted_images_dir();
        fs::create_dir_all(&cache).unwrap();
        let link = cache.join(format!("{}.png", hex_encode(&Sha256::digest(tiny_png()))));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let saved = save_pasted_png(&tiny_png()).unwrap();

        assert_eq!(PathBuf::from(saved), link);
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(fs::read(&link).unwrap(), tiny_png());
        assert_eq!(fs::read(&target).unwrap(), decoy);
        assert!(mtime_age(&target) >= STALE_PASTED_IMAGE_MAX_AGE);
    }

    #[test]
    fn the_sweep_removes_only_stale_pasted_images() {
        let dir = ImageDir::new();
        let stale = PathBuf::from(dir.png("stale.png"));
        let young = PathBuf::from(dir.png("young.png"));
        let other = PathBuf::from(dir.file("notes.txt", "keep"));
        let nested = dir.0.join("nested.png");
        fs::create_dir_all(&nested).unwrap();
        age(&stale, STALE_PASTED_IMAGE_MAX_AGE * 2);
        age(&other, STALE_PASTED_IMAGE_MAX_AGE * 2);

        sweep_pasted_images_older_than(&dir.0, STALE_PASTED_IMAGE_MAX_AGE);

        assert!(!stale.exists());
        assert!(young.exists());
        assert!(other.exists());
        assert!(nested.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn the_sweep_skips_symlinks() {
        let dir = ImageDir::new();
        let target = PathBuf::from(dir.png("target.png"));
        let link = dir.0.join("link.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        sweep_pasted_images_older_than(&dir.0, Duration::ZERO);

        assert!(fs::symlink_metadata(&link).is_ok());
        assert!(!target.exists());
    }

    #[test]
    fn the_sweep_ignores_a_missing_directory() {
        let dir = ImageDir::new();
        let missing = dir.0.join("missing");

        sweep_pasted_images_older_than(&missing, Duration::ZERO);

        assert!(!missing.exists());
    }

    #[test]
    #[serial]
    fn pasting_non_image_files_reports_an_error() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);

        assert_eq!(
            handle_clipboard_paste(&mut ctx, ClipboardContent::NonImageFiles(1)),
            PasteOutcome::Error("Copied files are not images.".into())
        );
        assert!(ctx.pending_images.is_empty());
    }

    #[test]
    #[serial]
    fn pasting_image_files_inserts_placeholders_without_copying() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let files = vec![dir.png("a.png"), dir.png("b.jpg")];
        let mut ctx = image_ctx(true);

        assert_eq!(
            handle_clipboard_paste(
                &mut ctx,
                ClipboardContent::ImageFiles(files.iter().map(Into::into).collect())
            ),
            PasteOutcome::InsertText("[Image #1] [Image #2]".into())
        );
        assert_eq!(ctx.pasted_images, files);
        assert!(ctx.pending_images.is_empty());
        assert!(pasted_images().is_empty());
    }

    #[test]
    #[serial]
    fn pasting_text_inserts_it_and_queues_nothing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        for supports_vision in [true, false] {
            let mut ctx = image_ctx(supports_vision);

            assert_eq!(
                handle_clipboard_paste(&mut ctx, ClipboardContent::Text("hello".into())),
                PasteOutcome::InsertText("hello".into())
            );
            assert!(ctx.pending_images.is_empty());
        }
    }

    #[test]
    #[serial]
    fn pasting_images_on_a_non_vision_model_is_refused() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let contents = [
            ClipboardContent::ImagePng(tiny_png()),
            ClipboardContent::ImageFiles(vec![dir.png("a.png").into()]),
        ];
        for content in contents {
            let mut ctx = image_ctx(false);

            let PasteOutcome::Error(message) = handle_clipboard_paste(&mut ctx, content) else {
                panic!("expected an error");
            };
            assert!(message.contains("openai:blind"), "{message}");
            assert!(message.contains("supports_vision: true"), "{message}");
            assert!(ctx.pasted_images.is_empty());
        }
        assert!(pasted_images().is_empty());
    }

    #[test]
    #[serial]
    fn pasting_an_empty_clipboard_does_nothing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let mut ctx = image_ctx(true);

        assert_eq!(
            handle_clipboard_paste(&mut ctx, ClipboardContent::Empty),
            PasteOutcome::Nothing
        );
        assert!(ctx.pending_images.is_empty());
    }

    #[test]
    fn ctrl_v_runs_the_paste_host_command_in_emacs_and_vi_insert() {
        for mut keybindings in [default_emacs_keybindings(), default_vi_insert_keybindings()] {
            Repl::extra_keybindings(&mut keybindings);

            assert_eq!(
                keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Char('v')),
                Some(ReedlineEvent::ExecuteHostCommand(
                    "coyote-paste-image".into()
                ))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn alt_v_runs_the_paste_host_command_on_windows() {
        for mut keybindings in [default_emacs_keybindings(), default_vi_insert_keybindings()] {
            Repl::extra_keybindings(&mut keybindings);

            assert_eq!(
                keybindings.find_binding(KeyModifiers::ALT, KeyCode::Char('v')),
                Some(ReedlineEvent::ExecuteHostCommand(
                    "coyote-paste-image".into()
                ))
            );
        }
    }

    #[test]
    #[serial]
    fn an_undecodable_queued_image_keeps_the_queue_and_hints_at_clearing() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let broken = dir.0.join("broken.png");
        std::fs::write(&broken, b"\x89PNG\r\n\x1a\ntruncated").unwrap();
        let broken = broken.to_str().unwrap().to_string();
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pending_images = vec![broken.clone()];

            let err = repl_line(&mut ctx, "describe it", CommandPrefix::Dot)
                .await
                .unwrap_err();

            let message = format!("{err:#}");
            assert!(
                message.contains("(pending images can be discarded with .clear images)"),
                "{message}"
            );
            assert!(message.contains("broken.png"), "{message}");
            assert_eq!(ctx.pending_images, vec![broken]);
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn an_aborted_image_load_keeps_the_queue_and_skips_the_hint() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let broken = dir.0.join("broken.png");
        std::fs::write(&broken, b"\x89PNG\r\n\x1a\ntruncated").unwrap();
        let broken = broken.to_str().unwrap().to_string();
        run_async(async {
            let mut ctx = image_session_ctx(true);
            ctx.pending_images = vec![broken.clone()];
            let abort_signal = create_abort_signal();
            abort_signal.set_ctrlc();

            let err = Box::pin(run_repl_command_with_prefix(
                &mut ctx,
                abort_signal,
                "describe it",
                CommandPrefix::Dot,
            ))
            .await
            .unwrap_err();

            let message = format!("{err:#}");
            assert!(
                !message.contains("Unable to prepare the message"),
                "{message}"
            );
            assert_eq!(ctx.pending_images, vec![broken]);
            assert!(ctx.last_message.is_none());
            assert_eq!(session_message_count(&ctx), 0);
        });
    }

    #[test]
    #[serial]
    fn image_loading_runs_behind_the_abortable_spinner() {
        let _guard = crate::testing::TestConfigDirGuard::new("repl");
        let dir = ImageDir::new();
        let shot = dir.png("shot.png");
        run_async(async {
            let ctx = image_ctx(true);
            let abort_signal = create_abort_signal();
            abort_signal.set_ctrlc();

            let err = load_image_route_input(&ctx, "describe it", &[shot], abort_signal, true)
                .await
                .unwrap_err();

            assert_eq!(format!("{err:#}"), "Aborted.");
        });
    }

    #[test]
    fn mcp_add_lines_with_literal_secrets_stay_out_of_the_history_file() {
        let dir = crate::testing::ScratchDirGuard::new("repl-history-secrets");
        let path = dir.path.join("history");
        let excluded = ".mcp add x --header 'Authorization: Bearer sk-1' --url https://h";
        let fenced = "::: /mcp add y --client-secret sk-1 :::";
        let kept = ".mcp add x --header 'Authorization: Bearer {{TOKEN}}' --url https://h";
        let mut history =
            SecretFilteringHistory(FileBackedHistory::with_file(1000, path.clone()).unwrap());

        for line in [excluded, fenced] {
            let skipped = history.save(HistoryItem::from_command_line(line)).unwrap();
            assert!(skipped.id.is_none(), "the secret line was given an id");
        }
        assert!(
            history
                .save(HistoryItem::from_command_line(kept))
                .unwrap()
                .id
                .is_some()
        );
        history.sync().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-1"), "the secret line was saved");
        assert!(text.contains(kept), "the kept line is missing");
    }
}

/// Autonomous steer turns at the prompt, on a steering-capable REPL context over a live
/// mesh node.
#[cfg(all(test, unix))]
mod steer_turn_tests {
    use super::*;
    use crate::client::ModelData;
    use crate::config::{AppState, WorkingMode, steer_turn_ready};
    use crate::graph::llm::test_support::{boxed_completion, completion_runner};
    use crate::mesh::MeshSlot;
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::{
        EscalationClass, InboundRecord, SteerMark, SteerProposal, SteerStep,
    };
    use crate::mesh::steering::SteerHandle;
    use crate::mesh::steering::handoff::STEER_OPENING_PREAMBLE;
    use crate::mesh::test_support::{
        TestNode, TestNodeHandle, TrustList, derived_sighting, loopback_relay, steer_mark,
    };
    use std::sync::atomic::Ordering;
    use tokio::task::JoinHandle;
    use tokio::time::sleep;

    /// Long enough for the idle driver to have polled more than once.
    const POLLS: Duration = Duration::from_millis(1500);

    /// The node a REPL context's steers arrive on, and the trusted sender filing them.
    struct SteeringNode {
        mesh: Arc<MeshSlot>,
        identity: String,
        destination: String,
        _node: TestNodeHandle,
        relay: JoinHandle<()>,
    }

    impl SteeringNode {
        async fn start(tag: &str) -> (Self, RequestContext) {
            let sender = derived_sighting(tag, None);
            let trust =
                TrustList::default().destination(&sender.destination_hash, &sender.identity_hash);
            let (addr, relay, _) = loopback_relay().await;
            let node = TestNode::new(tag)
                .rnsd_port(addr.port())
                .adjust(|config| config.steering.enabled = true)
                .prepare(move |paths| trust.write(&paths.config_dir))
                .start()
                .await;
            node.runtime
                .trust()
                .grant_steering(&sender.identity_hash, None, SystemTime::now())
                .unwrap();
            let (identity, destination) = (
                sender.identity_hash.clone(),
                sender.destination_hash.clone(),
            );
            node.runtime.peers().observe(sender, SystemTime::now());
            let mut ctx =
                RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
            ctx.ui = Arc::new(crate::turn::SilentSink);
            let mut data = ModelData::new("with-fc");
            data.supports_function_calling = true;
            ctx.model = Model::from_config("openai", &[data]).remove(0);
            ctx.tool_scope.functions.append_mesh_functions();
            ctx.app.mesh.install(node.runtime.clone()).unwrap();
            publish_mesh_snapshot(&ctx, TurnState::idle_now());
            let steering = Self {
                mesh: Arc::clone(&ctx.app.mesh),
                identity,
                destination,
                _node: node,
                relay,
            };
            (steering, ctx)
        }

        fn file_steer(&self, id: &str, content: &str) -> SteerHandle {
            let now = SystemTime::now();
            let (identity, destination) = (&self.identity, &self.destination);
            let handle = SteerHandle::mint(identity, destination, id).unwrap();
            let mark = SteerMark::new(
                handle.clone(),
                SteerProposal {
                    title: None,
                    content: content.to_string(),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
            );
            let record = InboundRecord {
                id: id.to_string(),
                peer_identity: identity.clone(),
                peer_destination: destination.clone(),
                received_at: Rfc3339::at(now),
                class: EscalationClass::Proposal,
                steer: Some(mark),
                ..InboundRecord::fixture()
            };
            let store = self.mesh.inbound_store().unwrap();
            store.upsert(record, now).unwrap();
            handle
        }

        async fn stop(self) {
            assert!(self.mesh.stop().await.unwrap());
            self.relay.abort();
        }
    }

    fn autonomous(ctx: &mut RequestContext) {
        ctx.update_app_config(|app| app.mesh.steering.autonomous_turns = true);
    }

    /// Runs the steer turn a break at an empty prompt opens; returns the banner the arm
    /// prints and what the model was sent.
    async fn run_break_at_empty_prompt(ctx: &mut RequestContext) -> (String, Vec<String>) {
        let turn = steer_turn_at_break(ctx, "", &DeferredSteers::default()).unwrap();
        let banner = steer_turn_banner(&turn);
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let mut runner = completion_runner(move |input, _ctx, _abort| {
            seen.lock().push(input.message_content().to_text());
            boxed_completion(async { Ok(("on it".to_string(), vec![])) })
        });
        run_steer_turn(ctx, create_abort_signal(), turn, &mut runner)
            .await
            .unwrap();
        let requests = requests.lock().clone();
        (banner, requests)
    }

    /// The production source of the REPL loop arm opening at `arm`, up to the arm
    /// opening at `next`.
    fn loop_arm(arm: &str, next: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("repl")
            .join("mod.rs");
        let source = crate::source_scan::production_code(&path).join("\n");
        let start = source.find(arm).expect("the arm");
        let len = source[start..].find(next).expect("the arm after it");
        source[start..start + len].to_string()
    }

    /// The prompt's line as the highlighter would leave it, and the watch's view of it.
    fn draft_of(line: &str) -> (SharedLineSnapshot, DraftView) {
        let snapshot = SharedLineSnapshot::default();
        snapshot.lock().line = line.to_string();
        (Arc::clone(&snapshot), DraftView::new(snapshot))
    }

    /// A driver watching `ctx` for a ready steer behind a prompt holding `draft`;
    /// returns it with its break flag.
    fn watch(
        ctx: &Arc<RwLock<RequestContext>>,
        deferred: &DeferredSteers,
        draft: DraftView,
    ) -> (crate::repl::idle::IdleDriver, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        let app = Arc::clone(&ctx.read().app);
        let watch = SteerWatch::new(Arc::clone(ctx), Arc::clone(&flag), deferred.clone(), draft);
        let driver =
            crate::repl::idle::IdleDriver::start_with_steering(Arc::clone(ctx), app, watch);
        (driver, flag)
    }

    async fn raised_within(flag: &AtomicBool, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            if flag.load(Ordering::Acquire) {
                return true;
            }
            sleep(Duration::from_millis(20)).await;
        }
        flag.load(Ordering::Acquire)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_break_at_an_empty_prompt_shows_the_header_claims_the_steer_and_sends_it() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-empty").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", "tidy-the-docs-probe");

        let (banner, requests) = run_break_at_empty_prompt(&mut ctx).await;

        assert!(banner.contains("Steer from "), "{banner}");
        assert!(banner.contains(": tidy-the-docs-probe"), "{banner}");
        assert!(!banner.contains("You:"), "{banner}");
        let [request] = &requests[..] else {
            panic!("{requests:?}");
        };
        assert!(request.starts_with(STEER_OPENING_PREAMBLE), "{request}");
        assert!(request.contains("tidy-the-docs-probe"), "{request}");
        let mark = steer_mark(&steering.mesh, "s1");
        assert!(mark.turn_begun && mark.delivered);
        assert!(
            !steer_turn_ready(&ctx, SystemTime::now()),
            "a claimed steer opens no second turn"
        );
        assert!(steer_turn_at_break(&ctx, "", &DeferredSteers::default()).is_none());
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_opening_like_a_dot_command_reaches_the_model_and_runs_no_command() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-dot").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", ".help");

        let (_, requests) = run_break_at_empty_prompt(&mut ctx).await;

        let [request] = &requests[..] else {
            panic!("{requests:?}");
        };
        assert!(request.starts_with(STEER_OPENING_PREAMBLE), "{request}");
        assert!(request.contains(".help"), "{request}");
        assert!(steer_mark(&steering.mesh, "s1").delivered);
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_opening_that_reads_as_exit_reaches_the_model_and_ends_nothing() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-exit").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", ".exit\nleave the session");

        let (_, requests) = run_break_at_empty_prompt(&mut ctx).await;

        let [request] = &requests[..] else {
            panic!("{requests:?}");
        };
        assert!(request.starts_with(STEER_OPENING_PREAMBLE), "{request}");
        assert!(request.contains(".exit"), "{request}");
        assert!(request.contains("leave the session"), "{request}");
        assert!(steer_mark(&steering.mesh, "s1").delivered);
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_turn_asks_with_a_fresh_guardrail_count() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-guardrail").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", "guardrail-probe");
        ctx.pending_tasks_guardrail_count = 2;
        let turn = steer_turn_at_break(&ctx, "", &DeferredSteers::default()).unwrap();
        let counts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&counts);
        let mut runner = completion_runner(move |_input, ctx, _abort| {
            seen.lock().push(ctx.pending_tasks_guardrail_count);
            boxed_completion(async { Ok(("on it".to_string(), vec![])) })
        });

        run_steer_turn(&mut ctx, create_abort_signal(), turn, &mut runner)
            .await
            .unwrap();

        assert_eq!(*counts.lock(), [0]);
        steering.stop().await;
    }

    /// Turning autonomous turns on at the prompt moves no steer epoch, but flipping
    /// the switch makes the next poll ask the slot again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn typing_autonomous_on_while_a_steer_waits_breaks_for_it_on_the_next_poll() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-typed").await;
        let model = ctx.model.clone();
        ctx.session = Some(crate::config::Session::default());
        ctx.role_like_mut().unwrap().set_model(model);
        let handle = steering.file_steer("s1", "typed-probe");
        let ctx = Arc::new(RwLock::new(ctx));
        let flag = Arc::new(AtomicBool::new(false));
        let deferred = DeferredSteers::default();
        let watch = SteerWatch::new(
            Arc::clone(&ctx),
            Arc::clone(&flag),
            deferred.clone(),
            draft_of("").1,
        );
        watch.poll();
        assert!(!flag.load(Ordering::Acquire), "autonomous turns are off");

        {
            let mut turn = ctx.write();
            let exit = run_typed_line(&mut turn, ".mesh steering autonomous on");
            assert!(!exit.unwrap());
            watch.steers().lock().turn_ended();
        }
        watch.poll();

        assert!(
            flag.load(Ordering::Acquire),
            "the typed line lets the waiting steer break"
        );
        let turn = steer_turn_at_break(&ctx.read(), "", &deferred).expect("the steer turn");
        assert_eq!(turn.handle, handle);
        steering.stop().await;
    }

    /// Runs `line` as typed at the prompt, on a thread with the stack a typed turn
    /// needs; returns whether the REPL should exit.
    fn run_typed_line(ctx: &mut RequestContext, line: &str) -> Result<bool> {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(run_repl_command(ctx, create_abort_signal(), line))
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    #[test]
    fn every_repl_turn_ends_on_the_steer_watch() {
        let bracket = loop_arm(
            &["async fn bracketed_", "turn("].concat(),
            &["fn after_", "turn("].concat(),
        );
        assert!(
            bracket.contains("self.steers.lock().turn_ended()"),
            "the turn bracket leaves the steer watch as it was: {bracket}"
        );
    }

    /// The autonomous switch alone, with no turn ended on the watch and no steer epoch
    /// moved, lets a waiting steer break on the next poll.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_autonomous_switch_alone_breaks_for_a_waiting_steer_on_the_next_poll() {
        let (steering, ctx) = SteeringNode::start("repl-steer-switch-only").await;
        let handle = steering.file_steer("s1", "switch-probe");
        let ctx = Arc::new(RwLock::new(ctx));
        let flag = Arc::new(AtomicBool::new(false));
        let deferred = DeferredSteers::default();
        let watch = SteerWatch::new(
            Arc::clone(&ctx),
            Arc::clone(&flag),
            deferred.clone(),
            draft_of("").1,
        );
        watch.poll();
        watch.poll();
        assert!(!flag.load(Ordering::Acquire), "autonomous turns are off");

        autonomous(&mut ctx.write());
        watch.poll();

        assert!(
            flag.load(Ordering::Acquire),
            "the switch lets the steer break"
        );
        let turn = steer_turn_at_break(&ctx.read(), "", &deferred).expect("the steer turn");
        assert_eq!(turn.handle, handle);
        steering.stop().await;
    }

    /// `runs_autonomous_turns` is the single predicate, so a Cmd context with autonomous
    /// turns configured never breaks for a steer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cmd_context_with_autonomous_turns_on_never_breaks_for_a_steer() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-cmd").await;
        ctx.working_mode = WorkingMode::Cmd;
        autonomous(&mut ctx);
        steering.file_steer("s1", "cmd-probe");
        let ctx = Arc::new(RwLock::new(ctx));
        let flag = Arc::new(AtomicBool::new(false));
        let deferred = DeferredSteers::default();
        let watch = SteerWatch::new(
            Arc::clone(&ctx),
            Arc::clone(&flag),
            deferred.clone(),
            draft_of("").1,
        );
        watch.poll();
        watch.steers().lock().turn_ended();
        watch.poll();

        assert!(
            !flag.load(Ordering::Acquire),
            "a Cmd context runs no steer turn"
        );
        assert!(steer_turn_at_break(&ctx.read(), "", &deferred).is_none());
        assert!(!steer_mark(&steering.mesh, "s1").turn_begun);
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_break_on_a_typed_draft_holds_the_steer_back_and_claims_nothing() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-draft").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", "draft-probe");

        assert!(steer_turn_at_break(&ctx, "half a line", &DeferredSteers::default()).is_none());

        let mark = steer_mark(&steering.mesh, "s1");
        assert!(!mark.turn_begun && !mark.delivered);
        assert!(
            steer_turn_ready(&ctx, SystemTime::now()),
            "the steer still waits"
        );
        steering.stop().await;
    }

    /// reedline hands the next `read_line` the buffer and cursor the break left, so the
    /// arm must leave the editor alone: putting the draft back would type it twice.
    #[test]
    fn the_break_arm_never_edits_the_editor() {
        let arm = loop_arm(
            &["Ok(Signal::External", "Break(draft)) => {"].concat(),
            &["Ok(Signal::", "CtrlC) => {"].concat(),
        );
        assert!(
            !arm.contains("run_edit_commands"),
            "the break arm edits the editor: {arm}"
        );
    }

    /// A draft the owner submits is their turn, so the steers it held back may break
    /// again.
    #[test]
    fn the_success_arm_releases_the_held_back_steers() {
        let arm = loop_arm(
            &["Ok(Signal::", "Success(line)) => {"].concat(),
            &["Ok(Signal::External", "Break(draft)) => {"].concat(),
        );
        assert!(
            arm.contains("self.deferred_steers.clear()"),
            "the success arm keeps the held-back steers: {arm}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_driver_never_breaks_while_a_turn_holds_the_context() {
        let (steering, ctx) = SteeringNode::start("repl-steer-held").await;
        steering.file_steer("s1", "held-probe");
        let ctx = Arc::new(RwLock::new(ctx));
        let (driver, flag) = watch(&ctx, &DeferredSteers::default(), draft_of("").1);

        {
            let mut turn = ctx.write();
            autonomous(&mut turn);
            std::thread::sleep(POLLS);
            assert!(
                !flag.load(Ordering::Acquire),
                "the driver broke into a held context"
            );
        }
        assert!(
            raised_within(&flag, POLLS).await,
            "the released context lets the steer break"
        );

        driver.stop().await;
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_driver_breaks_for_a_ready_steer_unless_a_draft_held_it_back() {
        let (steering, ctx) = SteeringNode::start("repl-steer-driver").await;
        steering.file_steer("s1", "first-probe");
        let ctx = Arc::new(RwLock::new(ctx));
        let deferred = DeferredSteers::default();
        let (driver, flag) = watch(&ctx, &deferred, draft_of("half a line").1);

        assert!(
            !raised_within(&flag, POLLS).await,
            "autonomous turns are off by default"
        );

        autonomous(&mut ctx.write());
        assert!(raised_within(&flag, POLLS).await);

        flag.store(false, Ordering::Release);
        let at_break = steer_turn_at_break(&ctx.read(), "half a line", &deferred);
        assert!(at_break.is_none());
        assert!(
            !raised_within(&flag, POLLS).await,
            "a held-back steer breaks no more"
        );

        steering.file_steer("s2", "second-probe");
        assert!(
            raised_within(&flag, POLLS).await,
            "a steer filed after the draft still breaks"
        );

        flag.store(false, Ordering::Release);
        let at_break = steer_turn_at_break(&ctx.read(), "half a line", &deferred);
        assert!(at_break.is_none());
        assert!(!raised_within(&flag, POLLS).await);
        deferred.clear();
        assert!(
            raised_within(&flag, POLLS).await,
            "the owner's next turn lets the held-back steers break again"
        );

        driver.stop().await;
        steering.stop().await;
    }

    /// A steer a typed draft held back stays held while the prompt holds any draft,
    /// and breaks on the next poll once the draft is erased without Enter; the break
    /// at the empty prompt starts the steer turn and lifts the hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clearing_the_draft_that_held_a_steer_back_breaks_for_it_on_the_next_poll() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-cleared").await;
        autonomous(&mut ctx);
        let handle = steering.file_steer("s1", "cleared-probe");
        let deferred = DeferredSteers::default();
        assert!(steer_turn_at_break(&ctx, "half a line", &deferred).is_none());
        let ctx = Arc::new(RwLock::new(ctx));
        let flag = Arc::new(AtomicBool::new(false));
        let (line, draft) = draft_of("half a line");
        let watch = SteerWatch::new(Arc::clone(&ctx), Arc::clone(&flag), deferred.clone(), draft);

        watch.poll();
        assert!(!flag.load(Ordering::Acquire), "a draft still holds it back");
        line.lock().line = "half".to_string();
        watch.poll();
        assert!(
            !flag.load(Ordering::Acquire),
            "a shorter draft still holds it back"
        );

        line.lock().line.clear();
        watch.poll();
        assert!(
            flag.load(Ordering::Acquire),
            "the erased draft lets the steer break"
        );

        let turn = steer_turn_at_break(&ctx.read(), "", &deferred).expect("the steer turn");
        assert_eq!(turn.handle, handle);
        assert!(steer_mark(&steering.mesh, "s1").turn_begun);
        steering.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_steer_no_turn_can_claim_never_breaks_past_a_held_back_one() {
        let (steering, mut ctx) = SteeringNode::start("repl-steer-unclaimable").await;
        autonomous(&mut ctx);
        steering.file_steer("s1", "held-probe");
        let deferred = DeferredSteers::default();
        assert!(steer_turn_at_break(&ctx, "half a line", &deferred).is_none());
        steering.file_steer("s2", "failed-probe");
        let store = steering.mesh.inbound_store().unwrap();
        assert!(store.advance_steer("s2", SteerStep::ClaimTurn).unwrap());
        assert!(store.advance_steer("s2", SteerStep::OpeningFailed).unwrap());
        let now = SystemTime::now();
        assert_eq!(
            ctx.unhanded_steers(now).len(),
            2,
            "a steer whose opening failed still waits for another route"
        );
        assert!(steer_turn_ready(&ctx, now), "the held-back steer is ready");
        let ctx = Arc::new(RwLock::new(ctx));
        let (driver, flag) = watch(&ctx, &deferred, draft_of("half a line").1);

        assert!(
            !raised_within(&flag, POLLS).await,
            "a steer already claimed raised the flag"
        );

        driver.stop().await;
        steering.stop().await;
    }
}
