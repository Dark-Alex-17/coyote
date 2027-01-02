use crate::client::{ClientConfig, Model, ModelType, list_models};
use crate::hooks::HooksMap;
use crate::render::{MarkdownRender, RenderOptions};
use crate::utils::{IS_STDOUT_TERMINAL, NO_COLOR, decode_bin, drain_stale_tty_input, get_env_name};

use super::{ArtifactsConfig, CommandPrefix, MeshConfig, RoundChains, RunsConfig, UiMode, paths};
use anyhow::{Context, Result, anyhow, bail};
use gman::providers::SupportedProvider;
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::LazyLock;
use syntect::highlighting::{Theme, ThemeSet};
use terminal_colorsaurus::{ColorScheme, QueryOptions, color_scheme};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(rename(serialize = "model", deserialize = "model"))]
    #[serde(default)]
    pub model_id: String,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub reasoning_effort: Option<String>,

    pub dry_run: bool,
    pub stream: bool,
    pub save: bool,
    pub keybindings: String,
    pub command_prefix: CommandPrefix,
    pub ui: Option<UiMode>,
    pub editor: Option<String>,
    pub wrap: Option<String>,
    pub wrap_code: bool,
    pub(crate) vault_password_file: Option<PathBuf>,
    pub(crate) secrets_provider: Option<SupportedProvider>,

    pub function_calling_support: bool,
    pub mapping_tools: IndexMap<String, String>,
    #[serde(default, deserialize_with = "super::deserialize_csv_or_vec")]
    pub enabled_tools: Option<Vec<String>>,
    pub visible_tools: Option<Vec<String>>,

    pub skills_enabled: bool,
    #[serde(default, deserialize_with = "super::deserialize_csv_or_vec")]
    pub enabled_skills: Option<Vec<String>>,
    pub visible_skills: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::deserialize_csv_or_vec")]
    pub enabled_macros: Option<Vec<String>>,

    pub mcp_server_support: bool,
    pub mapping_mcp_servers: IndexMap<String, String>,
    #[serde(default, deserialize_with = "super::deserialize_csv_or_vec")]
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
    pub no_workspace_mcp: bool,
    pub no_workspace_macros: bool,
    pub sync_models_url: Option<String>,
    pub sync_models_auto: bool,
    pub sync_models_ttl_hours: u64,

    pub clients: Vec<ClientConfig>,
}

/// The builtin themes, decoded once per process; `render_options` runs
/// at startup and again for each UI that builds a renderer.
static DARK_THEME: LazyLock<Result<Theme, String>> =
    LazyLock::new(|| decode_bin(super::DARK_THEME).map_err(|err| format!("{err:#}")));
static LIGHT_THEME: LazyLock<Result<Theme, String>> =
    LazyLock::new(|| decode_bin(super::LIGHT_THEME).map_err(|err| format!("{err:#}")));

fn builtin_theme(theme: &'static LazyLock<Result<Theme, String>>) -> Result<Theme> {
    LazyLock::force(theme).clone().map_err(|err| anyhow!(err))
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            model_id: Default::default(),
            temperature: None,
            top_p: None,
            reasoning_effort: None,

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

            runs: Default::default(),

            artifacts: Default::default(),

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
            max_tool_result_chars: None,
            max_tool_result_chars_by_tool: IndexMap::new(),
            max_concurrent_jobs: None,
            tool_timeout: None,
            child_sessions: None,
            prompt_cache_ttl: None,
            log_token_usage: false,
            // Unit tests build contexts from this default; they must never append to the
            // developer's real ledger under the unpinned cache dir.
            usage_ledger: cfg!(not(test)),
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
            no_workspace_mcp: false,
            no_workspace_macros: false,
            sync_models_url: None,
            sync_models_auto: true,
            sync_models_ttl_hours: 24,

            clients: vec![],
        }
    }
}

impl AppConfig {
    pub fn from_config(config: super::Config) -> Result<Self> {
        Self::from_config_impl(config, true)
    }

    /// Like [`Self::from_config`], but tolerates a config with no resolvable
    /// model: `model_id` stays empty instead of failing with "No available
    /// model". For inspection readouts (--info, --list-*, --mcp-list,
    /// --list-secrets), which render model fields as absent/default.
    pub fn from_config_lenient(config: super::Config) -> Result<Self> {
        Self::from_config_impl(config, false)
    }

