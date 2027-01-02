pub(crate) mod add_client;
mod agent;
mod app_config;
mod app_state;
pub(crate) mod builtin_manifest;
mod bundles;
pub(crate) mod child_sessions;
mod command_prefix;
mod config_edit;
pub(crate) mod conflict;
mod conflict_choices;
mod cost_report;
pub(crate) mod envoy;
mod envoy_note;
#[cfg(test)]
mod envoy_tools_tests;
pub(crate) mod headless_mesh;
#[cfg(test)]
mod headless_mesh_tests;
mod input;
mod install_remote;
pub(crate) mod instructions;
mod macro_policy;
#[cfg(test)]
pub(crate) mod macro_secret_tests;
mod macros;
mod mcp_factory;
mod mcp_tool_policy;
pub(crate) mod memory;
pub(crate) mod memory_migrate;
pub(crate) mod mesh_block;
pub(crate) mod mesh_config;
pub(crate) mod mesh_digest;
pub(crate) mod mesh_envoy;
pub(crate) mod mesh_hooks;
pub(crate) mod mesh_host;
mod mesh_join;
#[cfg(test)]
mod mesh_join_tests;
pub(crate) mod mesh_pins;
pub(crate) mod mesh_snapshot;
pub(crate) mod notices;
pub(crate) mod paths;
pub(crate) mod prompts;
mod rag_cache;
pub(crate) mod remove_client;
mod request_context;
pub(crate) mod reserved_agents;
pub(crate) mod rns_block;
mod role;
mod round_chains;
mod run_stats;
mod session;
mod skill;
mod skill_policy;
mod skill_registry;
mod steer_turn;
pub(crate) mod todo;
pub(crate) mod todo_state;
mod tool_scope;
pub(crate) mod ui_kind;
mod ui_mode;
mod update;
pub(crate) mod usage_ledger;

#[cfg(test)]
pub(crate) use self::agent::AgentConfig;
pub(crate) use self::agent::default_max_agent_depth;
pub(crate) use self::agent::roster_line;
pub use self::agent::{
    Agent, AgentListing, AgentVariable, AgentVariables, complete_agent_variables, list_agents,
    list_agents_for_humans, list_agents_with_descriptions, load_agent_variables,
    try_load_agent_variables, validate_agent_name,
};
#[allow(unused_imports)]
pub use self::app_config::AppConfig;
#[allow(unused_imports)]
pub use self::app_state::AppState;
pub(crate) use self::builtin_manifest::is_plain_file_name;
pub(crate) use self::bundles::installed_bundle_names;
pub use self::bundles::list_installed_bundles;
#[cfg(test)]
pub(crate) use self::command_prefix::live_prefix_override;
pub use self::command_prefix::{CommandPrefix, LivePrefix, install_live_prefix, live_prefix};
use self::conflict::{ConflictAction, ConflictRun, InstallMode, NonInteractive, RunKind};
use self::conflict_choices::ConflictChoiceStore;
pub use self::envoy::register_envoy_source;
pub use self::input::{ChatText, Input, PROMPT_CACHE_TTLS, vision_unsupported_message};
pub(crate) use self::install_remote::{CLI_CONFLICT_REMEDY, InstallIo, REPL_CONFLICT_REMEDY};
pub use self::install_remote::{
    DEFAULT_GIT_HOST, install_or_update, install_or_update_from_repl_args, uninstall_bundle,
    update_bundle,
};
pub use self::macro_policy::{
    MacroAllowlistLevel, MacroPolicy, MacroSource, MacroState, RESERVED_MACRO_NAMES, ResolvedMacro,
};
pub(crate) use self::macros::MacroModeGuard;
#[cfg(test)]
pub(crate) use self::mcp_factory::StubSpawnsGuard;
pub(crate) use self::mcp_tool_policy::expand_mcp_server_alias;
#[cfg(test)]
pub(crate) use self::mcp_tool_policy::{LayerSource, ToolFilter};
pub use self::mesh_config::MeshConfig;
pub(crate) use self::mesh_digest::MeshDigestDriver;
pub(crate) use self::mesh_envoy::EnvoyRunner;
pub(crate) use self::mesh_hooks::MeshHookBridge;
pub use self::mesh_snapshot::{publish_mesh_snapshot, refresh_mesh_snapshot};
#[cfg(test)]
pub(crate) use self::request_context::McpToolDetail;
pub(crate) use self::request_context::Wake;
pub(crate) use self::request_context::asset_table;
pub(crate) use self::request_context::withholds_user_tools;
#[allow(unused_imports)]
pub use self::request_context::{
    ForkedSession, PendingFork, RenderMode, RequestContext, child_sessions_enabled,
    effective_max_concurrent_jobs, jobs_enabled, mesh_tools_available,
    should_inject_skill_instructions,
};
#[cfg(test)]
pub(crate) use self::request_context::{HelperConfigDirGuard, create_test_ctx};
pub(crate) use self::request_context::{McpListing, McpServerDetail, McpServerRow, McpToolAccess};
pub(crate) use self::request_context::{ToolRow, ToolSource};
pub use self::reserved_agents::{
    BuiltinAgentSource, BuiltinAgentUnavailable, RESERVED_AGENT_NAMES, UnavailableReason,
    builtin_agent_description, builtin_agent_dir, builtin_agent_tool_runtime,
    builtin_agent_unavailable_reason, builtin_default_description, register_builtin_source,
    reserved_agent, reserved_agent_refusal,
};
pub use self::role::{
    CODE_ROLE, CREATE_TITLE_ROLE, EXPLAIN_SHELL_ROLE, INPUT_PLACEHOLDER, Role, RoleLike, SHELL_ROLE,
};
pub use self::round_chains::RoundChains;
pub use self::run_stats::{RunCallOutcome, RunStats, RunStatsSnapshot, UsageEntry, UsageLedger};
pub(crate) use self::session::ExitedSession;
pub use self::session::{
    ForkRekey, SAVED_SESSION_LINE, Session, SessionInstance, SessionScope, SessionSummary,
    SteeringSource, TURN_INTERRUPTED_TEXT, labeled_session_names, read_session_summary,
    saved_session_files, session_scope_dirs,
};
#[allow(unused_imports)]
pub use self::skill::Skill;
#[allow(unused_imports)]
pub use self::skill_policy::SkillPolicy;
#[allow(unused_imports)]
pub use self::skill_registry::SkillRegistry;
#[cfg(test)]
pub(crate) use self::skill_registry::mcp_not_enabled_warning;
pub(crate) use self::skill_registry::{ActivatedSkill, SkillBodyMode, skill_unloaded_block};
pub(crate) use self::steer_turn::SteerTurn;
#[cfg(all(test, unix))]
pub(crate) use self::steer_turn::steer_turn_ready;
pub(crate) use self::steer_turn::{autonomous_candidates, begin_steer_turn, claimable_steers};
#[cfg(test)]
pub(crate) use self::tool_scope::test_fixtures;
pub use self::tool_scope::{
    McpPromptCompletion, McpRuntime, flatten_prompt_messages, resolve_prompt_args,
    sanitize_display_text,
};
pub(crate) use self::tool_scope::{escape_display_text, is_format_char};
pub(crate) use self::ui_kind::UiKind;
pub use self::ui_mode::UiMode;
pub(crate) use self::ui_mode::run_ui;
pub use self::update::run_self_update;
use crate::client::{
    self, ClientConfig, MODELS_YAML, MessageContentToolCalls, Model, ModelType,
    OPENAI_COMPATIBLE_PROVIDERS, ProviderModels, catalog, create_client_config, list_client_types,
    oauth, set_client_models_config,
};
use crate::function::{FunctionDeclaration, Functions};
use crate::hooks::HooksMap;
use crate::prompt::Prompter;
use crate::rag::Rag;
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::utils::*;
pub use macros::macro_execute;

use crate::config::macros::Macro;
use crate::hooks;
use crate::vault::{
    GlobalVault, SECRET_RE, Vault, create_vault_password_file, interpolate_secrets,
    interpolate_secrets_leaving, prompt_provider_choice,
};
use anyhow::{Context, Result, anyhow, bail};
use fancy_regex::Regex;
use gman::providers::SupportedProvider;
use indexmap::IndexMap;
use indoc::formatdoc;
use inquire::{Confirm, InquireError, Select, Text};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::{
    env, fs,
    fs::{File, create_dir_all, read_dir, read_to_string},
    io::Write,
    path::{Path, PathBuf},
    process,
    sync::{Arc, OnceLock},
    time::SystemTime,
};

pub const TEMP_ROLE_NAME: &str = "temp";
pub const TEMP_RAG_NAME: &str = "temp";
pub const TEMP_SESSION_NAME: &str = "temp";
/// Tool result cap applied when no config layer sets one.
pub const DEFAULT_MAX_TOOL_RESULT_CHARS: usize = 25_000;