    fn from_config_impl(config: super::Config, require_model: bool) -> Result<Self> {
        let mut app_config = Self {
            model_id: config.model_id,
            temperature: config.temperature,
            top_p: config.top_p,
            reasoning_effort: None,

            dry_run: config.dry_run,
            stream: config.stream,
            save: config.save,
            keybindings: config.keybindings,
            command_prefix: config.command_prefix,
            ui: config.ui,
            editor: config.editor,
            wrap: config.wrap,
            wrap_code: config.wrap_code,
            vault_password_file: config.vault_password_file,
            secrets_provider: config.secrets_provider,

            function_calling_support: config.function_calling_support,
            mapping_tools: config.mapping_tools,
            enabled_tools: config.enabled_tools,
            visible_tools: config.visible_tools,

            skills_enabled: config.skills_enabled,
            enabled_skills: config.enabled_skills,
            visible_skills: config.visible_skills,
            enabled_macros: config.enabled_macros,

            mcp_server_support: config.mcp_server_support,
            mapping_mcp_servers: config.mapping_mcp_servers,
            enabled_mcp_servers: config.enabled_mcp_servers,
            mcp_tools: config.mcp_tools,

            hooks: config.hooks,

            mesh: config.mesh,

            runs: config.runs,

            artifacts: config.artifacts,

            auto_continue: config.auto_continue,
            max_auto_continues: config.max_auto_continues,
            inject_todo_instructions: config.inject_todo_instructions,
            continuation_prompt: config.continuation_prompt,
            inject_skill_instructions: config.inject_skill_instructions,
            skill_instructions: config.skill_instructions,

            repl_prelude: config.repl_prelude,
            cmd_prelude: config.cmd_prelude,
            agent_session: config.agent_session,

            save_session: config.save_session,
            compression_threshold: config.compression_threshold,
            compression_keep_last: config.compression_keep_last,
            compression_model: config.compression_model,
            compression_safety_valve: config.compression_safety_valve,
            summarization_prompt: config.summarization_prompt,
            summary_context_prompt: config.summary_context_prompt,
            max_tool_result_chars: config.max_tool_result_chars,
            max_tool_result_chars_by_tool: config.max_tool_result_chars_by_tool,
            max_concurrent_jobs: config.max_concurrent_jobs,
            tool_timeout: config.tool_timeout,
            child_sessions: config.child_sessions,
            prompt_cache_ttl: config.prompt_cache_ttl,
            log_token_usage: config.log_token_usage,
            usage_ledger: config.usage_ledger,
            usage_ledger_retention_days: config.usage_ledger_retention_days,
            cache_hit_warn_threshold: config.cache_hit_warn_threshold,

            memory: config.memory,
            memory_facts_cap: config.memory_facts_cap,
            memory_drill_cap: config.memory_drill_cap,
            memory_run_state_ttl_days: config.memory_run_state_ttl_days,
            memory_round_chains: config.memory_round_chains,

            workspace_instructions: config.workspace_instructions,
            workspace_instructions_files: config.workspace_instructions_files,

            rag_embedding_model: config.rag_embedding_model,
            rag_reranker_model: config.rag_reranker_model,
            rag_top_k: config.rag_top_k,
            rag_chunk_size: config.rag_chunk_size,
            rag_chunk_overlap: config.rag_chunk_overlap,
            rag_template: config.rag_template,
            rag_extractor_model: config.rag_extractor_model,
            rag_extractor_prompt: config.rag_extractor_prompt,
            rag_graph_hops: config.rag_graph_hops,

            document_loaders: config.document_loaders,

            highlight: config.highlight,
            raw_markdown: config.raw_markdown,
            theme: config.theme,
            tui_chart_height: config.tui_chart_height,
            tui_chart_hint: config.tui_chart_hint,
            tui_command_hints: config.tui_command_hints,
            tui_mesh_card_refresh_minutes: config.tui_mesh_card_refresh_minutes,
            tui_composer_markdown: config.tui_composer_markdown,
            auto_expand_thinking: config.auto_expand_thinking,
            left_prompt: config.left_prompt,
            right_prompt: config.right_prompt,

            user_agent: config.user_agent,
            save_shell_history: config.save_shell_history,
            no_workspace_mcp: false,
            no_workspace_macros: false,
            sync_models_url: config.sync_models_url,
            sync_models_auto: config.sync_models_auto,
            sync_models_ttl_hours: config.sync_models_ttl_hours,

            clients: config.clients,
        };
        app_config.load_envs();
        app_config
            .mesh
            .validate(app_config.function_calling_support)?;
        app_config.validate_visible_skills()?;
        if let Some(wrap) = app_config.wrap.clone() {
            app_config.set_wrap(&wrap)?;
        }
        app_config.setup_document_loaders();
        app_config.setup_user_agent();
        if require_model {
            app_config.resolve_model()?;
        } else {
            // Model-less is fine here: model_id stays empty and inspection
            // callers substitute Model::default().
            let _ = app_config.resolve_model();
        }
        app_config.validate_reasoning_effort()?;
        Ok(app_config)
    }

    fn validate_visible_skills(&self) -> Result<()> {
        let Some(skills) = self.visible_skills.as_ref() else {
            return Ok(());
        };

        for name in skills {
            paths::validate_skill_name(name)
                .map_err(|e| anyhow!("invalid entry in visible_skills: {e}"))?;

            if !paths::has_skill(name) {
                bail!("visible_skills references skill '{name}' which is not installed");
            }
        }

        Ok(())
    }

    fn validate_reasoning_effort(&self) -> Result<()> {
        let Some(ref effort) = self.reasoning_effort else {
            return Ok(());
        };
        let model = Model::retrieve_model(self, &self.model_id, ModelType::Chat)?;
        let levels = model.reasoning_levels();

        if levels.is_empty() {
            bail!(
                "reasoning_effort '{}' is configured but the model does not support reasoning effort",
                effort
            );
        }

        if !levels.iter().any(|l| l == effort) {
            bail!(
                "reasoning_effort '{}' is not valid for the model. Supported levels: {}",
                effort,
                levels.join(", ")
            );
        }

        Ok(())
    }

    pub fn resolve_model(&mut self) -> Result<()> {
        if self.model_id.is_empty() {
            let models = list_models(self, crate::client::ModelType::Chat);
            if models.is_empty() {
                bail!("No available model");
            }
            self.model_id = models[0].id();
        }
        Ok(())
    }