static PASSWORD_FILE_SECRET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"vault_password_file:.*['|"]?\{\{(.+)}}['|"]?"#).unwrap());

fn validate_no_template_in_secrets_provider(content: &str) -> Result<()> {
    let mut in_block = false;

    for (line_num, line) in content.lines().enumerate() {
        if line.starts_with("secrets_provider:") {
            if line.contains("{{") {
                bail!(
                    "secret injection cannot be done on the secrets_provider property (line {}): the secrets_provider config is loaded before the vault is initialized",
                    line_num + 1
                );
            }
            in_block = true;
            continue;
        }

        if in_block {
            let trimmed = line.trim_start();

            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            if !line.starts_with(char::is_whitespace) {
                in_block = false;
                continue;
            }

            if line.contains("{{") {
                bail!(
                    "secret injection cannot be done within the secrets_provider block (line {}): the secrets_provider config is loaded before the vault is initialized",
                    line_num + 1
                );
            }
        }
    }

    Ok(())
}

/// Monokai Extended
const DARK_THEME: &[u8] = include_bytes!("../../assets/monokai-extended.theme.bin");
const LIGHT_THEME: &[u8] = include_bytes!("../../assets/monokai-extended-light.theme.bin");

pub(crate) fn dark_theme() -> Result<syntect::highlighting::Theme> {
    decode_bin(DARK_THEME).context("invalid dark theme binary")
}

/// Fully documented config skeleton the first-run wizard splices dynamic values into.
const CONFIG_TEMPLATE: &str = include_str!("../../assets/config-template.yaml");

pub(crate) const CONFIG_FILE_NAME: &str = "config.yaml";
const AGENT_GRAPH_FILE_NAME: &str = "graph.yaml";
const ROLES_DIR_NAME: &str = "roles";
const SKILLS_DIR_NAME: &str = "skills";
const MACROS_DIR_NAME: &str = "macros";
const HOOKS_DIR_NAME: &str = "hooks";
const ENV_FILE_NAME: &str = ".env";
const MESSAGES_FILE_NAME: &str = "messages.md";
const SESSIONS_DIR_NAME: &str = "sessions";
const RAGS_DIR_NAME: &str = "rags";
const FUNCTIONS_DIR_NAME: &str = "functions";
const FUNCTIONS_BIN_DIR_NAME: &str = "bin";
const AGENTS_DIR_NAME: &str = "agents";
const REPL_HISTORY_DIR_NAME: &str = "repl-history";
const GLOBAL_TOOLS_DIR_NAME: &str = "tools";
const GLOBAL_TOOLS_UTILS_DIR_NAME: &str = "utils";
const BASH_PROMPT_UTILS_FILE_NAME: &str = "prompt-utils.sh";
const MCP_FILE_NAME: &str = "mcp.json";
const HIDDEN_MCP_FILE_NAME: &str = ".mcp.json";
const MEMORY_DIR_NAME: &str = "memory";
const MEMORY_INDEX_FILE_NAME: &str = "MEMORY.md";
pub(crate) const WORKSPACE_COYOTE_DIR_NAME: &str = ".coyote";
pub(crate) const BASE_KIT_HANDLE: &str = "coyote";
const SBX_KITS_DIR_NAME: &str = "sbx-kits";
const KITS_DIR_NAME: &str = "kits";
pub(crate) const VAULT_DATA_FILE_NAME: &str = "vault.yml";
const INSTALLED_BUNDLES_FILE_NAME: &str = "installed-bundles.yaml";
const BUNDLE_MANIFEST_FILE: &str = "coyote-bundle.yaml";
const GIT_DIR_NAME: &str = ".git";
const GITIGNORE_FILE_NAME: &str = ".gitignore";

const CLIENTS_FIELD: &str = "clients";

const SUMMARIZATION_PROMPT: &str = r#"The conversation above is about to be compressed: everything except the most recent messages will be replaced by your summary, which becomes the only memory of that history. Write a handoff summary that lets the assistant continue seamlessly.

Use exactly these markdown sections, omitting any that do not apply:

## Goal
The user's overall objective and any stated success criteria.

## Current state
What has been accomplished so far and what is in progress right now.

## Key facts
Files and paths touched or read (with a brief note on each), commands run and their outcomes, and identifiers that must survive verbatim: session/agent IDs, branch names, URLs, config keys, error messages.

## Decisions and constraints
Choices made and why, user preferences and directives, and approaches that were rejected or failed and must not be retried.

## Next steps
Remaining work in order, plus any open questions awaiting the user.

Rules:
- If the context already contains a summary of earlier history, fold its still-relevant content into this summary — it will be discarded otherwise.
- Copy identifiers, paths, and error text verbatim; never paraphrase them.
- Be dense and factual; prefer bullet points; no preamble or commentary before or after the summary.
- Keep it under roughly 400 words unless critical details would otherwise be lost."#;
const SUMMARY_CONTEXT_PROMPT: &str = "This is a summary of the chat history as a recap: ";

const LEFT_PROMPT: &str = "{color.red}{model}){color.green}{?session {?agent {agent}>}{session}{?role /}}{!session {?agent {agent}>}}{role}{?rag @{rag}}{color.yellow}{?images  [{images} img]}{color.cyan}{?session )}{!session >}{color.reset} ";
// `{?var}` treats "0" as falsy, so a reported-but-zero cache read intentionally hides the ⚡ segment.
const RIGHT_PROMPT: &str = "{color.cyan}{?reasoning_effort [{reasoning_effort}] }{color.purple}{?last_cache_read_tokens ⚡{last_cache_read_tokens} }{?total_cost ${total_cost} }{?session {?consume_tokens {consume_tokens}({consume_percent}%)}{!consume_tokens {consume_tokens}}}{color.reset}";

static EDITOR: OnceLock<Option<String>> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename(serialize = "model", deserialize = "model"))]
    #[serde(default)]
    pub model_id: String,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,

    pub dry_run: bool,
    pub stream: bool,
    pub save: bool,
    pub keybindings: String,
    pub command_prefix: CommandPrefix,
    pub ui: Option<UiMode>,
    pub editor: Option<String>,
    pub wrap: Option<String>,
    pub wrap_code: bool,
    pub(super) vault_password_file: Option<PathBuf>,

    #[serde(default)]
    pub(super) secrets_provider: Option<SupportedProvider>,

    pub function_calling_support: bool,
    pub mapping_tools: IndexMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_csv_or_vec")]
    pub enabled_tools: Option<Vec<String>>,
    pub visible_tools: Option<Vec<String>>,

    pub skills_enabled: bool,
    #[serde(default, deserialize_with = "deserialize_csv_or_vec")]
    pub enabled_skills: Option<Vec<String>>,
    pub visible_skills: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_csv_or_vec")]
    pub enabled_macros: Option<Vec<String>>,

    pub mcp_server_support: bool,
    pub mapping_mcp_servers: IndexMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_csv_or_vec")]
    pub enabled_mcp_servers: Option<Vec<String>>,
    pub mcp_tools: Option<IndexMap<String, Vec<String>>>,

    #[serde(default)]
    pub hooks: HooksMap,

    #[serde(default)]
    pub mesh: MeshConfig,

    #[serde(default)]
    pub runs: RunsConfig,

    #[serde(default)]
    pub artifacts: ArtifactsConfig,

    pub auto_continue: bool,
    pub max_auto_continues: usize,
    pub inject_todo_instructions: bool,
    pub continuation_prompt: Option<String>,
    pub inject_skill_instructions: bool,
    pub skill_instructions: Option<String>,

    pub repl_prelude: Option<String>,
    pub cmd_prelude: Option<String>,
    pub agent_session: Option<String>,

    pub save_session: Option<bool>,
    pub compression_threshold: usize,
    pub compression_keep_last: usize,
    pub compression_model: Option<String>,
    pub compression_safety_valve: f32,
    pub summarization_prompt: Option<String>,
    pub summary_context_prompt: Option<String>,
    pub max_tool_result_chars: Option<usize>,
    pub max_tool_result_chars_by_tool: IndexMap<String, usize>,
    pub max_concurrent_jobs: Option<usize>,
    pub tool_timeout: Option<u64>,
    pub child_sessions: Option<bool>,
    pub prompt_cache_ttl: Option<String>,
    pub log_token_usage: bool,
    pub usage_ledger: bool,
    pub usage_ledger_retention_days: u32,
    pub cache_hit_warn_threshold: f32,

    pub memory: Option<bool>,
    #[serde(alias = "memory_cap_with_tools")]
    pub memory_facts_cap: Option<usize>,
    #[serde(alias = "memory_cap_without_tools")]
    pub memory_drill_cap: Option<usize>,
    pub memory_run_state_ttl_days: Option<u32>,
    pub memory_round_chains: RoundChains,

    pub workspace_instructions: Option<bool>,
    pub workspace_instructions_files: Option<Vec<String>>,

    pub rag_embedding_model: Option<String>,
    pub rag_reranker_model: Option<String>,
    pub rag_top_k: usize,
    pub rag_chunk_size: Option<usize>,
    pub rag_chunk_overlap: Option<usize>,
    pub rag_template: Option<String>,
    pub rag_extractor_model: Option<String>,
    pub rag_extractor_prompt: Option<String>,
    pub rag_graph_hops: usize,

    #[serde(default)]
    pub document_loaders: HashMap<String, String>,

    pub highlight: bool,
    pub raw_markdown: bool,
    pub theme: Option<String>,
    pub tui_chart_height: u16,
    pub tui_chart_hint: bool,
    pub tui_command_hints: bool,
    pub tui_mesh_card_refresh_minutes: u32,
    pub tui_composer_markdown: bool,
    pub auto_expand_thinking: bool,
    pub left_prompt: Option<String>,
    pub right_prompt: Option<String>,

    pub user_agent: Option<String>,
    pub save_shell_history: bool,
    pub sync_models_url: Option<String>,
    pub sync_models_auto: bool,
    pub sync_models_ttl_hours: u64,

    pub clients: Vec<ClientConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model_id: Default::default(),
            temperature: None,
            top_p: None,

            dry_run: false,
            stream: true,
            save: false,
            keybindings: "emacs".into(),
            command_prefix: CommandPrefix::default(),
            ui: None,
            editor: None,
            wrap: None,
            wrap_code: false,
            vault_password_file: None,
            secrets_provider: None,

            function_calling_support: true,
            mapping_tools: Default::default(),
            enabled_tools: None,
            visible_tools: None,

            skills_enabled: true,
            enabled_skills: None,
            visible_skills: None,
            enabled_macros: None,

            mcp_server_support: true,
            mapping_mcp_servers: Default::default(),
            enabled_mcp_servers: None,
            mcp_tools: None,

            hooks: Default::default(),

            mesh: Default::default(),

            runs: RunsConfig::default(),

            artifacts: ArtifactsConfig::default(),

            auto_continue: false,
            max_auto_continues: 10,
            inject_todo_instructions: true,
            continuation_prompt: None,
            inject_skill_instructions: true,
            skill_instructions: None,

            repl_prelude: None,
            cmd_prelude: None,
            agent_session: None,

            save_session: None,
            compression_threshold: 4000,
            compression_keep_last: 0,
            compression_model: None,
            compression_safety_valve: 0.8,
            summarization_prompt: None,
            summary_context_prompt: None,
            max_tool_result_chars: Some(DEFAULT_MAX_TOOL_RESULT_CHARS),
            max_tool_result_chars_by_tool: IndexMap::new(),
            max_concurrent_jobs: None,
            tool_timeout: None,
            child_sessions: None,
            prompt_cache_ttl: None,
            log_token_usage: false,
            usage_ledger: true,
            usage_ledger_retention_days: 30,
            cache_hit_warn_threshold: 0.6,

            memory: None,
            memory_facts_cap: None,
            memory_drill_cap: None,
            memory_run_state_ttl_days: None,
            memory_round_chains: RoundChains::default(),

            workspace_instructions: None,
            workspace_instructions_files: None,

            rag_embedding_model: None,
            rag_reranker_model: None,
            rag_top_k: 5,
            rag_chunk_size: None,
            rag_chunk_overlap: None,
            rag_template: None,
            rag_extractor_model: None,
            rag_extractor_prompt: None,
            rag_graph_hops: 1,

            document_loaders: Default::default(),

            highlight: true,
            raw_markdown: false,
            theme: None,
            tui_chart_height: 12,
            tui_chart_hint: false,
            tui_command_hints: true,
            tui_mesh_card_refresh_minutes: 5,
            tui_composer_markdown: true,
            auto_expand_thinking: false,
            left_prompt: None,
            right_prompt: None,

            user_agent: None,
            save_shell_history: true,
            sync_models_url: None,
            sync_models_auto: true,
            sync_models_ttl_hours: 24,

            clients: vec![],
        }
    }
}

/// The `runs:` block of config.yaml.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RunsConfig {
    pub env: RunsEnvConfig,
    pub notifications: RunNotifications,
}

/// Which background runs file a notice in the full-screen UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunNotifications {
    /// Finished, failed and killed runs, and runs this UI queued.
    #[default]
    All,
    /// Failed and killed runs only.
    Failures,
    Off,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct RunsEnvConfig {
    /// Globs of variable names a run does not keep from its submitter.
    pub exclude: Vec<String>,
}