    pub fn vault_password_file(&self) -> PathBuf {
        match &self.vault_password_file {
            Some(path) => {
                if path.exists() {
                    return path.clone();
                }

                if let Some(translated) = paths::translate_sandboxed_home_dir(path)
                    && translated.exists()
                {
                    info!(
                        "vault_password_file '{}' not found; resolved to sandboxed path '{}'",
                        path.display(),
                        translated.display()
                    );

                    return translated;
                }

                gman::config::Config::local_provider_password_file()
            }
            None => gman::config::Config::local_provider_password_file(),
        }
    }

    pub fn editor(&self) -> Result<String> {
        super::EDITOR.get_or_init(move || {
            if let Some(editor) = self.editor.clone()
                .or_else(|| env::var("VISUAL").ok().or_else(|| env::var("EDITOR").ok()))
                && which::which(&editor).is_ok()
            {
                return Some(editor);
            }
            let default = if cfg!(windows) {
                "notepad".to_string()
            } else {
                "nano".to_string()
            };
            which::which(&default).ok().map(|_| default)
        })
            .clone()
            .ok_or_else(|| anyhow!("Editor not found. Please add the `editor` configuration or set the $EDITOR or $VISUAL environment variable."))
    }

    pub fn sync_models_url(&self) -> Option<String> {
        self.sync_models_url.clone()
    }

    pub fn light_theme(&self) -> bool {
        matches!(self.theme.as_deref(), Some("light"))
    }

    pub fn render_options(&self) -> Result<RenderOptions> {
        let theme = if self.highlight {
            let theme_mode = if self.light_theme() { "light" } else { "dark" };
            let theme_filename = format!("{theme_mode}.tmTheme");
            let theme_path = paths::local_dir(&theme_filename);
            if theme_path.exists() {
                let theme = ThemeSet::get_theme(&theme_path)
                    .with_context(|| format!("Invalid theme at '{}'", theme_path.display()))?;
                Some(theme)
            } else {
                let theme = if self.light_theme() {
                    builtin_theme(&LIGHT_THEME).context("Invalid builtin light theme")?
                } else {
                    builtin_theme(&DARK_THEME).context("Invalid builtin dark theme")?
                };
                Some(theme)
            }
        } else {
            None
        };
        let wrap = if *IS_STDOUT_TERMINAL {
            self.wrap.clone()
        } else {
            None
        };
        let truecolor = matches!(
            env::var("COLORTERM").as_ref().map(|v| v.as_str()),
            Ok("truecolor")
        );
        Ok(RenderOptions::new(
            theme,
            wrap,
            self.wrap_code,
            self.raw_markdown,
            truecolor,
        ))
    }

    pub fn print_markdown(&self, text: &str) -> Result<()> {
        if *IS_STDOUT_TERMINAL {
            let render_options = self.render_options()?;
            let mut markdown_render = MarkdownRender::init(render_options)?;
            let body = markdown_render.render(text);
            let tail = markdown_render.finalize();
            if tail.is_empty() {
                println!("{body}");
            } else {
                println!("{body}\n{tail}");
            }
        } else {
            println!("{text}");
        }
        Ok(())
    }
}

impl AppConfig {
    pub fn set_wrap(&mut self, value: &str) -> Result<()> {
        if value == "no" {
            self.wrap = None;
        } else if value == "auto" {
            self.wrap = Some(value.into());
        } else {
            value
                .parse::<u16>()
                .map_err(|_| anyhow!("Invalid wrap value"))?;
            self.wrap = Some(value.into())
        }
        Ok(())
    }

    pub fn setup_document_loaders(&mut self) {
        [("pdf", "pdftotext $1 -"), ("docx", "pandoc --to plain $1")]
            .into_iter()
            .for_each(|(k, v)| {
                let (k, v) = (k.to_string(), v.to_string());
                self.document_loaders.entry(k).or_insert(v);
            });
    }

    pub fn setup_user_agent(&mut self) {
        if let Some("auto") = self.user_agent.as_deref() {
            self.user_agent = Some(format!(
                "{}/{}",
                env!("CARGO_CRATE_NAME"),
                env!("CARGO_PKG_VERSION")
            ));
        }
    }