impl Default for RunsEnvConfig {
    fn default() -> Self {
        Self {
            exclude: [
                "*_TOKEN",
                "*_SECRET",
                "*_KEY",
                "*_API_KEY",
                "*PASSWORD*",
                "*_CREDENTIALS",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

/// The `artifacts:` block of config.yaml.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct ArtifactsConfig {
    /// Whether top-level sessions are offered the `artifact__*` tools.
    pub enabled: bool,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// The top-level session's transcript file, honouring its env override.
pub fn default_messages_file() -> PathBuf {
    match env::var(get_env_name("messages_file")) {
        Ok(value) => PathBuf::from(value),
        Err(_) => paths::cache_dir().join(MESSAGES_FILE_NAME),
    }
}

/// Skip mode never reaches the prompter; it is threaded through because
/// the installers share their conflict path with the prompting modes. The
/// run reads no remembered choices, so a corrupt choices file cannot stop
/// startup.
pub fn install_builtins(prompter: &dyn Prompter) -> Result<()> {
    hooks::sweep_stale_payload_files();
    Functions::install_builtin_global_tools(false)?;
    Agent::install_builtin_agents(InstallMode::Skip, prompter)?;
    Macro::install_macros(false)?;
    Skill::install_builtin_skills(false)?;
    let mut run = ConflictRun::without_memory(NonInteractive::Keep, prompter);
    hooks::install_builtin_hooks(InstallMode::Skip, &mut run)?;
    Role::install_builtin_role_hooks(InstallMode::Skip, &mut run)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AssetCategory {
    Agents,
    Macros,
    Functions,
    Skills,
    Hooks,
    #[value(name = "mcp-config", alias = "mcp_config")]
    McpConfig,
}

impl AssetCategory {
    pub const NAMES: [&'static str; 6] = [
        "agents",
        "macros",
        "functions",
        "skills",
        "hooks",
        "mcp-config",
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agents" => Some(Self::Agents),
            "macros" => Some(Self::Macros),
            "functions" => Some(Self::Functions),
            "skills" => Some(Self::Skills),
            "hooks" => Some(Self::Hooks),
            "mcp-config" | "mcp_config" => Some(Self::McpConfig),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MemoryScope {
    Global,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MigrateScope {
    Global,
    Workspace,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum InstallFilter {
    Agents,
    Roles,
    Skills,
    Macros,
    Functions,
    Hooks,
    #[value(name = "mcp-config", alias = "mcp_config")]
    McpConfig,
}

impl InstallFilter {
    pub const NAMES: [&'static str; 7] = [
        "agents",
        "roles",
        "skills",
        "macros",
        "functions",
        "hooks",
        "mcp-config",
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agents" => Some(Self::Agents),
            "roles" => Some(Self::Roles),
            "skills" => Some(Self::Skills),
            "macros" => Some(Self::Macros),
            "functions" => Some(Self::Functions),
            "hooks" => Some(Self::Hooks),
            "mcp-config" | "mcp_config" => Some(Self::McpConfig),
            _ => None,
        }
    }
}

/// Reinstalls one bundled category over the user's copies. The overwrite
/// is confirmed first unless `assume_yes`; a run with nowhere to ask is
/// refused before anything is written, and `remedy` names what the caller
/// offers instead of the question (the CLI has `--yes`, the REPL nothing).
pub fn install_assets(
    category: AssetCategory,
    prompter: &dyn Prompter,
    assume_yes: bool,
    remedy: &str,
) -> Result<()> {
    let (label, target) = match category {
        AssetCategory::Agents => ("agents", paths::agents_data_dir()),
        AssetCategory::Macros => ("macros", paths::macros_dir()),
        AssetCategory::Functions => ("functions", paths::functions_dir()),
        AssetCategory::Skills => ("skills", paths::skills_dir()),
        AssetCategory::Hooks => ("hooks", paths::hooks_dir()),
        AssetCategory::McpConfig => ("MCP config", paths::mcp_config_file()),
    };

    if !assume_yes && !confirm_asset_overwrite(category, label, &target, prompter, remedy)? {
        println!("Aborted. No files were changed.");
        return Ok(());
    }

    match category {
        AssetCategory::Agents => Agent::install_builtin_agents(InstallMode::Force, prompter)?,
        AssetCategory::Macros => Macro::install_macros(true)?,
        AssetCategory::Functions => Functions::install_builtin_global_tools(true)?,
        AssetCategory::Skills => Skill::install_builtin_skills(true)?,
        AssetCategory::Hooks => {
            let mut run = if assume_yes {
                ConflictRun::forced(ConflictAction::Keep, prompter)
            } else {
                ConflictRun::remembering(
                    ConflictChoiceStore::load()?,
                    RunKind::Install,
                    NonInteractive::Keep,
                    prompter,
                )
            };
            hooks::install_builtin_hooks(InstallMode::Prompt, &mut run)?;
            Role::install_builtin_role_hooks(InstallMode::Prompt, &mut run)?;
            Agent::install_builtin_agent_hooks(InstallMode::Prompt, &mut run)?;
            run.finish()?;
        }
        AssetCategory::McpConfig => Functions::install_mcp_config()?,
    }

    println!("Reinstalled bundled {label} ({})", target.display());

    Ok(())
}

fn confirm_asset_overwrite(
    category: AssetCategory,
    label: &str,
    target: &Path,
    prompter: &dyn Prompter,
    remedy: &str,
) -> Result<bool> {
    crate::prompt::require_human(prompter, format_args!("reinstall bundled {label}"), remedy)?;
    let body = match category {
        AssetCategory::McpConfig => format!(
            "This merges the bundled MCP server template into your configuration \
             at {}. New servers from the bundled template will be added; any \
             MCP servers you have already configured (including custom secret \
             references) are left untouched.",
            target.display()
        ),
        AssetCategory::Hooks => format!(
            "Refreshing bundled hooks installs any missing bundled hook \
             scripts in {}, the roles hooks directory, and each bundled \
             agent's hooks directory. Where a local copy differs from the \
             bundled version you are asked per file whether to keep or \
             replace it. Without a terminal the refresh is refused unless \
             --yes is given, and with --yes every edited hook is kept.",
            target.display()
        ),
        _ => format!(
            "Reinstalling bundled {label} overwrites every bundled {label} in \
             {} with this build's packaged versions. Local changes to bundled \
             {label} will be lost; {label} you created yourself are left \
             untouched.",
            target.display()
        ),
    };
    println!("{} {body}", warning_text("WARNING:"));
    crate::prompt::confirm_with_help(prompter, "Continue?", false, &body)
}

pub fn default_sessions_dir() -> PathBuf {
    match env::var(get_env_name("sessions_dir")) {
        Ok(value) => PathBuf::from(value),
        Err(_) => paths::local_dir(SESSIONS_DIR_NAME),
    }
}

/// Refreshes the models override. With a URL, mirrors a full models.yaml from
/// it; without one, rebuilds the catalog from the live models.dev + OpenRouter
/// APIs merged with the embedded quirks.
pub async fn sync_models(url: Option<&str>, abort_signal: AbortSignal) -> Result<()> {
    let list = match url {
        Some(url) => {
            let content = abortable_run_with_spinner(
                fetch(url),
                "Fetching models.yaml",
                abort_signal,
                UserInterrupt::Owned,
            )
            .await
            .with_context(|| format!("Failed to fetch '{url}'"))?;
            println!("✓ Fetched '{url}'");
            parse_mirrored_models(&content)?
        }
        None => {
            let sources = abortable_run_with_spinner(
                async { Ok(catalog::fetch_sources().await) },
                "Fetching model data",
                abort_signal,
                UserInterrupt::Owned,
            )
            .await?;
            let (list, warnings) = build_refreshed_catalog(&sources)?;
            for warning in &warnings {
                println!("{} {warning}", warning_text("WARNING:"));
            }
            list
        }
    };
    let model_override_path = write_models_override(list)?;
    println!("✓ Updated '{}'", model_override_path.display());
    Ok(())
}

pub async fn sync_models_quiet(url: Option<&str>) -> Result<()> {
    let list = match url {
        Some(url) => {
            let content = fetch(url)
                .await
                .with_context(|| format!("Failed to fetch '{url}'"))?;
            parse_mirrored_models(&content)?
        }
        None => {
            let sources = catalog::fetch_sources().await;
            let (list, warnings) = build_refreshed_catalog(&sources)?;
            for warning in warnings {
                debug!("{warning}");
            }
            list
        }
    };
    write_models_override(list)?;
    Ok(())
}

fn parse_mirrored_models(content: &str) -> Result<Vec<ProviderModels>> {
    serde_yaml::from_str::<Vec<ProviderModels>>(content)
        .with_context(|| "Failed to parse models.yaml")
}

fn build_refreshed_catalog(
    sources: &catalog::FetchedSources,
) -> Result<(Vec<ProviderModels>, Vec<String>)> {
    if sources.modelsdev.is_none() && sources.openrouter.is_none() {
        bail!("Failed to fetch model data from both models.dev and OpenRouter");
    }
    let mut warnings = Vec::new();
    if sources.modelsdev.is_none() {
        warnings.push("Failed to fetch models.dev; continuing with OpenRouter data only".into());
    }
    if sources.openrouter.is_none() {
        warnings.push("Failed to fetch OpenRouter; continuing with models.dev data only".into());
    }

    let mut build = catalog::build_catalog(sources, &catalog::ALL_QUIRKS);
    if !build.degraded.is_empty() {
        warnings.push(format!(
            "No live API data for: {}; keeping their embedded models",
            build.degraded.join(", ")
        ));
    }
    if !build.failed.is_empty() {
        warnings.push(format!(
            "No models resolved for: {}; keeping their embedded models",
            build.failed.join(", ")
        ));
    }

    let embedded = serde_yaml::from_str::<Vec<ProviderModels>>(MODELS_YAML)
        .with_context(|| "Failed to parse the embedded models.yaml")?;
    catalog::backfill_embedded_floor(&mut build, &embedded);

    if build.providers.is_empty() {
        bail!("Model sync produced no providers");
    }

    Ok((build.providers, warnings))
}

fn write_models_override(list: Vec<ProviderModels>) -> Result<PathBuf> {
    let models_override = ModelsOverride {
        version: env!("CARGO_PKG_VERSION").to_string(),
        list,
    };
    let models_override_data = serde_yaml::to_string(&models_override)
        .with_context(|| "Failed to serialize the models override")?;

    let model_override_path = paths::models_override_file();
    ensure_parent_exists(&model_override_path)?;
    // Write through a sibling temp file and rename it over the target so an
    // interrupted write can never leave a truncated override behind. The temp
    // name embeds the pid so concurrent coyote processes (auto-refresh racing
    // a manual --sync-models) never interleave writes into the same file.
    let mut tmp_name = model_override_path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.tmp", process::id()));
    let tmp_path = PathBuf::from(tmp_name);
    fs::write(&tmp_path, models_override_data)
        .with_context(|| format!("Failed to write to '{}'", tmp_path.display()))?;
    if let Err(error) = fs::rename(&tmp_path, &model_override_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error)
            .with_context(|| format!("Failed to write to '{}'", model_override_path.display()));
    }
    Ok(model_override_path)
}

fn models_override_is_stale(loadable: bool, mtime: Option<SystemTime>, ttl_hours: u64) -> bool {
    if !loadable {
        return true;
    }
    let Some(mtime) = mtime else {
        return true;
    };
    match SystemTime::now().duration_since(mtime) {
        Ok(age) => age.as_secs() > ttl_hours.saturating_mul(3600),
        Err(_) => false,
    }
}

pub fn maybe_spawn_models_refresh(app: &AppConfig) {
    if !app.sync_models_auto || app.dry_run {
        return;
    }
    let ttl_hours = app.sync_models_ttl_hours;
    let url = app.sync_models_url.clone();
    tokio::spawn(async move {
        // The loadable probe deserializes the whole override catalog; keep it
        // off the startup path.
        let loadable = paths::local_models_override().is_ok();
        let mtime = fs::metadata(paths::models_override_file())
            .and_then(|metadata| metadata.modified())
            .ok();
        if !models_override_is_stale(loadable, mtime, ttl_hours) {
            return;
        }
        if let Err(err) = sync_models_quiet(url.as_deref()).await {
            debug!("Background models refresh failed: {err}");
        }
    });
}

/// The vault-secret pass over the global config.yaml `content`. A worker profile's
/// `macro` steps use `{{param}}` for task params, so when any step has one the text pass
/// leaves a placeholder with no vault secret as written, and every profile's `macro` is
/// then restored from the original document so no vault value reaches a step. A name is
/// reported missing only when the text pass misses it more often than the steps use it.
/// A name used only in the steps is never looked up, so param names stay off the vault.
/// Everything outside the steps resolves before parsing, exactly as `interpolate_secrets`.
fn interpolate_config_secrets(content: &str, vault: &Vault) -> Result<(String, Vec<String>)> {
    let Ok(mut original) = serde_yaml::from_str::<serde_yaml::Value>(content) else {
        return interpolate_secrets(content, vault);
    };
    let macros: Vec<Option<serde_yaml::Value>> = worker_profiles(&mut original)
        .map(|profile| profile.get("macro").cloned())
        .collect();
    let mut placeholders = false;
    let mut macro_uses = HashMap::new();
    for text in macros
        .iter()
        .flatten()
        .filter_map(serde_yaml::Value::as_sequence)
        .flatten()
        .filter_map(serde_yaml::Value::as_str)
    {
        placeholders |= SECRET_RE.is_match(text)?;
        count_placeholders(text, &mut macro_uses)?;
    }
    if !placeholders {
        return interpolate_secrets(content, vault);
    }
    let mut all_uses = HashMap::new();
    count_placeholders(content, &mut all_uses)?;
    let macro_only: HashSet<String> = macro_uses
        .iter()
        .filter(|(name, uses)| all_uses.get(*name) == Some(*uses))
        .map(|(name, _)| name.clone())
        .collect();
    let (interpolated, reported) =
        interpolate_secrets_leaving(content, vault, &macro_only, |_, line, start| {
            let placeholder = &line[start..];
            let end = placeholder
                .find("}}")
                .map_or(placeholder.len(), |end| end + 2);
            placeholder[..end].to_string()
        })?;
    let missing_secrets = reported
        .into_iter()
        .filter(|name| match macro_uses.get_mut(name) {
            Some(uses) if *uses > 0 => {
                *uses -= 1;
                false
            }
            _ => true,
        })
        .collect();
    let Some(doc) = restore_macros(&interpolated, macros)? else {
        return Ok((interpolated, missing_secrets));
    };
    let parsed = serde_yaml::to_string(&doc).context("Failed to serialize the global config")?;
    Ok((parsed, missing_secrets))
}

/// Counts each name's placeholders in `text`, skipping the comment lines the text pass skips.
fn count_placeholders(text: &str, uses: &mut HashMap<String, usize>) -> Result<()> {
    for line in text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
    {
        for caps in SECRET_RE.captures_iter(line) {
            *uses.entry(caps?[1].trim().to_string()).or_default() += 1;
        }
    }
    Ok(())
}

/// `None` when `interpolated` does not parse; load_from_str then reports the textual
/// result as it would without macros. Profiles that no longer line up with `macros` are
/// an error, since a vault value may then sit in a step.
fn restore_macros(
    interpolated: &str,
    macros: Vec<Option<serde_yaml::Value>>,
) -> Result<Option<serde_yaml::Value>> {
    let Ok(mut doc) = serde_yaml::from_str::<serde_yaml::Value>(interpolated) else {
        return Ok(None);
    };
    let reshaped = || {
        anyhow!(
            "The global config's worker profiles changed shape once secrets were injected. \
             Check that no secret value holds a newline or YAML syntax."
        )
    };
    let profiles: Vec<&mut serde_yaml::Mapping> = worker_profiles(&mut doc).collect();
    if profiles.len() != macros.len() {
        return Err(reshaped());
    }
    for (profile, original) in profiles.into_iter().zip(macros) {
        match (profile.get_mut("macro"), original) {
            (Some(slot), Some(original)) => *slot = original,
            (None, None) => {}
            _ => return Err(reshaped()),
        }
    }
    Ok(Some(doc))
}

fn worker_profiles(doc: &mut serde_yaml::Value) -> impl Iterator<Item = &mut serde_yaml::Mapping> {
    doc.get_mut("mesh")
        .and_then(|mesh| mesh.get_mut("worker"))
        .and_then(|worker| worker.get_mut("profiles"))
        .and_then(serde_yaml::Value::as_sequence_mut)
        .into_iter()
        .flatten()
        .filter_map(serde_yaml::Value::as_mapping_mut)
}

impl Config {
    pub async fn load_with_interpolation(
        skip_interpolation: bool,
        inspection: bool,
    ) -> Result<Self> {
        let config_path = paths::config_file();

        if env::var_os(SANDBOX_ENV_FLAG).is_some() {
            if !config_path.exists() {
                if inspection {
                    return Ok(Self::default());
                }
                create_config_file(&config_path).await?;
            }

            let (config, _) = Self::load_from_file(&config_path)?;
            return Ok(config);
        }

        let (mut config, content) = if !config_path.exists() {
            match env::var(get_env_name("provider"))
                .ok()
                .or_else(|| env::var(get_env_name("platform")).ok())
            {
                Some(v) => (Self::load_dynamic(&v)?, String::new()),
                None => {
                    if inspection {
                        return Ok(Self::default());
                    }
                    // Without a terminal the wizard refuses in the shared
                    // shape before writing anything.
                    create_config_file(&config_path).await?;
                    Self::load_from_file(&config_path)?
                }
            }
        } else {
            Self::load_from_file(&config_path)?
        };

        if skip_interpolation {
            return Ok(config);
        }

        let bootstrap_app = AppConfig {
            vault_password_file: config.vault_password_file.clone(),
            secrets_provider: config.secrets_provider.clone(),
            ..AppConfig::default()
        };
        let vault = Vault::init(&bootstrap_app)?;
        let (parsed_config, missing_secrets) = interpolate_config_secrets(&content, &vault)?;
        if !missing_secrets.is_empty() {
            debug!(
                "Global config references secrets that are missing from the vault: {missing_secrets:?}"
            );
            return Err(anyhow!(formatdoc!(
                "
								Global config file references secrets that are missing from the vault: {:?}
								Please add these secrets to the vault and try again.",
                missing_secrets
            )));
        }
        if !parsed_config.is_empty() {
            debug!("Global config is invalid once secrets are injected: {parsed_config}");
            let new_config = Self::load_from_str(&parsed_config).with_context(|| {
                formatdoc!(
                    "
										Global config is invalid once secrets are injected.
										Double check the secret values and file syntax, then try again.
										"
                )
            })?;
            config = new_config;
        }

        Ok(config)
    }

    pub fn load_from_file(config_path: &Path) -> Result<(Self, String)> {
        let err = || format!("Failed to load config at '{}'", config_path.display());
        let content = read_to_string(config_path).with_context(err)?;
        let config = Self::load_from_str(&content).with_context(err)?;

        Ok((config, content))
    }

    pub fn load_from_str(content: &str) -> Result<Self> {
        if PASSWORD_FILE_SECRET_RE.is_match(content)? {
            bail!("secret injection cannot be done on the vault_password_file property");
        }
        validate_no_template_in_secrets_provider(content)?;

        let mut config: Self = serde_yaml::from_str(content)
            .map_err(|err| {
                let err_msg = err.to_string();
                let err_msg = if err_msg.starts_with(&format!("{CLIENTS_FIELD}: ")) {
                    // location is incorrect, get rid of it
                    err_msg
                        .split_once(" at line")
                        .map(|(v, _)| {
                            format!("{v} (Sorry for being unable to provide an exact location)")
                        })
                        .unwrap_or_else(|| "clients: invalid value".into())
                } else {
                    err_msg
                };
                anyhow!("{err_msg}")
            })
            .with_context(|| "Failed to load config from str")?;

        config.cache_hit_warn_threshold = match config.cache_hit_warn_threshold {
            threshold if threshold.is_nan() => 0.0,
            threshold => threshold.clamp(0.0, 1.0),
        };

        let mut seen = HashSet::new();
        for cc in &config.clients {
            let (name, _, _) = oauth::client_config_info(cc);
            if !seen.insert(name.to_string()) {
                bail!(
                    "Duplicate client name '{name}' in config.yaml. \
                     Client names must be unique across all `clients[]` entries \
                     to avoid OAuth token collisions."
                );
            }
        }

        Ok(config)
    }

    pub fn load_dynamic(model_id: &str) -> Result<Self> {
        let provider = match model_id.split_once(':') {
            Some((v, _)) => v,
            _ => model_id,
        };
        let is_openai_compatible = OPENAI_COMPATIBLE_PROVIDERS
            .into_iter()
            .any(|(name, _)| provider == name);
        let client = if is_openai_compatible {
            json!({ "type": "openai-compatible", "name": provider })
        } else {
            json!({ "type": provider })
        };
        let config = json!({
            "model": model_id.to_string(),
            "save": false,
            "clients": vec![client],
        });
        let config =
            serde_json::from_value(config).with_context(|| "Failed to load config from env")?;
        Ok(config)
    }
}

pub fn load_env_file() -> Result<()> {
    let env_file_path = paths::env_file();
    let contents = match read_to_string(&env_file_path) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    debug!("Use env file '{}'", env_file_path.display());
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            unsafe { env::set_var(key.trim(), value.trim()) };
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkingMode {
    Cmd,
    Repl,
}

impl WorkingMode {
    pub fn is_cmd(&self) -> bool {
        *self == WorkingMode::Cmd
    }
    pub fn is_repl(&self) -> bool {
        *self == WorkingMode::Repl
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsOverride {
    pub version: String,
    pub list: Vec<ProviderModels>,
}

#[derive(Debug, Clone)]
pub struct LastMessage {
    pub input: Input,
    pub output: String,
    pub continuous: bool,
}

impl LastMessage {
    pub fn new(input: Input, output: String) -> Self {
        Self {
            input,
            output,
            continuous: true,
        }
    }

    /// Whether the exchange showed the user a reply. A tool turn can close
    /// with an empty round once the answer went out beside its last tool
    /// call, so the text kept on the tool rounds counts as well.
    pub fn has_reply(&self) -> bool {
        !self.output.is_empty()
            || self.input.tool_calls().as_ref().is_some_and(|calls| {
                !calls.text.is_empty()
                    || calls
                        .tool_results
                        .iter()
                        .any(|result| result.text.as_deref().is_some_and(|text| !text.is_empty()))
            })
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct StateFlags: u32 {
        const ROLE = 1 << 0;
        const SESSION_EMPTY = 1 << 1;
        const SESSION = 1 << 2;
        const RAG = 1 << 3;
        const AGENT = 1 << 4;
        const FUNCTION_CALLING = 1 << 5;
        const AUTO_CONTINUE = 1 << 6;
        const SKILLS_ENABLED = 1 << 7;
    }
}

impl StateFlags {
    /// What the user has entered: a role, session, RAG or agent. The
    /// other flags are capabilities that are on or off regardless.
    pub const CONTEXT: Self = Self::ROLE
        .union(Self::SESSION_EMPTY)
        .union(Self::SESSION)
        .union(Self::RAG)
        .union(Self::AGENT);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssertState {
    True(StateFlags),
    False(StateFlags),
    TrueFalse(StateFlags, StateFlags),
}

impl AssertState {
    pub fn pass() -> Self {
        AssertState::False(StateFlags::empty())
    }

    /// No role, session, RAG or agent is active. Capability flags such as
    /// `FUNCTION_CALLING` describe the config, not the context, and are ignored.
    pub fn bare() -> Self {
        AssertState::False(StateFlags::CONTEXT)
    }

    pub fn assert(self, flags: StateFlags) -> bool {
        match self {
            AssertState::True(true_flags) => true_flags & flags != StateFlags::empty(),
            AssertState::False(false_flags) => false_flags & flags == StateFlags::empty(),
            AssertState::TrueFalse(true_flags, false_flags) => {
                (true_flags & flags != StateFlags::empty())
                    && (false_flags & flags == StateFlags::empty())
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "first-run config wizard; runs before any UI starts"
)]
pub async fn create_config_file(config_path: &Path) -> Result<()> {
    let prompter = crate::prompt::InquirePrompter::new(Arc::default());
    crate::prompt::require_human(
        &prompter,
        format_args!("create the config file at '{}'", config_path.display()),
        ".",
    )?;
    debug_assert!(
        !crate::tui::active(),
        "the first-run wizard draws inquire widgets straight on the terminal and never runs under the UI"
    );
    let ans = Confirm::new("No config file, create a new one?")
        .with_default(true)
        .prompt()?;
    if !ans {
        process::exit(0);
    }

    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        return create_config_file_sandbox(config_path).await;
    }

    let provider_choice = prompt_provider_choice(&prompter)?;
    let mut vault = match &provider_choice {
        None => Vault::default_local(),
        Some(provider) => Vault::from_provider(provider.clone()),
    };
    create_vault_password_file(&mut vault, &prompter, &mut |note| println!("{note}"))?;
    if provider_choice.is_some() {
        vault.validate_round_trip()?;
    }

    let client = Select::new("API Provider (required):", list_client_types()).prompt()?;

    let (model, clients_config) =
        create_client_config(client, None, None, &vault, &prompter).await?;
    let secrets = match &provider_choice {
        None => json!({
            "vault_password_file": vault.local_password_file()?.display().to_string()
        }),
        Some(provider) => {
            let provider = serde_json::to_value(provider)
                .with_context(|| "failed to serialize secrets_provider config")?;
            json!({ "secrets_provider": provider })
        }
    };

    let command_prefix = prompt_command_prefix()?;

    let config_data =
        render_config_template(&model, Some(&secrets), &clients_config, command_prefix)?;
    write_config_file(config_path, &config_data)?;
    crate::repl::mesh::first_run_offer(&prompter, config_path).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "first-run config wizard; runs before any UI starts"
)]
async fn create_config_file_sandbox(config_path: &Path) -> Result<()> {
    let client = Select::new("API Provider (required):", list_client_types()).prompt()?;

    println!(
        "Running in sandbox mode — your API provider credentials are managed by your host Coyote configuration if configured."
    );

    let oai_api_base = OPENAI_COMPATIBLE_PROVIDERS
        .iter()
        .find(|(name, _)| *name == client)
        .map(|(_, url)| *url);

    let mut client_config = if let Some(api_base) = oai_api_base {
        let api_base_str = if api_base.contains('{') {
            Text::new("API Base:")
                .with_placeholder(&format!("e.g. {api_base}"))
                .prompt()?
        } else {
            api_base.to_string()
        };
        json!({
            "type": "openai-compatible",
            "name": client,
            "api_base": api_base_str,
        })
    } else {
        json!({ "type": client })
    };

    if client::client_type_supports_oauth(client) {
        let use_oauth = Confirm::new("Use OAuth authentication instead?")
            .with_default(false)
            .prompt()?;
        if use_oauth {
            client_config["auth"] = "oauth".into();
        }
    }

    let prompter = crate::prompt::InquirePrompter::new(Arc::default());
    let model =
        set_client_models_config(&mut client_config, client, client, None, &prompter).await?;

    let command_prefix = prompt_command_prefix()?;

    let config_data =
        render_config_template(&model, None, &json!([client_config]), command_prefix)?;
    write_config_file(config_path, &config_data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrefixChoice(CommandPrefix);

impl PrefixChoice {
    const ALL: [Self; 3] = [
        Self(CommandPrefix::Dot),
        Self(CommandPrefix::Slash),
        Self(CommandPrefix::Both),
    ];
}

impl std::fmt::Display for PrefixChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            CommandPrefix::Dot => ". (the default: .info)",
            CommandPrefix::Slash => "/ (/info)",
            CommandPrefix::Both => "both (. or /)",
        })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "first-run config wizard; runs before any UI starts"
)]
fn prompt_command_prefix() -> Result<CommandPrefix> {
    command_prefix_from_answer(Select::new("Command prefix:", PrefixChoice::ALL.to_vec()).prompt())
}

/// Esc on this last question keeps the default instead of throwing away the
/// setup already done; Ctrl+C still aborts the wizard.
fn command_prefix_from_answer(
    answer: std::result::Result<PrefixChoice, InquireError>,
) -> Result<CommandPrefix> {
    match answer {
        Ok(choice) => Ok(choice.0),
        Err(InquireError::OperationCanceled) => Ok(CommandPrefix::Dot),
        Err(err) => Err(err.into()),
    }
}

fn render_config_template(
    model: &str,
    secrets: Option<&serde_json::Value>,
    clients: &serde_json::Value,
    command_prefix: CommandPrefix,
) -> Result<String> {
    render_config_template_from(CONFIG_TEMPLATE, model, secrets, clients, command_prefix)
}

fn render_config_template_from(
    template: &str,
    model: &str,
    secrets: Option<&serde_json::Value>,
    clients: &serde_json::Value,
    command_prefix: CommandPrefix,
) -> Result<String> {
    let to_yaml = |value: &serde_json::Value| {
        serde_yaml::to_string(value).with_context(|| "Failed to create config")
    };

    let model_block = to_yaml(&json!({ "model": model }))?;
    let secrets_block = match secrets {
        Some(value) => to_yaml(value)?,
        None => "# Sandbox mode: no vault provider is configured; secrets are provisioned\n\
                 # from the host when the sandbox is created.\n"
            .to_string(),
    };
    let clients_block = to_yaml(&json!({ CLIENTS_FIELD: clients }))?;

    let config = template
        .replace("\r\n", "\n")
        .replacen("__MODEL_BLOCK__\n", &model_block, 1)
        .replacen("__SECRETS_BLOCK__\n", &secrets_block, 1)
        .replacen("__CLIENTS_BLOCK__\n", &clients_block, 1);
    set_command_prefix_line(config, command_prefix)
}

/// Rewrites the value on the template's `command_prefix:` line and pads it
/// so the trailing comment keeps its column, or sits one space after a
/// value that reaches it.
///
/// The template must hold exactly one line starting with `command_prefix: `
/// and that line must end in a `#` comment. `Dot` leaves the template
/// byte-identical. A missing line or comment is an error.
fn set_command_prefix_line(mut config: String, command_prefix: CommandPrefix) -> Result<String> {
    let start = config
        .find("\ncommand_prefix: ")
        .ok_or_else(|| anyhow!("the config template has no `command_prefix:` line"))?
        + 1;
    let end = config[start..]
        .find('\n')
        .map_or(config.len(), |offset| start + offset);
    let comment_column = config[start..end].find('#').ok_or_else(|| {
        anyhow!("the config template's `command_prefix:` line has no trailing comment")
    })?;
    let head = format!("command_prefix: {command_prefix}");
    let width = comment_column.max(head.len() + 1);
    let line = format!("{head:<width$}{}", &config[start + comment_column..end]);
    config.replace_range(start..end, &line);
    Ok(config)
}

fn write_config_file(config_path: &Path, config_data: &str) -> Result<()> {
    ensure_parent_exists(config_path)?;
    fs::write(config_path, config_data)
        .with_context(|| format!("Failed to write to '{}'", config_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::prelude::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(config_path, perms)?;
    }

    println!("✓ Saved the config file to '{}'.\n", config_path.display());

    Ok(())
}

pub(crate) fn ensure_parent_exists(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Failed to write to '{}', No parent path", path.display()))?;
    if !parent.exists() {
        create_dir_all(parent).with_context(|| {
            format!(
                "Failed to write to '{}', Cannot create parent directory",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// The one exec-bit policy for every hook/agent installer: a file is
/// executable iff `Language::from_extension` recognizes its extension.
/// Users may keep non-executable support files in hooks directories, so
/// installers must write plain and then apply this predicate — never
/// blanket-0755.
#[cfg(unix)]
pub(crate) fn set_executable_bit_if_script(path: &Path) -> Result<()> {
    use crate::function::Language;
    use std::os::unix::fs::PermissionsExt;

    let Some(ext) = path.extension().and_then(std::ffi::OsStr::to_str) else {
        return Ok(());
    };
    if Language::from_extension(ext) == Language::Unsupported {
        return Ok(());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_executable_bit_if_script(_path: &Path) -> Result<()> {
    Ok(())
}

fn read_env_value<T>(key: &str) -> Option<Option<T>>
where
    T: std::str::FromStr,
{
    let value = env::var(key).ok()?;
    let value = parse_value(&value).ok()?;
    Some(value)
}

pub(super) fn parse_value<T>(value: &str) -> Result<Option<T>>
where
    T: std::str::FromStr,
{
    let value = if value == "null" {
        None
    } else {
        let value = match value.parse() {
            Ok(value) => value,
            Err(_) => bail!("Invalid value '{}'", value),
        };
        Some(value)
    };
    Ok(value)
}

pub(super) fn csv_to_vec(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

pub(super) fn deserialize_csv_or_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, SeqAccess, Visitor};
    use std::fmt;

    struct CsvOrVec;

    impl<'de> Visitor<'de> for CsvOrVec {
        type Value = Option<Vec<String>>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a comma-separated string, a list of strings, or null")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
            Ok(Some(csv_to_vec(value)))
        }

        fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<Self::Value, E> {
            Ok(Some(csv_to_vec(&value)))
        }

        fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> std::result::Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut vec = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                let trimmed = item.trim().to_string();
                if !trimmed.is_empty() {
                    vec.push(trimmed);
                }
            }
            Ok(Some(vec))
        }
    }

    deserializer.deserialize_option(CsvOrVec)
}

fn read_env_bool(key: &str) -> Option<Option<bool>> {
    let value = env::var(key).ok()?;
    Some(parse_bool(&value))
}

pub(super) fn complete_bool(value: bool) -> Vec<String> {
    vec![(!value).to_string()]
}

pub(super) fn complete_option_bool(value: Option<bool>) -> Vec<String> {
    match value {
        Some(true) => vec!["false".to_string(), "null".to_string()],
        Some(false) => vec!["true".to_string(), "null".to_string()],
        None => vec!["true".to_string(), "false".to_string()],
    }
}

pub(crate) fn map_completion_values<T: ToString>(value: Vec<T>) -> Vec<(String, Option<String>)> {
    value.into_iter().map(|v| (v.to_string(), None)).collect()
}

pub(super) fn format_option_value<T>(value: &Option<T>) -> String
where
    T: std::fmt::Display,
{
    match value {
        Some(value) => value.to_string(),
        None => "null".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_template_documents_tui_mesh_card_refresh_minutes() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\ntui_mesh_card_refresh_minutes: 5 "));
            assert!(text.contains("0 turns the refresh off"));
        }
        assert_eq!(Config::default().tui_mesh_card_refresh_minutes, 5);
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.tui_mesh_card_refresh_minutes, 5);
        let cfg = Config::load_from_str("tui_mesh_card_refresh_minutes: 0\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert_eq!(app.tui_mesh_card_refresh_minutes, 0);
    }

    #[test]
    fn validate_secrets_provider_rejects_template_in_field() {
        let yaml = "\
secrets_provider:
  type: aws_secrets_manager
  aws_profile: '{{AWS_PROFILE}}'
  aws_region: us-east-1
";
        assert!(validate_no_template_in_secrets_provider(yaml).is_err());
    }

    #[test]
    fn validate_secrets_provider_rejects_template_in_local_password_file() {
        let yaml = "\
secrets_provider:
  type: local
  password_file: '{{COYOTE_PASSWORD}}'
";
        assert!(validate_no_template_in_secrets_provider(yaml).is_err());
    }

    #[test]
    fn validate_secrets_provider_accepts_clean_yaml() {
        let yaml = "\
secrets_provider:
  type: aws_secrets_manager
  aws_profile: default
  aws_region: us-east-1
";
        assert!(validate_no_template_in_secrets_provider(yaml).is_ok());
    }

    #[test]
    fn validate_secrets_provider_allows_templates_outside_block() {
        let yaml = "\
secrets_provider:
  type: local
  password_file: ~/.coyote_password
clients:
  - type: openai
    api_key: '{{OPENAI_KEY}}'
";
        assert!(validate_no_template_in_secrets_provider(yaml).is_ok());
    }

    #[test]
    fn validate_secrets_provider_handles_missing_block() {
        let yaml = "\
model: openai:gpt-4
clients:
  - type: openai
    api_key: '{{OPENAI_KEY}}'
";
        assert!(validate_no_template_in_secrets_provider(yaml).is_ok());
    }

    #[test]
    fn config_yaml_parses_mcp_tools() {
        let cfg: Config = serde_yaml::from_str("mcp_tools:\n  github:\n    - get_*\n").unwrap();

        assert_eq!(
            cfg.mcp_tools.as_ref().unwrap().get("github"),
            Some(&vec!["get_*".to_string()])
        );
        assert_eq!(Config::default().mcp_tools, None);
    }

    #[test]
    fn config_defaults_match_expected() {
        let cfg = Config::default();

        assert_eq!(cfg.model_id, "");
        assert_eq!(cfg.temperature, None);
        assert_eq!(cfg.top_p, None);
        assert!(!cfg.dry_run);
        assert!(cfg.stream);
        assert!(!cfg.save);
        assert!(cfg.highlight);
        assert!(cfg.function_calling_support);
        assert!(cfg.mcp_server_support);
        assert_eq!(cfg.compression_threshold, 4000);
        assert!(cfg.compression_model.is_none());
        assert_eq!(cfg.compression_safety_valve, 0.8);
        assert_eq!(cfg.rag_top_k, 5);
        assert!(cfg.save_shell_history);
        assert_eq!(cfg.keybindings, "emacs");
        assert!(cfg.clients.is_empty());
        assert!(cfg.save_session.is_none());
        assert!(cfg.enabled_tools.is_none());
        assert!(cfg.enabled_mcp_servers.is_none());
    }

    #[test]
    fn config_enabled_macros_absent_is_none() {
        let cfg: Config = serde_yaml::from_str("model: provider:test").unwrap();
        assert_eq!(cfg.enabled_macros, None);
    }

    #[test]
    fn config_template_renders_parseable_config() {
        let secrets = json!({ "vault_password_file": "/home/user/.coyote_password" });
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);

        let rendered = render_config_template(
            "openai:gpt-4o",
            Some(&secrets),
            &clients,
            CommandPrefix::Dot,
        )
        .unwrap();

        assert!(!rendered.contains("__MODEL_BLOCK__"));
        assert!(!rendered.contains("__SECRETS_BLOCK__"));
        assert!(!rendered.contains("__CLIENTS_BLOCK__"));

        let cfg = Config::load_from_str(&rendered).unwrap();
        assert_eq!(cfg.model_id, "openai:gpt-4o");
        assert_eq!(
            cfg.vault_password_file,
            Some(PathBuf::from("/home/user/.coyote_password"))
        );
        assert!(cfg.secrets_provider.is_none());
        assert_eq!(cfg.keybindings, "emacs");
        assert_eq!(cfg.command_prefix, CommandPrefix::Dot);
        assert!(cfg.save);
        assert_eq!(cfg.wrap.as_deref(), Some("auto"));
        assert!(cfg.visible_tools.is_none());
        assert!(cfg.mapping_tools.is_empty());
        assert!(cfg.document_loaders.is_empty());
        assert_eq!(cfg.compression_threshold, 4000);
        assert_eq!(cfg.compression_safety_valve, 0.8);
        assert!(cfg.theme.is_none());
        assert_eq!(cfg.clients.len(), 1);
    }

    #[test]
    fn config_template_renders_parseable_sandbox_config() {
        let clients = json!([{ "type": "claude" }]);

        let rendered = render_config_template(
            "claude:claude-sonnet-4-20250514",
            None,
            &clients,
            CommandPrefix::Dot,
        )
        .unwrap();

        assert!(!rendered.contains("__SECRETS_BLOCK__"));

        let cfg = Config::load_from_str(&rendered).unwrap();
        assert_eq!(cfg.model_id, "claude:claude-sonnet-4-20250514");
        assert!(cfg.vault_password_file.is_none());
        assert!(cfg.secrets_provider.is_none());
        assert_eq!(cfg.keybindings, "emacs");
        assert_eq!(cfg.command_prefix, CommandPrefix::Dot);
        assert!(cfg.save);
        assert!(cfg.visible_tools.is_none());
        assert_eq!(cfg.compression_threshold, 4000);
        assert_eq!(cfg.clients.len(), 1);
    }

    #[test]
    fn config_template_renders_with_crlf_line_endings() {
        let crlf_template = CONFIG_TEMPLATE.replace('\n', "\r\n");
        let secrets = json!({ "vault_password_file": "/home/user/.coyote_password" });
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);

        let rendered = render_config_template_from(
            &crlf_template,
            "openai:gpt-4o",
            Some(&secrets),
            &clients,
            CommandPrefix::Dot,
        )
        .unwrap();

        assert!(!rendered.contains("__MODEL_BLOCK__"));
        assert!(!rendered.contains("__SECRETS_BLOCK__"));
        assert!(!rendered.contains("__CLIENTS_BLOCK__"));
        assert!(!rendered.contains('\r'));

        let cfg = Config::load_from_str(&rendered).unwrap();
        assert_eq!(cfg.model_id, "openai:gpt-4o");
        assert_eq!(cfg.clients.len(), 1);
    }

    #[test]
    fn config_template_renders_the_chosen_command_prefix() {
        let template_line = CONFIG_TEMPLATE
            .lines()
            .find(|line| line.starts_with("command_prefix: "))
            .unwrap();
        let comment_column = template_line.find('#').unwrap();
        let comment = &template_line[comment_column..];
        let secrets = json!({ "vault_password_file": "/home/user/.coyote_password" });
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);

        for prefix in [
            CommandPrefix::Dot,
            CommandPrefix::Slash,
            CommandPrefix::Both,
        ] {
            for secrets in [Some(&secrets), None] {
                let rendered =
                    render_config_template("openai:gpt-4o", secrets, &clients, prefix).unwrap();

                let lines: Vec<&str> = rendered
                    .lines()
                    .filter(|line| line.starts_with("command_prefix:"))
                    .collect();
                assert_eq!(lines.len(), 1, "{prefix}: {lines:?}");
                let line = lines[0];
                assert!(line.starts_with(&format!("command_prefix: {prefix} ")));
                assert_eq!(line.find('#'), Some(comment_column), "{line}");
                assert_eq!(&line[comment_column..], comment);

                let cfg = Config::load_from_str(&rendered).unwrap();
                assert_eq!(cfg.command_prefix, prefix);
            }
        }
    }

    #[test]
    fn config_template_render_with_dot_leaves_the_command_prefix_line_untouched() {
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);
        let rendered =
            render_config_template("openai:gpt-4o", None, &clients, CommandPrefix::Dot).unwrap();
        let template_line = CONFIG_TEMPLATE
            .lines()
            .find(|line| line.starts_with("command_prefix: "))
            .unwrap();

        assert!(rendered.lines().any(|line| line == template_line));
    }

    #[test]
    fn config_template_render_fails_without_a_command_prefix_line() {
        let template = CONFIG_TEMPLATE.replace("command_prefix: ", "prefix: ");
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);

        assert!(
            render_config_template_from(
                &template,
                "openai:gpt-4o",
                None,
                &clients,
                CommandPrefix::Dot
            )
            .is_err()
        );
    }

    #[test]
    fn set_command_prefix_line_fails_without_the_line() {
        let err = set_command_prefix_line(
            "model: x\nkeybindings: emacs\n".into(),
            CommandPrefix::Slash,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "the config template has no `command_prefix:` line"
        );
    }

    #[test]
    fn set_command_prefix_line_fails_without_a_trailing_comment() {
        let err = set_command_prefix_line(
            "model: x\ncommand_prefix: dot\nkeybindings: emacs\n".into(),
            CommandPrefix::Slash,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "the config template's `command_prefix:` line has no trailing comment"
        );
    }

    #[test]
    fn set_command_prefix_line_keeps_a_space_before_a_near_comment() {
        let config = set_command_prefix_line(
            "model: x\ncommand_prefix: dot # prefix\n".into(),
            CommandPrefix::Slash,
        )
        .unwrap();

        assert_eq!(config, "model: x\ncommand_prefix: slash # prefix\n");
    }

    #[test]
    fn prefix_choices_cover_every_command_prefix_once() {
        let names: Vec<String> = PrefixChoice::ALL
            .iter()
            .map(|choice| choice.0.to_string())
            .collect();

        assert_eq!(names, CommandPrefix::NAMES);
        for name in CommandPrefix::NAMES {
            let prefix: CommandPrefix = serde_yaml::from_str(name).unwrap();
            assert_eq!(
                PrefixChoice::ALL
                    .iter()
                    .filter(|choice| choice.0 == prefix)
                    .count(),
                1,
                "{name}"
            );
        }
    }

    #[test]
    fn prefix_choice_labels_match_the_wizard_options() {
        assert_eq!(
            PrefixChoice::ALL.map(|choice| choice.to_string()),
            [". (the default: .info)", "/ (/info)", "both (. or /)"]
        );
    }

    #[test]
    fn each_command_prefix_answer_maps_to_its_prefix() {
        for choice in PrefixChoice::ALL {
            assert_eq!(command_prefix_from_answer(Ok(choice)).unwrap(), choice.0);
        }
    }

    #[test]
    fn esc_on_the_command_prefix_question_keeps_the_dot_default() {
        assert_eq!(
            command_prefix_from_answer(Err(InquireError::OperationCanceled)).unwrap(),
            CommandPrefix::Dot
        );
    }

    #[test]
    fn ctrl_c_on_the_command_prefix_question_aborts_the_wizard() {
        let err = command_prefix_from_answer(Err(InquireError::OperationInterrupted)).unwrap_err();

        assert!(matches!(
            err.downcast_ref::<InquireError>(),
            Some(InquireError::OperationInterrupted)
        ));
    }

    #[test]
    fn config_template_does_not_carry_the_per_agent_escalation_timeout_key() {
        // `escalation_timeout` is a per-agent setting; the global template must never grow it.
        assert!(
            !CONFIG_TEMPLATE
                .lines()
                .any(|line| line.trim_start().starts_with("escalation_timeout"))
        );
    }

    #[test]
    fn config_template_documents_keep_last_semantics() {
        assert!(CONFIG_TEMPLATE.contains("Upper bound on the most-recent messages kept verbatim"));
        assert!(CONFIG_TEMPLATE.contains("always starts at a user message"));
        assert!(CONFIG_TEMPLATE.contains("derived token budget"));
        assert!(CONFIG_TEMPLATE.contains("Set at runtime with .set compression_keep_last"));
    }

    #[test]
    fn config_template_documents_prompt_cache_ttl() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\nprompt_cache_ttl: null"));
            assert!(text.contains(
                "Long-lived turns are root and spawned-agent session turns and graph llm node conversations"
            ));
            assert!(text.contains(
                "null = 1h for root sessions, 5m for spawned agents and graph llm nodes"
            ));
            assert!(text.contains("\"5m\" = always 5m, overriding every agent and node setting"));
            assert!(text.contains("One-shot calls"));
        }
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.prompt_cache_ttl, None);
    }

    #[test]
    fn config_default_caps_tool_results_at_25000() {
        assert_eq!(Config::default().max_tool_result_chars, Some(25_000));
        let cfg = Config::load_from_str("model: provider:test\n").unwrap();
        assert_eq!(cfg.max_tool_result_chars, Some(25_000));
        assert!(cfg.max_tool_result_chars_by_tool.is_empty());
    }

    #[test]
    fn config_template_documents_max_tool_result_chars() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\nmax_tool_result_chars: 25000 "));
            assert!(text.contains(" 25000; 0 = no cap"));
            assert!(text.contains("0 = no cap"));
            assert!(text.contains("\nmax_tool_result_chars_by_tool: {} "));
            assert!(text.contains("skill__load is never capped"));
        }
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.max_tool_result_chars, Some(25_000));
        assert!(cfg.max_tool_result_chars_by_tool.is_empty());
        let cfg = Config::load_from_str(
            "max_tool_result_chars_by_tool:\n  execute_command: 60000\n  fs_read: 0\n",
        )
        .unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert_eq!(
            app.max_tool_result_chars_by_tool,
            IndexMap::from([
                ("execute_command".to_string(), 60_000),
                ("fs_read".to_string(), 0)
            ])
        );
    }

    #[test]
    fn config_template_documents_cost_visibility_keys() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\nlog_token_usage: false "));
            assert!(text.contains("\nusage_ledger: true "));
            assert!(text.contains("\nusage_ledger_retention_days: 30 "));
            assert!(text.contains("\ncache_hit_warn_threshold: 0.6 "));
            assert!(text.contains("`loop_guard_exempt_tools: "));
        }
        let cfg = Config::load_from_str(example).unwrap();
        assert!(!cfg.log_token_usage);
        assert!(cfg.usage_ledger);
        assert_eq!(cfg.usage_ledger_retention_days, 30);
        assert!((cfg.cache_hit_warn_threshold - 0.6).abs() < f32::EPSILON);
        assert!(!Config::default().log_token_usage);
        assert!(Config::default().usage_ledger);
        assert_eq!(Config::default().usage_ledger_retention_days, 30);
        assert!((Config::default().cache_hit_warn_threshold - 0.6).abs() < f32::EPSILON);
    }

    #[test]
    fn cache_hit_warn_threshold_is_clamped_to_a_fraction_at_load() {
        for (yaml, expected) in [
            ("cache_hit_warn_threshold: 1.5\n", 1.0),
            ("cache_hit_warn_threshold: -0.2\n", 0.0),
            ("cache_hit_warn_threshold: .nan\n", 0.0),
        ] {
            let cfg = Config::load_from_str(yaml).unwrap();
            assert_eq!(cfg.cache_hit_warn_threshold, expected, "{yaml}");
        }
    }

    #[test]
    fn config_template_documents_tui_chart_height() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\ntui_chart_height: 12 "));
            assert!(text.contains("from 6 to 30. A chart's own `height`"));
        }
        assert_eq!(Config::default().tui_chart_height, 12);
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.tui_chart_height, 12);
        let cfg = Config::load_from_str("tui_chart_height: 20\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert_eq!(app.tui_chart_height, 20);
    }

    #[test]
    fn config_template_documents_tui_chart_hint() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\ntui_chart_hint: false "));
            assert!(text.contains("The REPL and one-shot runs never send it"));
        }
        assert!(!Config::default().tui_chart_hint);
        let cfg = Config::load_from_str(example).unwrap();
        assert!(!cfg.tui_chart_hint);
        let cfg = Config::load_from_str("tui_chart_hint: true\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert!(app.tui_chart_hint);
    }

    #[test]
    fn config_template_documents_tui_command_hints() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\ntui_command_hints: true "));
            assert!(text.contains("The model never sees the tip"));
        }
        assert!(Config::default().tui_command_hints);
        let cfg = Config::load_from_str(example).unwrap();
        assert!(cfg.tui_command_hints);
        let cfg = Config::load_from_str("tui_command_hints: false\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert!(!app.tui_command_hints);
    }

    #[test]
    fn config_template_documents_tui_composer_markdown() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            let text = text.replace("\r\n", "\n");
            assert!(text.contains(
                "\ntui_composer_markdown: true      # Colors the markdown in your draft as you type it in the TUI composer: `code`, **bold**,\n                                 # *italic*, headings, lists, links and ``` code blocks. The marks stay visible, just dimmed. Off when NO_COLOR is set\n"
            ));
        }
        assert!(Config::default().tui_composer_markdown);
        let cfg = Config::load_from_str(example).unwrap();
        assert!(cfg.tui_composer_markdown);
        let cfg = Config::load_from_str("tui_composer_markdown: false\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert!(!app.tui_composer_markdown);
    }

    #[test]
    fn config_template_documents_auto_expand_thinking() {
        let example = include_str!("../../config.example.yaml");
        for text in [CONFIG_TEMPLATE, example] {
            assert!(text.contains("\nauto_expand_thinking: false "));
            assert!(text.contains("folded behind a `Thinking` row"));
        }
        assert!(!Config::default().auto_expand_thinking);
        let cfg = Config::load_from_str(example).unwrap();
        assert!(!cfg.auto_expand_thinking);
        let cfg = Config::load_from_str("auto_expand_thinking: true\n").unwrap();
        let app = AppConfig::from_config_lenient(cfg).unwrap();
        assert!(app.auto_expand_thinking);
    }

    #[test]
    fn config_template_documents_supports_structured_output() {
        let fragment = "#       supports_structured_output: true";
        let example = include_str!("../../config.example.yaml");
        assert!(CONFIG_TEMPLATE.contains(&format!("\n{fragment}")));
        assert!(example.contains(&format!("\n  {fragment}")));
        let documented = |text: &str| {
            let line = text.lines().find(|line| line.contains(fragment)).unwrap();
            assert!(line.is_ascii(), "{line}");
            assert!(!line.contains("TASK-"), "{line}"); // debris-exempt
            line.trim().trim_start_matches('#').trim().to_string()
        };
        assert_eq!(documented(CONFIG_TEMPLATE), documented(example));
    }

    #[test]
    fn config_template_documents_memory_cap_as_enforced() {
        let facts_default = format!("null = {}", memory::DEFAULT_MEMORY_FACTS_CAP);
        let drill_default = format!("null = {}", memory::DEFAULT_MEMORY_DRILL_CAP);
        assert!(CONFIG_TEMPLATE.contains("\nmemory_facts_cap: null"));
        assert!(CONFIG_TEMPLATE.contains("\nmemory_drill_cap: null"));
        assert!(CONFIG_TEMPLATE.contains(&facts_default));
        assert!(CONFIG_TEMPLATE.contains(&drill_default));
        assert!(CONFIG_TEMPLATE.contains("facts first, then the drill-file catalogue"));
        assert!(CONFIG_TEMPLATE.contains("Old key memory_cap_with_tools still loads"));
        assert!(CONFIG_TEMPLATE.contains("the facts section counts against it"));
        assert!(CONFIG_TEMPLATE.contains("Old key memory_cap_without_tools still loads"));
        assert!(!CONFIG_TEMPLATE.contains("\nmemory_cap_with_tools:"));
        assert!(!CONFIG_TEMPLATE.contains("\nmemory_cap_without_tools:"));
        let example = include_str!("../../config.example.yaml");
        assert!(example.contains("\nmemory_facts_cap: null"));
        assert!(example.contains("\nmemory_drill_cap: null"));
        assert!(example.contains(&facts_default));
        assert!(example.contains(&drill_default));
        assert!(example.contains("facts first, then the drill-file catalogue"));
        assert!(example.contains("Old key memory_cap_with_tools still loads"));
        assert!(example.contains("the facts section counts against it"));
        assert!(example.contains("Old key memory_cap_without_tools still loads"));
        assert!(!example.contains("\nmemory_cap_with_tools:"));
        assert!(!example.contains("\nmemory_cap_without_tools:"));
    }

    #[test]
    fn memory_cap_keys_load_under_their_old_and_new_names() {
        let old = "memory_cap_with_tools: 123\nmemory_cap_without_tools: 456\n";
        let cfg = Config::load_from_str(old).unwrap();
        assert_eq!(cfg.memory_facts_cap, Some(123));
        assert_eq!(cfg.memory_drill_cap, Some(456));
        let new = "memory_facts_cap: 123\nmemory_drill_cap: 456\n";
        let cfg = Config::load_from_str(new).unwrap();
        assert_eq!(cfg.memory_facts_cap, Some(123));
        assert_eq!(cfg.memory_drill_cap, Some(456));
    }

    #[test]
    fn config_template_documents_command_prefix() {
        assert!(CONFIG_TEMPLATE.contains("command_prefix: dot"));
        assert!(CONFIG_TEMPLATE.contains("Set at runtime with .set command_prefix"));
    }

    #[test]
    fn config_template_documents_ui() {
        assert!(CONFIG_TEMPLATE.contains(
            "\nui: null                         # Which shell starts for an interactive run. null = the TUI when stdin and stdout are terminals,\n                                 # the REPL otherwise. `tui` or --tui picks the TUI, `repl` or --repl the REPL\n"
        ));
        assert!(CONFIG_TEMPLATE.contains(
            "\neditor: null                     # Specifies the editor used to edit the input buffer or session. (e.g. vim, emacs, nano, hx). Defaults to $VISUAL, then $EDITOR\n"
        ));
        assert!(CONFIG_TEMPLATE.contains(
            "\ntheme: null                      # null = ask the terminal for its background and use the matching built-in theme (dark when\n                                 # the terminal does not answer); `light` or `dark` picks one. COYOTE_THEME is used while theme is null.\n"
        ));
        assert!(!CONFIG_TEMPLATE.to_ascii_lowercase().contains("light_theme"));
        let example = include_str!("../../config.example.yaml");
        for (label, text) in [
            ("config-template.yaml", CONFIG_TEMPLATE),
            ("config.example.yaml", example),
        ] {
            assert!(
                !text.contains("COYOTE_UI"),
                "{label} names COYOTE_UI, which coyote does not read"
            );
            assert!(
                !text.contains("tui_dump_on_exit"),
                "{label} documents tui_dump_on_exit, which coyote no longer reads"
            );
        }
    }

    #[test]
    fn a_config_still_holding_tui_dump_on_exit_loads() {
        let cfg = Config::load_from_str("ui: tui\ntui_dump_on_exit: true\n").unwrap();
        assert_eq!(cfg.ui, Some(UiMode::Tui));
    }

    #[test]
    fn config_template_documents_child_sessions() {
        assert!(CONFIG_TEMPLATE.contains("\nchild_sessions: null"));
        assert!(CONFIG_TEMPLATE.contains("# ---- Child Sessions ----"));
        assert!(CONFIG_TEMPLATE.contains("an agent can never re-enable"));
        // The per-agent knob is read from the SPAWNED agent's own config.
        assert!(CONFIG_TEMPLATE.contains("when spawned as a child it gets no session"));
        assert!(!CONFIG_TEMPLATE.contains("own children out"));
        assert!(CONFIG_TEMPLATE.contains("not settable with .set"));
        assert!(!CONFIG_TEMPLATE.contains(".set child_sessions"));
    }

    #[test]
    fn config_template_and_example_document_runs_and_the_example_still_parses() {
        let example = include_str!("../../config.example.yaml").replace("\r\n", "\n");
        for text in [CONFIG_TEMPLATE, example.as_str()] {
            assert!(text.contains("# ---- Runs ----"));
            assert!(text.contains(
                "\nruns:\n  env:\n    exclude: ['*_TOKEN', '*_SECRET', '*_KEY', '*_API_KEY', '*PASSWORD*', '*_CREDENTIALS']"
            ));
        }
        let cfg = Config::load_from_str(&example).unwrap();
        assert_eq!(cfg.runs, RunsConfig::default());
    }

    #[test]
    fn config_template_and_example_document_artifacts_and_it_defaults_on() {
        let example = include_str!("../../config.example.yaml").replace("\r\n", "\n");
        for text in [CONFIG_TEMPLATE, example.as_str()] {
            assert!(text.contains("# ---- Artifacts ----"));
            assert!(text.contains("\nartifacts:\n  enabled: true "));
        }
        assert!(ArtifactsConfig::default().enabled);
        assert!(Config::load_from_str("{}").unwrap().artifacts.enabled);
        assert!(
            Config::load_from_str("artifacts: {}")
                .unwrap()
                .artifacts
                .enabled
        );
        let off = Config::load_from_str("artifacts:\n  enabled: false\n").unwrap();
        assert!(!off.artifacts.enabled);
        let cfg = Config::load_from_str(&example).unwrap();
        assert_eq!(cfg.artifacts, ArtifactsConfig::default());
    }

    #[test]
    fn runs_env_exclude_defaults_when_unset_and_an_empty_list_keeps_everything() {
        let defaulted = RunsEnvConfig::default().exclude;
        assert_eq!(
            defaulted,
            [
                "*_TOKEN",
                "*_SECRET",
                "*_KEY",
                "*_API_KEY",
                "*PASSWORD*",
                "*_CREDENTIALS"
            ]
        );
        assert_eq!(
            Config::load_from_str("{}").unwrap().runs.env.exclude,
            defaulted
        );
        assert_eq!(
            Config::load_from_str("runs: {}").unwrap().runs.env.exclude,
            defaulted
        );
        let kept = Config::load_from_str("runs:\n  env:\n    exclude: []\n").unwrap();
        assert!(kept.runs.env.exclude.is_empty());
    }

    #[test]
    fn runs_notifications_default_to_all_and_read_each_value() {
        assert_eq!(RunNotifications::default(), RunNotifications::All);
        assert_eq!(
            Config::load_from_str("{}").unwrap().runs.notifications,
            RunNotifications::All
        );
        for (value, wanted) in [
            ("all", RunNotifications::All),
            ("failures", RunNotifications::Failures),
            ("off", RunNotifications::Off),
        ] {
            let cfg = Config::load_from_str(&format!("runs:\n  notifications: {value}\n")).unwrap();
            assert_eq!(cfg.runs.notifications, wanted, "{value}");
        }
        assert!(Config::load_from_str("runs:\n  notifications: some\n").is_err());
    }

    #[test]
    fn config_template_and_example_document_runs_notifications() {
        let example = include_str!("../../config.example.yaml").replace("\r\n", "\n");
        for text in [CONFIG_TEMPLATE, example.as_str()] {
            assert!(
                text.contains("\n  notifications: all # "),
                "runs.notifications is not documented"
            );
        }
    }

    #[test]
    fn config_template_documents_memory_run_state_ttl() {
        assert!(CONFIG_TEMPLATE.contains("\nmemory_run_state_ttl_days: null"));
        assert!(CONFIG_TEMPLATE.contains("null = 14"));
    }

    #[test]
    fn config_template_documents_memory_round_chains() {
        assert!(CONFIG_TEMPLATE.contains("\nmemory_round_chains: supersede"));
        assert!(CONFIG_TEMPLATE.contains("keep leaves them alone"));
        assert!(CONFIG_TEMPLATE.contains(
            "# Either way, a round written below an existing one keeps superseded_by pointing at the round above."
        ));
    }

    #[test]
    fn config_example_parses_with_dot_command_prefix() {
        let example = include_str!("../../config.example.yaml").replace("\r\n", "\n");
        let example = example.as_str();
        assert!(example.contains("command_prefix: dot"));
        assert!(example.contains("\nmemory_round_chains: supersede"));
        assert!(example.contains(
            "\nui: null                         # Which shell starts for an interactive run. null = the TUI when stdin and stdout are terminals,\n                                 # the REPL otherwise. `tui` or --tui picks the TUI, `repl` or --repl the REPL\n"
        ));
        assert!(example.contains(
            "\neditor: null                     # Specifies the editor used to edit the input buffer or session. (e.g. vim, emacs, nano, hx). Defaults to $VISUAL, then $EDITOR\n"
        ));
        assert!(example.contains(
            "\ntheme: null                      # null = ask the terminal for its background and use the matching built-in theme (dark when\n                                 # the terminal does not answer); `light` or `dark` picks one. COYOTE_THEME is used while theme is null.\n"
        ));
        assert!(!example.to_ascii_lowercase().contains("light_theme"));
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.command_prefix, CommandPrefix::Dot);
        assert_eq!(cfg.memory_round_chains, RoundChains::Supersede);
        assert_eq!(cfg.ui, None);
        assert_eq!(cfg.theme, None);
    }

    #[test]
    fn config_example_documents_child_sessions_and_still_parses() {
        let example = include_str!("../../config.example.yaml");
        assert!(example.contains("\nchild_sessions:"));
        assert!(example.contains("when spawned as a child it gets no session"));
        assert!(!example.contains("own children out"));
        let cfg = Config::load_from_str(example).unwrap();
        assert_eq!(cfg.child_sessions, None);
    }

    #[test]
    fn config_agent_example_documents_child_sessions() {
        let example = include_str!("../../config.agent.example.yaml");
        assert!(example.contains("\nchild_sessions:"));
        assert!(example.contains("THIS agent, when spawned as a child"));
        assert!(!example.contains("THIS agent spawns"));
        let cfg: AgentConfig = serde_yaml::from_str(example).unwrap();
        assert_eq!(cfg.child_sessions, None);
    }

    /// The spawn-source phrase every `child_sessions` note shares, so the
    /// three yaml twins cannot drift apart on how a child comes to exist.
    const CHILD_SESSIONS_SPAWN_PHRASE: &str = "`agent__spawn` (or a task queued with \
         `agent__task_create` that names an `agent:`, once it is dispatched)";

    /// Wrapped yaml comment lines joined into one line of prose, so a
    /// phrase reads the same however the note is wrapped.
    fn comment_prose(text: &str) -> String {
        text.lines()
            .map(|line| line.trim_start_matches([' ', '#']).trim_end())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The `# ---- Child Sessions ----` heading through the `child_sessions:`
    /// line, read as LF text so a CRLF checkout compares the same bytes.
    fn child_sessions_block(text: &str) -> String {
        let text = text.replace("\r\n", "\n");
        let start = text
            .find("# ---- Child Sessions ----")
            .expect("child sessions heading");
        let block = &text[start..];
        let key = block
            .find("\nchild_sessions:")
            .expect("child_sessions key after the heading");
        let end = block[key + 1..]
            .find('\n')
            .map_or(block.len(), |offset| key + 1 + offset + 1);
        block[..end].to_string()
    }

    #[test]
    fn config_template_and_example_child_sessions_blocks_are_byte_identical() {
        let example = include_str!("../../config.example.yaml");
        let example_lf = example.replace("\r\n", "\n");
        let block = child_sessions_block(CONFIG_TEMPLATE);
        assert!(block.ends_with("not settable with .set)\n"), "{block}");
        assert_eq!(block, child_sessions_block(example));
        assert_eq!(
            block,
            child_sessions_block(&example_lf.replace('\n', "\r\n")),
            "a CRLF checkout of the example compares as the same block"
        );
        let one_line = comment_prose(&block);
        assert!(one_line.contains(CHILD_SESSIONS_SPAWN_PHRASE), "{one_line}");
    }

    #[test]
    fn every_child_sessions_note_names_the_same_spawn_sources() {
        let agent_example = include_str!("../../config.agent.example.yaml").replace("\r\n", "\n");
        let agent_block = agent_example
            .split("\nchild_sessions:")
            .nth(1)
            .expect("agent example declares child_sessions")
            .split("\n\n")
            .next()
            .unwrap();
        let one_line = comment_prose(agent_block);
        assert!(one_line.contains(CHILD_SESSIONS_SPAWN_PHRASE), "{one_line}");
    }

    #[test]
    fn bundled_explore_agent_runs_without_memory() {
        let config = include_str!("../../assets/agents/explore/config.yaml");
        let cfg: AgentConfig = serde_yaml::from_str(config).unwrap();
        assert_eq!(cfg.memory, Some(false));
    }

    #[test]
    fn config_loads_child_sessions_knob() {
        assert_eq!(Config::default().child_sessions, None);
        let cfg = Config::load_from_str("child_sessions: false").unwrap();
        assert_eq!(cfg.child_sessions, Some(false));
        let cfg = Config::load_from_str("child_sessions: true").unwrap();
        assert_eq!(cfg.child_sessions, Some(true));
        assert_eq!(
            Config::load_from_str("model: openai:gpt-4o")
                .unwrap()
                .child_sessions,
            None
        );
    }

    #[test]
    fn config_template_carries_hooks_block_without_global_hooks() {
        // `global_hooks` is a per-agent whitelist; the global template must never grow it.
        assert!(CONFIG_TEMPLATE.contains("\nhooks:"));
        assert!(!CONFIG_TEMPLATE.contains("global_hooks"));
    }

    const CONFIG_EXAMPLE: &str =
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.yaml"));

    /// The keys of a `mesh:` mapping, a nested block's own keys included as `outer.inner`.
    fn mesh_keys_in(mesh: &serde_yaml::Value) -> HashSet<String> {
        let mut keys = HashSet::new();
        for (key, value) in mesh.as_mapping().expect("mesh: must be a nested mapping") {
            let key = key.as_str().unwrap();
            keys.insert(key.to_string());
            if let Some(nested) = value.as_mapping() {
                keys.extend(
                    nested
                        .keys()
                        .map(|inner| format!("{key}.{}", inner.as_str().unwrap())),
                );
            }
        }
        keys
    }

    fn mesh_keys_of(yaml: &str) -> HashSet<String> {
        let root: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        mesh_keys_in(&root["mesh"])
    }

    #[test]
    fn config_template_and_example_document_every_mesh_key() {
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);
        let rendered =
            render_config_template("openai:gpt-4o", None, &clients, CommandPrefix::Dot).unwrap();

        let serialized = serde_yaml::to_value(MeshConfig::default()).unwrap();
        let struct_keys = mesh_keys_in(&serialized);
        assert!(struct_keys.contains("fetch.max_bytes"));
        assert!(struct_keys.contains("envoy_memory.max_turns"));

        let template_keys = mesh_keys_of(&rendered);
        let example_keys = mesh_keys_of(CONFIG_EXAMPLE);
        for (file, keys) in [
            ("config-template.yaml", &template_keys),
            ("config.example.yaml", &example_keys),
        ] {
            let missing: Vec<_> = struct_keys.difference(keys).collect();
            assert!(missing.is_empty(), "{file} lacks mesh keys {missing:?}");
            let stale: Vec<_> = keys.difference(&struct_keys).collect();
            assert!(
                stale.is_empty(),
                "{file} carries unknown mesh keys {stale:?}"
            );
        }

        let cfg = Config::load_from_str(&rendered).unwrap();
        assert_eq!(cfg.mesh, MeshConfig::default());
    }

    /// The `collision_protection` comment is one text in the template, the example and the
    /// README row, and names the refusal over a record under another user or a people-list
    /// row under one trusted for every session. The template wraps the comment onto
    /// continuation lines whose `#` sits under the key line's; they are read as one text.
    #[test]
    fn the_collision_protection_comment_is_one_text_across_readme_template_and_example() {
        const README: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"));
        fn comment_of(yaml: &str) -> String {
            let lines: Vec<&str> = yaml.lines().collect();
            let at = lines
                .iter()
                .position(|line| line.trim_start().starts_with("collision_protection:"))
                .expect("a collision_protection key");
            let column = lines[at].find('#').expect("a comment on the key's line");
            let continuation = lines[at + 1..].iter().take_while(|line| {
                line.find('#')
                    .is_some_and(|hash| hash == column && line[..hash].trim().is_empty())
            });
            std::iter::once(&lines[at])
                .chain(continuation)
                .map(|line| {
                    let (_, comment) = line.split_once('#').expect("a `#` on every line");
                    comment.trim()
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
        let template = comment_of(CONFIG_TEMPLATE);
        let example = comment_of(CONFIG_EXAMPLE);
        assert_eq!(template, example, "the template and the example disagree");
        assert!(
            template.contains(
                "recorded under another user, or heard in the people list under one trusted \
                 for every session"
            ),
            "the comment lacks the collision clause: {template:?}"
        );
        let row = README
            .lines()
            .find(|line| line.starts_with("| `mesh.collision_protection`"))
            .expect("the README has a mesh.collision_protection row");
        assert!(
            row.contains(&template),
            "the README row does not say the template's comment {template:?}: {row:?}"
        );
    }

    #[test]
    fn config_example_loads_with_the_config_loader() {
        let example = Config::load_from_str(CONFIG_EXAMPLE).unwrap();
        assert!(!example.mesh.enabled);
        assert_eq!(example.mesh.rnsd, mesh_config::MeshRnsd::default());
    }

    #[test]
    fn config_template_renders_with_empty_hooks() {
        let clients = json!([{ "type": "openai", "api_key": "sk-test" }]);

        let rendered =
            render_config_template("openai:gpt-4o", None, &clients, CommandPrefix::Dot).unwrap();

        assert!(rendered.contains("\nhooks:"));
        assert!(!rendered.contains("global_hooks"));

        let cfg = Config::load_from_str(&rendered).unwrap();
        assert!(cfg.hooks.is_empty());
    }

    #[test]
    fn config_parses_hooks_map_preserving_order() {
        let yaml = "\
hooks:
  tool.started:
    - name: notify
      command: ./hooks/notify.sh
    - name: audit
      command: ./hooks/audit.sh
  turn.completed:
    - name: webhook
      command: curl -s https://example.com/hook
";
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(
            cfg.hooks.keys().collect::<Vec<_>>(),
            vec!["tool.started", "turn.completed"]
        );
        assert_eq!(cfg.hooks["tool.started"].len(), 2);
        assert_eq!(cfg.hooks["tool.started"][0].name, "notify");
        assert_eq!(cfg.hooks["tool.started"][0].command, "./hooks/notify.sh");
        assert_eq!(cfg.hooks["turn.completed"][0].name, "webhook");
    }

    #[test]
    fn config_without_hooks_parses_unchanged() {
        let cfg: Config = serde_yaml::from_str("model: openai:gpt-4o").unwrap();

        assert!(cfg.hooks.is_empty());
        assert_eq!(cfg.model_id, "openai:gpt-4o");
    }

    #[test]
    fn config_enabled_macros_empty_string_is_some_empty() {
        let cfg: Config = serde_yaml::from_str("enabled_macros: \"\"").unwrap();

        assert_eq!(cfg.enabled_macros, Some(vec![]));
    }

    #[test]
    fn config_enabled_macros_csv_string() {
        let cfg: Config = serde_yaml::from_str("enabled_macros: \"a, b\"").unwrap();

        assert_eq!(
            cfg.enabled_macros,
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn config_enabled_macros_list() {
        let cfg: Config = serde_yaml::from_str("enabled_macros:\n  - a\n  - b").unwrap();

        assert_eq!(
            cfg.enabled_macros,
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn config_enabled_macros_null_is_none() {
        let cfg: Config = serde_yaml::from_str("enabled_macros: null").unwrap();

        assert_eq!(cfg.enabled_macros, None);
    }

    #[test]
    fn assert_state_pass_always_true() {
        let pass = AssertState::pass();

        assert!(pass.assert(StateFlags::empty()));
        assert!(pass.assert(StateFlags::ROLE));
        assert!(pass.assert(StateFlags::SESSION | StateFlags::AGENT));
        assert!(pass.assert(StateFlags::all()));
    }

    #[test]
    fn assert_state_bare_rejects_any_context() {
        let bare = AssertState::bare();

        assert!(bare.assert(StateFlags::empty()));
        for flag in [
            StateFlags::ROLE,
            StateFlags::SESSION_EMPTY,
            StateFlags::SESSION,
            StateFlags::AGENT,
            StateFlags::RAG,
        ] {
            assert!(!bare.assert(flag), "{flag:?}");
        }
    }

    #[test]
    fn assert_state_bare_ignores_capability_flags() {
        let bare = AssertState::bare();
        let capabilities =
            StateFlags::FUNCTION_CALLING | StateFlags::AUTO_CONTINUE | StateFlags::SKILLS_ENABLED;

        assert!(bare.assert(capabilities));
        for flag in [
            StateFlags::ROLE,
            StateFlags::SESSION,
            StateFlags::AGENT,
            StateFlags::RAG,
        ] {
            assert!(!bare.assert(capabilities | flag), "{flag:?}");
        }
    }

    /// A new flag must be classed as context or capability, or `bare()`
    /// silently ignores it.
    #[test]
    fn assert_state_flags_split_into_context_and_capabilities() {
        let capabilities =
            StateFlags::FUNCTION_CALLING | StateFlags::AUTO_CONTINUE | StateFlags::SKILLS_ENABLED;

        assert_eq!(StateFlags::CONTEXT | capabilities, StateFlags::all());
        assert!(StateFlags::CONTEXT.intersection(capabilities).is_empty());
    }

    #[test]
    fn assert_state_true_requires_flag_present() {
        let state = AssertState::True(StateFlags::ROLE);

        assert!(state.assert(StateFlags::ROLE));
        assert!(state.assert(StateFlags::ROLE | StateFlags::SESSION));
        assert!(!state.assert(StateFlags::empty()));
        assert!(!state.assert(StateFlags::SESSION));
    }

    #[test]
    fn assert_state_true_with_multiple_flags_any_match() {
        let state = AssertState::True(StateFlags::SESSION_EMPTY | StateFlags::SESSION);

        assert!(state.assert(StateFlags::SESSION_EMPTY));
        assert!(state.assert(StateFlags::SESSION));
        assert!(state.assert(StateFlags::SESSION | StateFlags::ROLE));
        assert!(!state.assert(StateFlags::ROLE));
        assert!(!state.assert(StateFlags::empty()));
    }

    #[test]
    fn assert_state_false_requires_flag_absent() {
        let state = AssertState::False(StateFlags::AGENT);

        assert!(state.assert(StateFlags::empty()));
        assert!(state.assert(StateFlags::ROLE));
        assert!(!state.assert(StateFlags::AGENT));
        assert!(!state.assert(StateFlags::AGENT | StateFlags::ROLE));
    }

    #[test]
    fn assert_state_false_with_multiple_flags() {
        let state = AssertState::False(StateFlags::SESSION | StateFlags::AGENT);

        assert!(state.assert(StateFlags::empty()));
        assert!(state.assert(StateFlags::ROLE));
        assert!(!state.assert(StateFlags::SESSION));
        assert!(!state.assert(StateFlags::AGENT));
        assert!(!state.assert(StateFlags::SESSION | StateFlags::AGENT));
    }

    #[test]
    fn assert_state_truefalse_requires_true_present_and_false_absent() {
        let state = AssertState::TrueFalse(StateFlags::ROLE, StateFlags::SESSION);

        assert!(state.assert(StateFlags::ROLE));
        assert!(state.assert(StateFlags::ROLE | StateFlags::RAG));
        assert!(!state.assert(StateFlags::empty()));
        assert!(!state.assert(StateFlags::SESSION));
        assert!(!state.assert(StateFlags::ROLE | StateFlags::SESSION));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_config_load_no_interpolation() {
        use std::fs;
        use std::time;

        let unique = SystemTime::now()
            .duration_since(time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = env::temp_dir().join(format!("coyote-sandbox-cfg-{unique}"));
        create_dir_all(&tmp_dir).unwrap();
        let config_path = tmp_dir.join("config.yaml");

        fs::write(
            &config_path,
            "model: claude:claude-3-5-haiku\nclients:\n  - type: claude\n    api_key: '{{ANTHROPIC_API_KEY}}'\n",
        )
        .unwrap();

        let config_env = get_env_name("config_file");
        let prev_config = env::var_os(&config_env);
        let prev_sandbox = env::var_os(SANDBOX_ENV_FLAG);

        unsafe {
            env::set_var(&config_env, &config_path);
            env::set_var(SANDBOX_ENV_FLAG, "1");
        }

        let result = Config::load_with_interpolation(false, false).await;
        let (_, raw) = Config::load_from_file(&config_path).unwrap();

        unsafe {
            match prev_config {
                Some(v) => env::set_var(&config_env, v),
                None => env::remove_var(&config_env),
            }
            match prev_sandbox {
                Some(v) => env::set_var(SANDBOX_ENV_FLAG, v),
                None => env::remove_var(SANDBOX_ENV_FLAG),
            }
        }
        let _ = fs::remove_dir_all(&tmp_dir);

        result.expect(
            "load_with_interpolation should succeed in sandbox mode with placeholder values",
        );
        assert!(
            raw.contains("{{ANTHROPIC_API_KEY}}"),
            "placeholder should be preserved as a literal string in sandbox mode"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn info_flag_with_missing_config_skips_wizard_and_writes_nothing() {
        let guard = TestConfigDirGuard::new("info-bypass");
        let _config_file = crate::testing::EnvVarGuard::unset(get_env_name("config_file"));
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let _provider = crate::testing::EnvVarGuard::unset(get_env_name("provider"));
        let _platform = crate::testing::EnvVarGuard::unset(get_env_name("platform"));

        let result = Config::load_with_interpolation(true, true).await;

        let leftover: Vec<_> = read_dir(&guard.path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        result.expect("inspection flags must load a default config without a config file");
        assert!(
            leftover.is_empty(),
            "inspection flags must not write anything: {leftover:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_info_flag_with_missing_config_writes_nothing() {
        let unique = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = env::temp_dir().join(format!("coyote-sandbox-info-bypass-{unique}"));
        create_dir_all(&tmp_dir).unwrap();
        let config_path = tmp_dir.join("config.yaml");
        let _config_file =
            crate::testing::EnvVarGuard::set(get_env_name("config_file"), &config_path);
        let _sandbox = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");

        let result = Config::load_with_interpolation(true, true).await;

        let created = config_path.exists();
        let _ = fs::remove_dir_all(&tmp_dir);
        result.expect("inspection flags must load a default config in sandbox mode too");
        assert!(
            !created,
            "inspection flags must not create the sandbox config file"
        );
    }

    #[test]
    fn unloadable_override_is_stale() {
        assert!(models_override_is_stale(false, Some(SystemTime::now()), 24));
        assert!(models_override_is_stale(false, None, 24));
    }

    #[test]
    fn unreadable_mtime_is_stale() {
        assert!(models_override_is_stale(true, None, 24));
    }

    #[test]
    fn fresh_loadable_override_is_not_stale() {
        assert!(!models_override_is_stale(true, Some(SystemTime::now()), 24));
    }

    #[test]
    fn ttl_boundary_controls_staleness() {
        let ttl_hours = 24;
        let ttl = std::time::Duration::from_secs(ttl_hours * 3600);
        let margin = std::time::Duration::from_secs(300);
        let just_fresh = SystemTime::now() - (ttl - margin);
        let just_stale = SystemTime::now() - (ttl + margin);

        assert!(!models_override_is_stale(true, Some(just_fresh), ttl_hours));
        assert!(models_override_is_stale(true, Some(just_stale), ttl_hours));
    }

    #[test]
    fn future_mtime_is_not_stale() {
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);

        assert!(!models_override_is_stale(true, Some(future), 24));
    }

    #[test]
    #[serial_test::serial]
    fn models_override_loading_and_atomic_write() {
        use std::fs;

        let _guard = TestConfigDirGuard::new("models-override");

        let path = paths::models_override_file();
        let entry = || ProviderModels {
            provider: "openai".into(),
            oauth: None,
            models: vec![client::ModelData::new("gpt-test")],
        };

        // Missing override is unloadable.
        assert!(paths::local_models_override().is_err());

        // Corrupt override is unloadable.
        fs::write(&path, "not: [valid").unwrap();
        assert!(paths::local_models_override().is_err());

        // Version-mismatched override is unloadable.
        let mismatched = ModelsOverride {
            version: "0.0.0".into(),
            list: vec![entry()],
        };
        fs::write(&path, serde_yaml::to_string(&mismatched).unwrap()).unwrap();
        assert!(paths::local_models_override().is_err());

        // write_models_override goes through the sibling temp file and
        // leaves a loadable override behind.
        let written = write_models_override(vec![entry()]).unwrap();
        assert_eq!(written, path);
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(format!(".{}.tmp", process::id()));
        assert!(!PathBuf::from(tmp_name).exists());
        let loaded = paths::local_models_override().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].provider, "openai");
    }

    use crate::testing::TestConfigDirGuard;

    #[test]
    #[serial_test::serial]
    fn install_assets_hooks_shares_one_run_across_all_three_locations() {
        use crate::config::conflict::prompt_script;

        let _guard = TestConfigDirGuard::new("hooks-three-locations");
        let notify = paths::hooks_dir().join("notify.sh");
        let role_dir = paths::roles_dir().join("hooks");
        let agent_dir = paths::agents_data_dir().join("probe").join("hooks");
        let shipped = vec![("hook.sh".to_string(), "shipped\n".to_string())];

        // Drives the exact three installers `install_assets(Hooks)` runs,
        // threading one run through all of them.
        let refresh = |run: &mut ConflictRun<'static>| {
            hooks::install_builtin_hooks(InstallMode::Prompt, run).unwrap();
            role::install_and_reconcile_role_hooks(&role_dir, &shipped, InstallMode::Prompt, run)
                .unwrap();
            agent::install_and_reconcile_agent_hooks("probe", &shipped, InstallMode::Prompt, run)
                .unwrap();
        };
        let new_run =
            || ConflictRun::without_memory(NonInteractive::Keep, &prompt_script::Scripted);
        let modify_all = || {
            fs::write(&notify, "local global").unwrap();
            fs::write(role_dir.join("hook.sh"), "local role").unwrap();
            fs::write(agent_dir.join("hook.sh"), "local agent").unwrap();
        };

        let script = prompt_script::install(&[]);
        refresh(&mut new_run());
        assert_eq!(
            prompt_script::prompts_asked(),
            0,
            "a clean install asks nothing"
        );
        drop(script);

        // One replace-all at the first (global) conflict must silently
        // replace the role and agent conflicts too.
        modify_all();
        let script = prompt_script::install(&["replace-all"]);
        refresh(&mut new_run());
        assert_eq!(prompt_script::prompts_asked(), 1);
        assert!(
            read_to_string(&notify)
                .unwrap()
                .starts_with("#!/usr/bin/env bash")
        );
        assert_eq!(
            read_to_string(role_dir.join("hook.sh")).unwrap(),
            "shipped\n"
        );
        assert_eq!(
            read_to_string(agent_dir.join("hook.sh")).unwrap(),
            "shipped\n"
        );
        drop(script);

        // And one keep-all must keep every location's local edit.
        modify_all();
        let script = prompt_script::install(&["keep-all"]);
        refresh(&mut new_run());
        assert_eq!(prompt_script::prompts_asked(), 1);
        assert_eq!(read_to_string(&notify).unwrap(), "local global");
        assert_eq!(
            read_to_string(role_dir.join("hook.sh")).unwrap(),
            "local role"
        );
        assert_eq!(
            read_to_string(agent_dir.join("hook.sh")).unwrap(),
            "local agent"
        );
        drop(script);
    }

    #[test]
    #[serial_test::serial]
    fn install_builtins_never_prompts_and_keeps_local_hook_edits() {
        use crate::config::conflict::prompt_script;

        let _guard = TestConfigDirGuard::new("install-builtins-startup");
        install_builtins(&prompt_script::Scripted).unwrap();
        let notify = paths::hooks_dir().join("notify.sh");
        fs::write(&notify, "# local edit").unwrap();

        // A forced terminal with no scripted answers: any prompt would panic
        // and the counter would move.
        let script = prompt_script::install(&[]);
        install_builtins(&prompt_script::Scripted).unwrap();
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(read_to_string(&notify).unwrap(), "# local edit");
        drop(script);

        let _script = prompt_script::install_non_interactive();
        install_builtins(&prompt_script::Scripted).unwrap();
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(read_to_string(&notify).unwrap(), "# local edit");
    }

    #[test]
    #[serial_test::serial]
    fn install_builtins_never_reads_the_choices_file() {
        use crate::config::conflict::prompt_script;

        let _guard = TestConfigDirGuard::new("install-builtins-corrupt-choices");
        let _script = prompt_script::install(&[]);
        fs::write(
            paths::conflict_choices_file(),
            "conflicts:\n  - not a map\n",
        )
        .unwrap();

        install_builtins(&prompt_script::Scripted).unwrap();

        assert!(paths::hooks_dir().join("notify.sh").is_file());
    }

    #[test]
    #[serial_test::serial]
    fn a_hooks_reinstall_remembers_its_answer_for_the_next_one() {
        use crate::config::bundles::hash_bytes;
        use crate::config::conflict::prompt_script;
        use crate::prompt::{PromptAnswer, ScriptedPrompter};

        let _guard = TestConfigDirGuard::new("install-builtins-hooks-memory");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        install_builtins(&prompt_script::Scripted).unwrap();
        let notify = paths::hooks_dir().join("notify.sh");
        fs::write(&notify, "# local edit").unwrap();

        let first = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Selected("keep".into()),
        ]);
        install_assets(AssetCategory::Hooks, &first, false, ".").unwrap();
        let remembered = ConflictChoiceStore::load()
            .unwrap()
            .conflict("hooks/notify.sh")
            .cloned()
            .unwrap();
        assert_eq!(remembered.choice, ConflictAction::Keep);
        assert_eq!(remembered.sha256, hash_bytes(b"# local edit"));

        let second = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Selected("use previous choices".into()),
        ]);
        install_assets(AssetCategory::Hooks, &second, false, ".").unwrap();

        let requests = second.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].question,
            "You chose before for some of the files in this install \
             (first: hooks/notify.sh). Use your previous choices?"
        );
        assert_eq!(read_to_string(&notify).unwrap(), "# local edit");
    }

    /// `--install-builtins hooks --yes` on a terminal starts the hook
    /// installers in keep-all mode: no conflict menu, local edits kept.
    #[test]
    #[serial_test::serial]
    fn with_yes_a_hooks_reinstall_asks_nothing_and_keeps_a_local_edit() {
        use crate::config::conflict::prompt_script;
        use crate::prompt::ScriptedPrompter;

        let _guard = TestConfigDirGuard::new("install-builtins-hooks-yes");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        install_builtins(&prompt_script::Scripted).unwrap();
        let notify = paths::hooks_dir().join("notify.sh");
        fs::write(&notify, "# local edit").unwrap();

        let _script = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::refusing();

        install_assets(AssetCategory::Hooks, &prompter, true, ".").unwrap();

        assert!(prompter.requests().is_empty());
        assert_eq!(read_to_string(&notify).unwrap(), "# local edit");
        assert!(!paths::conflict_choices_file().exists());
    }

    /// Under the full-screen UI the overwrite warning is followed by a
    /// Confirm through the prompter, defaulting to no, instead of a raw
    /// keypress read.
    #[test]
    #[serial_test::serial]
    fn confirm_asset_overwrite_under_the_tui_asks_through_the_prompter() {
        use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};

        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);

        let proceed = confirm_asset_overwrite(
            AssetCategory::Macros,
            "macros",
            Path::new("/tmp/coyote-macros"),
            &prompter,
            ".",
        )
        .unwrap();

        assert!(proceed);
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Confirm);
        assert_eq!(requests[0].question, "Continue?");
        assert_eq!(requests[0].default, Some(json!(false)));
        assert_eq!(
            requests[0].help.as_deref(),
            Some(
                "Reinstalling bundled macros overwrites every bundled macros in \
                 /tmp/coyote-macros with this build's packaged versions. Local changes to bundled \
                 macros will be lost; macros you created yourself are left \
                 untouched."
            )
        );

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);
        let proceed = confirm_asset_overwrite(
            AssetCategory::Hooks,
            "hooks",
            Path::new("/tmp/coyote-hooks"),
            &prompter,
            ".",
        )
        .unwrap();
        assert!(!proceed);
    }

    #[test]
    #[serial_test::serial]
    fn without_a_terminal_a_builtin_reinstall_is_refused_and_writes_nothing() {
        use crate::config::conflict::prompt_script;
        use crate::prompt::ScriptedPrompter;

        let _guard = TestConfigDirGuard::new("install-builtins-no-tty");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();

        let err =
            install_assets(AssetCategory::Macros, &prompter, false, " or pass --yes.").unwrap_err();

        assert!(
            err.to_string().starts_with(
                "Refusing to reinstall bundled macros non-interactively. \
                 Re-run in a terminal or pass --yes."
            ),
            "{err}"
        );
        assert!(prompter.requests().is_empty());
        assert!(!paths::macros_dir().exists());
    }

    #[test]
    #[serial_test::serial]
    fn with_yes_a_macros_reinstall_asks_nothing_and_overwrites_a_local_edit() {
        use crate::config::conflict::prompt_script;
        use crate::prompt::ScriptedPrompter;

        let _guard = TestConfigDirGuard::new("install-builtins-yes");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();
        let edited = paths::macros_dir().join("record-miss.yaml");
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(&edited, "name: local-edit\n").unwrap();

        install_assets(AssetCategory::Macros, &prompter, true, " or pass --yes.").unwrap();

        assert!(prompter.requests().is_empty());
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            include_str!("../../assets/macros/record-miss.yaml"),
            "the local edit survived a --yes macros reinstall"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn without_a_terminal_create_config_file_refuses_before_writing() {
        use crate::config::conflict::prompt_script;

        let _guard = TestConfigDirGuard::new("create-config-no-tty");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let config_path = _guard.path.join("config.yaml");

        let err = create_config_file(&config_path).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Refusing to create the config file at '{}' non-interactively. \
                 Re-run in a terminal.",
                config_path.display()
            )
        );
        assert!(!config_path.exists());
        assert_eq!(fs::read_dir(&_guard.path).unwrap().count(), 0);
    }
}