    pub fn load_envs(&mut self) {
        if let Ok(v) = env::var(get_env_name("model")) {
            self.model_id = v;
        }
        if let Some(v) = super::read_env_value::<f64>(&get_env_name("temperature")) {
            self.temperature = v;
        }
        if let Some(v) = super::read_env_value::<f64>(&get_env_name("top_p")) {
            self.top_p = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("reasoning_effort")) {
            self.reasoning_effort = v;
        }

        if let Some(Some(v)) = super::read_env_bool(&get_env_name("dry_run")) {
            self.dry_run = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("stream")) {
            self.stream = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("save")) {
            self.save = v;
        }
        if let Ok(v) = env::var(get_env_name("keybindings"))
            && v == "vi"
        {
            self.keybindings = v;
        }
        if let Ok(v) = env::var(get_env_name("command_prefix"))
            && let Ok(v) = v.trim().parse()
        {
            self.command_prefix = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("editor")) {
            self.editor = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("wrap")) {
            self.wrap = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("wrap_code")) {
            self.wrap_code = v;
        }

        if let Some(Some(v)) = super::read_env_bool(&get_env_name("function_calling_support")) {
            self.function_calling_support = v;
        }
        if let Ok(v) = env::var(get_env_name("mapping_tools"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.mapping_tools = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("enabled_tools")) {
            self.enabled_tools = v.map(|raw| super::csv_to_vec(&raw));
        }

        if let Some(Some(v)) = super::read_env_bool(&get_env_name("skills_enabled")) {
            self.skills_enabled = v;
        }

        if let Some(v) = super::read_env_value::<String>(&get_env_name("enabled_skills")) {
            self.enabled_skills = v.map(|raw| super::csv_to_vec(&raw));
        }

        if let Some(v) = super::read_env_value::<String>(&get_env_name("enabled_macros")) {
            self.enabled_macros = v.map(|raw| super::csv_to_vec(&raw));
        }

        if let Some(Some(v)) = super::read_env_bool(&get_env_name("mcp_server_support")) {
            self.mcp_server_support = v;
        }
        if let Ok(v) = env::var(get_env_name("mapping_mcp_servers"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.mapping_mcp_servers = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("enabled_mcp_servers")) {
            self.enabled_mcp_servers = v.map(|raw| super::csv_to_vec(&raw));
        }

        if let Ok(v) = env::var(get_env_name("hooks")) {
            match serde_json::from_str(&v) {
                Ok(v) => self.hooks = v,
                Err(err) => {
                    debug!("Ignoring malformed hooks env override: {err}")
                }
            }
        }

        if let Some(v) = super::read_env_value::<String>(&get_env_name("repl_prelude")) {
            self.repl_prelude = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("cmd_prelude")) {
            self.cmd_prelude = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("agent_session")) {
            self.agent_session = v;
        }

        if let Some(v) = super::read_env_bool(&get_env_name("save_session")) {
            self.save_session = v;
        }
        if let Some(Some(v)) =
            super::read_env_value::<usize>(&get_env_name("compression_threshold"))
        {
            self.compression_threshold = v;
        }
        if let Some(v) = super::read_env_value::<usize>(&get_env_name("max_concurrent_jobs")) {
            self.max_concurrent_jobs = v;
        }
        if let Some(v) = super::read_env_value::<u64>(&get_env_name("tool_timeout")) {
            self.tool_timeout = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("summarization_prompt")) {
            self.summarization_prompt = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("summary_context_prompt")) {
            self.summary_context_prompt = v;
        }

        if let Some(v) = super::read_env_value::<String>(&get_env_name("rag_embedding_model")) {
            self.rag_embedding_model = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("rag_reranker_model")) {
            self.rag_reranker_model = v;
        }
        if let Some(Some(v)) = super::read_env_value::<usize>(&get_env_name("rag_top_k")) {
            self.rag_top_k = v;
        }
        if let Some(v) = super::read_env_value::<usize>(&get_env_name("rag_chunk_size")) {
            self.rag_chunk_size = v;
        }
        if let Some(v) = super::read_env_value::<usize>(&get_env_name("rag_chunk_overlap")) {
            self.rag_chunk_overlap = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("rag_template")) {
            self.rag_template = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("rag_extractor_model")) {
            self.rag_extractor_model = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("rag_extractor_prompt")) {
            self.rag_extractor_prompt = v;
        }
        if let Some(v) = super::read_env_value::<usize>(&get_env_name("rag_graph_hops")) {
            self.rag_graph_hops = v.unwrap_or(1);
        }

        if let Ok(v) = env::var(get_env_name("document_loaders"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.document_loaders = v;
        }

        if let Some(Some(v)) = super::read_env_bool(&get_env_name("highlight")) {
            self.highlight = v;
        }
        if *NO_COLOR {
            self.highlight = false;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("raw_markdown")) {
            self.raw_markdown = v;
        }
        if self.highlight && self.theme.is_none() {
            if let Some(v) = super::read_env_value::<String>(&get_env_name("theme")) {
                self.theme = v;
            } else if !cfg!(test) && *IS_STDOUT_TERMINAL {
                // Never query the terminal from test builds: the test harness
                // shares the process TTY, so parallel raw-mode color queries
                // garble the runner's output and stall on stolen replies.
                if let Ok(color_scheme) = color_scheme(QueryOptions::default()) {
                    let theme = match color_scheme {
                        ColorScheme::Dark => "dark",
                        ColorScheme::Light => "light",
                    };
                    self.theme = Some(theme.into());
                }
                // The OSC/DA1 reply can arrive after colorsaurus stops reading
                // (observed under zellij-in-kitty). Drain any late reply bytes so
                // they are neither echoed nor read as line-editor input.
                drain_stale_tty_input();
            }
        }
        if let Some(Some(v)) = super::read_env_value::<u16>(&get_env_name("tui_chart_height")) {
            self.tui_chart_height = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("tui_chart_hint")) {
            self.tui_chart_hint = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("tui_command_hints")) {
            self.tui_command_hints = v;
        }
        if let Some(Some(v)) =
            super::read_env_value::<u32>(&get_env_name("tui_mesh_card_refresh_minutes"))
        {
            self.tui_mesh_card_refresh_minutes = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("tui_composer_markdown")) {
            self.tui_composer_markdown = v;
        }
        if *NO_COLOR {
            self.tui_composer_markdown = false;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("auto_expand_thinking")) {
            self.auto_expand_thinking = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("left_prompt")) {
            self.left_prompt = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("right_prompt")) {
            self.right_prompt = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("user_agent")) {
            self.user_agent = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("save_shell_history")) {
            self.save_shell_history = v;
        }
        if let Some(v) = super::read_env_value::<String>(&get_env_name("sync_models_url")) {
            self.sync_models_url = v;
        }
        if let Some(Some(v)) = super::read_env_bool(&get_env_name("sync_models_auto")) {
            self.sync_models_auto = v;
        }
        if let Some(Some(v)) = super::read_env_value::<u64>(&get_env_name("sync_models_ttl_hours"))
        {
            self.sync_models_ttl_hours = v;
        }
    }
}

impl AppConfig {
    #[allow(dead_code)]
    pub fn set_temperature_default(&mut self, value: Option<f64>) {
        self.temperature = value;
    }

    #[allow(dead_code)]
    pub fn set_top_p_default(&mut self, value: Option<f64>) {
        self.top_p = value;
    }

    #[allow(dead_code)]
    pub fn set_enabled_tools_default(&mut self, value: Option<Vec<String>>) {
        self.enabled_tools = value;
    }

    #[allow(dead_code)]
    pub fn set_enabled_mcp_servers_default(&mut self, value: Option<Vec<String>>) {
        self.enabled_mcp_servers = value;
    }

    #[allow(dead_code)]
    pub fn set_save_session_default(&mut self, value: Option<bool>) {
        self.save_session = value;
    }

    #[allow(dead_code)]
    pub fn set_compression_threshold_default(&mut self, value: Option<usize>) {
        self.compression_threshold = value.unwrap_or_default();
    }

    #[allow(dead_code)]
    pub fn set_rag_reranker_model_default(&mut self, value: Option<String>) {
        self.rag_reranker_model = value;
    }

    #[allow(dead_code)]
    pub fn set_rag_top_k_default(&mut self, value: usize) {
        self.rag_top_k = value;
    }

    #[allow(dead_code)]
    pub fn set_model_id_default(&mut self, model_id: String) {
        self.model_id = model_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RunNotifications, UiKind};

    fn cached_editor() -> Option<String> {
        super::super::EDITOR.get().cloned().flatten()
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_tui_mesh_card_refresh_minutes() {
        let env_name = get_env_name("tui_mesh_card_refresh_minutes");
        assert_eq!(env_name, "COYOTE_TUI_MESH_CARD_REFRESH_MINUTES");
        let mut app = AppConfig::default();

        let off = crate::testing::EnvVarGuard::set(&env_name, "0");
        app.load_envs();
        assert_eq!(app.tui_mesh_card_refresh_minutes, 0);
        drop(off);

        let slow = crate::testing::EnvVarGuard::set(&env_name, "15");
        app.load_envs();
        assert_eq!(app.tui_mesh_card_refresh_minutes, 15);
        drop(slow);

        let _unset = crate::testing::EnvVarGuard::unset(&env_name);
        app.tui_mesh_card_refresh_minutes = 2;
        app.load_envs();
        assert_eq!(app.tui_mesh_card_refresh_minutes, 2);
    }

    #[test]
    fn from_config_copies_serialized_fields() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            temperature: Some(0.7),
            top_p: Some(0.9),
            dry_run: true,
            stream: false,
            save: true,
            highlight: false,
            compression_threshold: 2000,
            rag_top_k: 10,
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.model_id, "test-model");
        assert_eq!(app.temperature, Some(0.7));
        assert_eq!(app.top_p, Some(0.9));
        assert!(app.dry_run);
        assert!(!app.stream);
        assert!(app.save);
        assert!(!app.highlight);
        assert_eq!(app.compression_threshold, 2000);
        assert_eq!(app.rag_top_k, 10);
    }

    #[test]
    fn from_config_copies_clients() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };
        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.clients.len(), 1);
    }

    #[test]
    fn from_config_copies_hooks() {
        let mut hooks = HooksMap::new();
        hooks.insert(
            "turn.completed".to_string(),
            vec![crate::hooks::HookDef {
                name: "notify".to_string(),
                command: "./hooks/notify.sh".to_string(),
            }],
        );
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            hooks: hooks.clone(),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.hooks, hooks);
    }

    #[test]
    fn from_config_defaults_hooks_to_empty() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };
        let app = AppConfig::from_config(cfg).unwrap();

        assert!(app.hooks.is_empty());
    }

    #[test]
    fn from_config_refuses_mesh_enabled_without_function_calling() {
        let cfg = Config {
            model_id: "provider:test".into(),
            function_calling_support: false,
            mesh: MeshConfig {
                enabled: true,
                ..Default::default()
            },
            ..Config::default()
        };

        let err = AppConfig::from_config(cfg).unwrap_err().to_string();
        assert!(err.contains(".set function_calling_support true"), "{err}");
        assert!(err.contains("install tools"), "{err}");
    }

    #[test]
    fn from_config_lenient_refuses_mesh_enabled_without_function_calling() {
        let cfg = Config {
            function_calling_support: false,
            mesh: MeshConfig {
                enabled: true,
                ..Default::default()
            },
            ..Config::default()
        };

        let err = AppConfig::from_config_lenient(cfg).unwrap_err().to_string();
        assert!(err.contains("mesh.enabled is true"), "{err}");
    }

    #[test]
    fn from_config_accepts_mesh_disabled_without_function_calling() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            function_calling_support: false,
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();
        assert!(!app.mesh.enabled);
    }

    #[test]
    // A neighbouring test sets COYOTE_FUNCTION_CALLING_SUPPORT, which from_config reads.
    #[serial_test::serial]
    fn from_config_accepts_mesh_enabled_with_function_calling() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            function_calling_support: true,
            mesh: MeshConfig {
                enabled: true,
                ..Default::default()
            },
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();
        assert!(app.mesh.enabled);
    }

    #[test]
    #[serial_test::serial]
    fn from_config_mesh_check_runs_after_env_overrides() {
        let _guard =
            crate::testing::EnvVarGuard::set(get_env_name("function_calling_support"), "false");

        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            function_calling_support: true,
            mesh: MeshConfig {
                enabled: true,
                ..Default::default()
            },
            ..Config::default()
        };

        let err = AppConfig::from_config(cfg).unwrap_err().to_string();
        assert!(err.contains("mesh.enabled is true"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn loading_default_mesh_config_creates_no_mesh_directories() {
        use std::fs;

        let guard = crate::testing::TestConfigDirGuard::new("mesh-config");
        let config_path = guard.path.join("config.yaml");
        fs::write(&config_path, "model: provider:test\nmesh: {}\n").unwrap();

        let result = Config::load_from_file(&config_path)
            .and_then(|(cfg, _)| AppConfig::from_config_lenient(cfg));
        let config_mesh_exists = guard.path.join("mesh").exists();
        let cache_mesh_exists = guard.cache_root().join("mesh").exists();

        let app = result.unwrap();
        assert_eq!(app.mesh, MeshConfig::default());
        assert!(!config_mesh_exists);
        assert!(!cache_mesh_exists);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_hooks() {
        let env_name = get_env_name("hooks");
        let prev = env::var_os(&env_name);

        let mut hooks = HooksMap::new();
        hooks.insert(
            "turn.completed".to_string(),
            vec![crate::hooks::HookDef {
                name: "notify".to_string(),
                command: "./hooks/notify.sh".to_string(),
            }],
        );

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, serde_json::to_string(&hooks).unwrap()) };
        app.load_envs();
        assert_eq!(app.hooks, hooks);

        unsafe { env::set_var(&env_name, "[not json") };
        app.load_envs();
        assert_eq!(app.hooks, hooks);

        unsafe { env::remove_var(&env_name) };
        app.load_envs();
        assert_eq!(app.hooks, hooks);

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    fn from_config_copies_mapping_fields() {
        let mut cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };
        cfg.mapping_tools
            .insert("alias".to_string(), "real_tool".to_string());
        cfg.mapping_mcp_servers
            .insert("gh".to_string(), "github-mcp".to_string());

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(
            app.mapping_tools.get("alias"),
            Some(&"real_tool".to_string())
        );
        assert_eq!(
            app.mapping_mcp_servers.get("gh"),
            Some(&"github-mcp".to_string())
        );
    }

    #[test]
    fn from_config_copies_mcp_tools() {
        let mut mcp_tools = IndexMap::new();
        mcp_tools.insert("github".to_string(), vec!["get_*".to_string()]);
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            mcp_tools: Some(mcp_tools.clone()),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.mcp_tools, Some(mcp_tools));
    }

    #[test]
    #[serial_test::serial]
    fn from_config_copies_enabled_macros() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            enabled_macros: Some(vec!["a".to_string()]),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.enabled_macros, Some(vec!["a".to_string()]));
    }

    #[test]
    #[serial_test::serial]
    fn from_config_preserves_explicit_empty_enabled_macros() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            enabled_macros: Some(vec![]),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.enabled_macros, Some(vec![]));
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_enabled_macros() {
        let env_name = get_env_name("enabled_macros");
        let prev = std::env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { std::env::set_var(&env_name, "a,b") };
        app.load_envs();
        assert_eq!(
            app.enabled_macros,
            Some(vec!["a".to_string(), "b".to_string()])
        );

        unsafe { std::env::set_var(&env_name, "") };
        app.load_envs();
        assert_eq!(app.enabled_macros, Some(vec![]));

        unsafe { std::env::set_var(&env_name, "null") };
        app.load_envs();
        assert_eq!(app.enabled_macros, None);

        unsafe { std::env::remove_var(&env_name) };
        app.enabled_macros = Some(vec!["keep".to_string()]);
        app.load_envs();
        assert_eq!(app.enabled_macros, Some(vec!["keep".to_string()]));

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    fn from_config_copies_max_concurrent_jobs() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            max_concurrent_jobs: Some(3),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.max_concurrent_jobs, Some(3));
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_max_concurrent_jobs() {
        let env_name = get_env_name("max_concurrent_jobs");
        let prev = env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, "7") };
        app.load_envs();
        assert_eq!(app.max_concurrent_jobs, Some(7));

        unsafe { env::set_var(&env_name, "0") };
        app.load_envs();
        assert_eq!(app.max_concurrent_jobs, Some(0));

        unsafe { env::remove_var(&env_name) };
        app.max_concurrent_jobs = Some(2);
        app.load_envs();
        assert_eq!(app.max_concurrent_jobs, Some(2));

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    fn from_config_copies_tool_timeout() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            tool_timeout: Some(600),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.tool_timeout, Some(600));
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_tool_timeout() {
        let env_name = get_env_name("tool_timeout");
        let prev = env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, "90") };
        app.load_envs();
        assert_eq!(app.tool_timeout, Some(90));

        unsafe { env::set_var(&env_name, "0") };
        app.load_envs();
        assert_eq!(app.tool_timeout, Some(0));

        unsafe { env::remove_var(&env_name) };
        app.tool_timeout = Some(60);
        app.load_envs();
        assert_eq!(app.tool_timeout, Some(60));

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    fn from_config_copies_command_prefix() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            command_prefix: CommandPrefix::Slash,
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.command_prefix, CommandPrefix::Slash);
    }

    #[test]
    fn from_config_copies_runs() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            runs: RunsConfig {
                notifications: RunNotifications::Failures,
                ..RunsConfig::default()
            },
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.runs.notifications, RunNotifications::Failures);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_command_prefix() {
        let env_name = get_env_name("command_prefix");
        let prev = env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, "slash") };
        app.load_envs();
        assert_eq!(app.command_prefix, CommandPrefix::Slash);

        unsafe { env::set_var(&env_name, "either") };
        app.load_envs();
        assert_eq!(app.command_prefix, CommandPrefix::Both);

        unsafe { env::set_var(&env_name, "bogus") };
        app.load_envs();
        assert_eq!(app.command_prefix, CommandPrefix::Both);

        unsafe { env::remove_var(&env_name) };
        app.command_prefix = CommandPrefix::Dot;
        app.load_envs();
        assert_eq!(app.command_prefix, CommandPrefix::Dot);

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn from_config_copies_ui() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            ui: Some(UiMode::Tui),
            clients: vec![ClientConfig::default()],
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.ui, Some(UiMode::Tui));
    }

    /// `COYOTE_UI` is what coyote exports to its tools, not a setting:
    /// whatever it holds, loading the environment leaves the file's `ui`
    /// alone and does not fail.
    #[test]
    #[serial_test::serial]
    fn load_envs_ignores_coyote_ui() {
        for value in ["foo", "tui"] {
            let _env = crate::testing::EnvVarGuard::set(UiKind::ENV, value);
            let mut app = AppConfig {
                ui: Some(UiMode::Repl),
                ..AppConfig::default()
            };

            app.load_envs();

            assert_eq!(app.ui, Some(UiMode::Repl), "COYOTE_UI={value}");
        }
    }

    #[test]
    fn editor_returns_configured_value() {
        let configured =
            cached_editor().unwrap_or_else(|| env::current_exe().unwrap().display().to_string());
        let app = AppConfig {
            editor: Some(configured.clone()),
            ..AppConfig::default()
        };

        assert_eq!(app.editor().unwrap(), configured);
    }

    #[test]
    fn editor_falls_back_to_env() {
        if let Some(expected) = cached_editor() {
            let app = AppConfig::default();
            assert_eq!(app.editor().unwrap(), expected);
            return;
        }

        let expected = env::current_exe().unwrap().display().to_string();
        unsafe {
            env::set_var("VISUAL", &expected);
        }

        let app = AppConfig::default();
        let result = app.editor();

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn light_theme_default_is_false() {
        let app = AppConfig::default();
        assert!(!app.light_theme());
    }

    #[test]
    fn sync_models_url_defaults_to_none() {
        let app = AppConfig::default();
        assert!(app.sync_models_url().is_none());
    }

    #[test]
    fn sync_models_auto_and_ttl_have_defaults() {
        let app = AppConfig::default();
        assert!(app.sync_models_auto);
        assert_eq!(app.sync_models_ttl_hours, 24);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_sync_models_auto() {
        let env_name = get_env_name("sync_models_auto");
        let prev = env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, "false") };
        app.load_envs();
        assert!(!app.sync_models_auto);

        unsafe { env::set_var(&env_name, "true") };
        app.load_envs();
        assert!(app.sync_models_auto);

        unsafe { env::remove_var(&env_name) };
        app.sync_models_auto = false;
        app.load_envs();
        assert!(!app.sync_models_auto);

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_sync_models_ttl_hours() {
        let env_name = get_env_name("sync_models_ttl_hours");
        let prev = env::var_os(&env_name);

        let mut app = AppConfig::default();

        unsafe { env::set_var(&env_name, "6") };
        app.load_envs();
        assert_eq!(app.sync_models_ttl_hours, 6);

        unsafe { env::remove_var(&env_name) };
        app.sync_models_ttl_hours = 48;
        app.load_envs();
        assert_eq!(app.sync_models_ttl_hours, 48);

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_tui_chart_hint() {
        let env_name = get_env_name("tui_chart_hint");
        assert_eq!(env_name, "COYOTE_TUI_CHART_HINT");
        let mut app = AppConfig::default();

        let on = crate::testing::EnvVarGuard::set(&env_name, "true");
        app.load_envs();
        assert!(app.tui_chart_hint);
        drop(on);

        let off = crate::testing::EnvVarGuard::set(&env_name, "false");
        app.load_envs();
        assert!(!app.tui_chart_hint);
        drop(off);

        let _unset = crate::testing::EnvVarGuard::unset(&env_name);
        app.tui_chart_hint = true;
        app.load_envs();
        assert!(app.tui_chart_hint);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_tui_command_hints() {
        let env_name = get_env_name("tui_command_hints");
        assert_eq!(env_name, "COYOTE_TUI_COMMAND_HINTS");
        let mut app = AppConfig::default();

        let off = crate::testing::EnvVarGuard::set(&env_name, "false");
        app.load_envs();
        assert!(!app.tui_command_hints);
        drop(off);

        let on = crate::testing::EnvVarGuard::set(&env_name, "true");
        app.load_envs();
        assert!(app.tui_command_hints);
        drop(on);

        let _unset = crate::testing::EnvVarGuard::unset(&env_name);
        app.tui_command_hints = false;
        app.load_envs();
        assert!(!app.tui_command_hints);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_overrides_tui_composer_markdown() {
        let env_name = get_env_name("tui_composer_markdown");
        assert_eq!(env_name, "COYOTE_TUI_COMPOSER_MARKDOWN");
        let mut app = AppConfig::default();
        assert!(app.tui_composer_markdown);

        let off = crate::testing::EnvVarGuard::set(&env_name, "false");
        app.load_envs();
        assert!(!app.tui_composer_markdown);
        drop(off);

        let on = crate::testing::EnvVarGuard::set(&env_name, "true");
        app.load_envs();
        assert_eq!(app.tui_composer_markdown, !*NO_COLOR);
        drop(on);

        let _unset = crate::testing::EnvVarGuard::unset(&env_name);
        app.tui_composer_markdown = false;
        app.load_envs();
        assert!(!app.tui_composer_markdown);
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_reports_tui_composer_markdown_off_under_no_color() {
        let _unset = crate::testing::EnvVarGuard::unset(get_env_name("tui_composer_markdown"));
        let mut app = AppConfig::default();
        app.load_envs();
        assert_eq!(app.tui_composer_markdown, !*NO_COLOR);
    }

    #[test]
    fn from_config_copies_serde_fields() {
        let cfg = Config {
            model_id: "provider:model-x".to_string(),
            temperature: Some(0.42),
            compression_threshold: 1234,
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.model_id, "provider:model-x");
        assert_eq!(app.temperature, Some(0.42));
        assert_eq!(app.compression_threshold, 1234);
    }

    #[test]
    fn from_config_installs_default_document_loaders() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            ..Config::default()
        };
        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(
            app.document_loaders.get("pdf"),
            Some(&"pdftotext $1 -".to_string())
        );
        assert_eq!(
            app.document_loaders.get("docx"),
            Some(&"pandoc --to plain $1".to_string())
        );
    }

    #[test]
    fn from_config_resolves_auto_user_agent() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            user_agent: Some("auto".to_string()),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        let ua = app.user_agent.as_deref().unwrap();
        assert_ne!(ua, "auto", "user_agent should have been resolved");
        assert!(ua.contains('/'), "user_agent should be '<name>/<version>'");
    }

    #[test]
    fn from_config_preserves_explicit_user_agent() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            user_agent: Some("custom/1.0".to_string()),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();

        assert_eq!(app.user_agent.as_deref(), Some("custom/1.0"));
    }

    #[test]
    fn from_config_validates_wrap_value() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            wrap: Some("invalid".to_string()),
            ..Config::default()
        };

        let result = AppConfig::from_config(cfg);
        assert!(result.is_err());
    }

    #[test]
    fn from_config_accepts_wrap_auto() {
        let cfg = Config {
            model_id: "provider:test".to_string(),
            wrap: Some("auto".to_string()),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();
        assert_eq!(app.wrap.as_deref(), Some("auto"));
    }

    #[test]
    fn resolve_model_errors_when_no_models_available() {
        let mut app = AppConfig {
            model_id: String::new(),
            clients: vec![],
            ..AppConfig::default()
        };

        let result = app.resolve_model();
        assert!(result.is_err());
    }

    #[test]
    fn from_config_errors_when_no_model_available() {
        let result = AppConfig::from_config(Config::default());
        assert!(result.is_err());
    }

    #[test]
    fn from_config_lenient_tolerates_missing_model() {
        let app = AppConfig::from_config_lenient(Config::default()).unwrap();
        assert!(app.model_id.is_empty());
    }

    #[test]
    fn resolve_model_keeps_explicit_model_id() {
        let mut app = AppConfig {
            model_id: "provider:explicit".to_string(),
            ..AppConfig::default()
        };

        app.resolve_model().unwrap();
        assert_eq!(app.model_id, "provider:explicit");
    }

    #[test]
    fn default_secrets_provider_is_none() {
        let app = AppConfig::default();
        assert!(app.secrets_provider.is_none());
    }

    #[test]
    fn secrets_provider_can_hold_non_local_variant() {
        let app = AppConfig {
            secrets_provider: Some(SupportedProvider::Gopass {
                provider_def: Default::default(),
            }),
            ..AppConfig::default()
        };
        assert!(matches!(
            app.secrets_provider,
            Some(SupportedProvider::Gopass { .. })
        ));
    }

    #[test]
    fn from_config_copies_secrets_provider() {
        let cfg = Config {
            model_id: "test-model".to_string(),
            clients: vec![ClientConfig::default()],
            secrets_provider: Some(SupportedProvider::Gopass {
                provider_def: Default::default(),
            }),
            ..Config::default()
        };

        let app = AppConfig::from_config(cfg).unwrap();
        assert!(matches!(
            app.secrets_provider,
            Some(SupportedProvider::Gopass { .. })
        ));
    }
}
