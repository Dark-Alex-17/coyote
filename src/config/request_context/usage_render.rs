use super::RequestContext;
use crate::client::{Model, TokenUsage, UsageEstimate};
use crate::config::cost_report::{cache_hit_warning, render_cost_report};
use crate::config::mesh_config::render_mesh_info;
use crate::config::run_stats::{UsageEntry, record_by_key};
use crate::config::session::SessionScope;
use crate::config::usage_ledger::{self, UsagePurpose, UsageRecord, UsageTags};
use crate::config::{AppConfig, LEFT_PROMPT, RIGHT_PROMPT, Role, RoleLike, instructions, paths};
use crate::events::{self, Event, NoticeKind, Origin};
use crate::turn::emit_notice;
use crate::utils::render_prompt;
use anyhow::{Result, bail};
use gman::providers::SupportedProvider;
use log::warn;
use std::collections::HashMap;
use std::env;
use std::path::Path;

/// The smallest prompt Anthropic caches on most models; a shorter prompt
/// writes nothing, so it is never flagged as a cache miss.
pub(super) const CACHE_MISS_MIN_PROMPT_TOKENS: u64 = 1024;

/// One greppable line per request. The trailing `cache_miss` marks a prompt
/// that wrote more to the cache than it read back.
pub(super) fn token_usage_log_line(
    agent: &str,
    model_id: &str,
    usage: &TokenUsage,
    cost: Option<f64>,
) -> String {
    let prompt = usage.total_prompt_tokens();
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let write_5m = usage.cache_creation_5m_input_tokens();
    let write_1h = usage.cache_creation_1h_input_tokens.unwrap_or(0);
    let cache_hit = match prompt {
        0 => 0.0,
        prompt => cache_read as f64 * 100.0 / prompt as f64,
    };
    let cost = cost.map_or_else(|| "unpriced".to_string(), |cost| format!("${cost:.4}"));
    let mut line = format!(
        "token-usage: agent={agent} model={model_id} prompt={prompt} input={} cache_read={cache_read} cache_write_5m={write_5m} cache_write_1h={write_1h} output={} cache_hit={cache_hit:.1}% cost={cost}",
        usage.input_tokens.unwrap_or(0),
        usage.output_tokens.unwrap_or(0),
    );
    if write_5m.saturating_add(write_1h) > cache_read && prompt >= CACHE_MISS_MIN_PROMPT_TOKENS {
        line.push_str(" cache_miss");
    }
    line
}

pub(super) fn token_usage_log_level(app: &AppConfig) -> log::Level {
    if app.log_token_usage {
        log::Level::Info
    } else {
        log::Level::Debug
    }
}

impl RequestContext {
    pub fn sysinfo(&self, app: &AppConfig) -> Result<String> {
        let display_path = |path: &Path| path.display().to_string();
        let wrap = app
            .wrap
            .clone()
            .map_or_else(|| String::from("no"), |v| v.to_string());
        let (rag_reranker_model, rag_top_k) = match &self.rag {
            Some(rag) => rag.get_config(),
            None => (app.rag_reranker_model.clone(), app.rag_top_k),
        };
        let (role, _) = self.extract_role_impl(app, false)?;
        let mut items = vec![
            ("model", role.model().id()),
            (
                "temperature",
                super::super::format_option_value(&role.temperature()),
            ),
            ("top_p", super::super::format_option_value(&role.top_p())),
            (
                "reasoning_effort",
                super::super::format_option_value(&role.reasoning_effort()),
            ),
            (
                "enabled_tools",
                super::super::format_option_value(&role.enabled_tools().map(|v| v.join(","))),
            ),
            (
                "enabled_mcp_servers",
                super::super::format_option_value(&role.enabled_mcp_servers().map(|v| v.join(","))),
            ),
            (
                "enabled_skills",
                super::super::format_option_value(&role.enabled_skills().map(|v| v.join(","))),
            ),
            (
                "enabled_macros",
                super::super::format_option_value(&role.enabled_macros().map(|v| v.join(","))),
            ),
            (
                "max_output_tokens",
                role.model()
                    .max_tokens_param()
                    .map(|v| format!("{v} (current model)"))
                    .unwrap_or_else(|| "null".into()),
            ),
            (
                "save_session",
                super::super::format_option_value(&app.save_session),
            ),
        ];
        items.extend(self.compression_info(app)?.rows());
        items.extend([
            ("memory", super::super::format_option_value(&app.memory)),
            (
                "memory_facts_cap",
                super::super::format_option_value(&app.memory_facts_cap),
            ),
            (
                "memory_drill_cap",
                super::super::format_option_value(&app.memory_drill_cap),
            ),
            (
                "memory_run_state_ttl_days",
                super::super::format_option_value(&app.memory_run_state_ttl_days),
            ),
            ("memory_round_chains", app.memory_round_chains.to_string()),
            (
                "child_sessions",
                super::super::format_option_value(&app.child_sessions),
            ),
            (
                "workspace_instructions",
                super::super::format_option_value(&app.workspace_instructions),
            ),
            (
                "workspace_instructions_file",
                env::current_dir()
                    .ok()
                    .and_then(|cwd| {
                        let file_names = app
                            .workspace_instructions_files
                            .clone()
                            .unwrap_or_else(instructions::default_workspace_instructions_files);
                        instructions::discover_workspace_instructions(&cwd, &file_names)
                    })
                    .map(|i| i.path.display().to_string())
                    .unwrap_or_else(|| "null".into()),
            ),
            (
                "rag_reranker_model",
                super::super::format_option_value(&rag_reranker_model),
            ),
            ("rag_top_k", rag_top_k.to_string()),
            ("dry_run", app.dry_run.to_string()),
            (
                "function_calling_support",
                app.function_calling_support.to_string(),
            ),
            ("mcp_server_support", app.mcp_server_support.to_string()),
            ("skills_enabled", app.skills_enabled.to_string()),
            ("auto_continue", app.auto_continue.to_string()),
            ("max_auto_continues", app.max_auto_continues.to_string()),
            ("stream", app.stream.to_string()),
            ("save", app.save.to_string()),
            ("keybindings", app.keybindings.clone()),
            ("command_prefix", app.command_prefix.to_string()),
            ("ui", super::super::format_option_value(&app.ui)),
            ("wrap", wrap),
            ("wrap_code", app.wrap_code.to_string()),
            ("highlight", app.highlight.to_string()),
            ("raw_markdown", app.raw_markdown.to_string()),
            ("theme", super::super::format_option_value(&app.theme)),
            ("tui_chart_height", app.tui_chart_height.to_string()),
            ("tui_chart_hint", app.tui_chart_hint.to_string()),
            ("tui_command_hints", app.tui_command_hints.to_string()),
            (
                "tui_mesh_card_refresh_minutes",
                app.tui_mesh_card_refresh_minutes.to_string(),
            ),
            (
                "tui_composer_markdown",
                app.tui_composer_markdown.to_string(),
            ),
            ("auto_expand_thinking", app.auto_expand_thinking.to_string()),
            ("config_dir", display_path(&paths::config_dir())),
            ("config_file", display_path(&paths::config_file())),
            ("env_file", display_path(&paths::env_file())),
            ("agents_dir", display_path(&paths::agents_data_dir())),
            ("roles_dir", display_path(&paths::roles_dir())),
            ("skills_dir", display_path(&paths::skills_dir())),
            ("sessions_dir", display_path(&self.sessions_dir())),
            (
                "workspace_sessions_dir",
                display_path(&self.sessions_dir_for(SessionScope::Workspace)),
            ),
            ("memory_dir", display_path(&paths::global_memory_dir())),
            ("rags_dir", display_path(&paths::rags_dir())),
            ("macros_dir", display_path(&paths::macros_dir())),
            ("functions_dir", display_path(&paths::functions_dir())),
            ("mcp_config_file", display_path(&paths::mcp_config_file())),
            ("sbx_kits_dir", display_path(&paths::sbx_kits_dir())),
            ("messages_file", display_path(&self.messages_file())),
        ]);

        match &app.secrets_provider {
            None => {
                items.push(("secrets_provider", "local".to_string()));
                items.push((
                    "vault_password_file",
                    display_path(&app.vault_password_file()),
                ));
            }
            Some(provider) => {
                items.push(("secrets_provider", provider.to_string()));
                match provider {
                    SupportedProvider::Local { provider_def } => {
                        let path = provider_def
                            .password_file
                            .clone()
                            .unwrap_or_else(gman::config::Config::local_provider_password_file);
                        items.push(("vault_password_file", display_path(&path)));
                    }
                    SupportedProvider::AwsSecretsManager { provider_def } => {
                        if let Some(p) = &provider_def.aws_profile {
                            items.push(("aws_profile", p.clone()));
                        }
                        if let Some(r) = &provider_def.aws_region {
                            items.push(("aws_region", r.clone()));
                        }
                    }
                    SupportedProvider::GcpSecretManager { provider_def } => {
                        if let Some(id) = &provider_def.gcp_project_id {
                            items.push(("gcp_project_id", id.clone()));
                        }
                    }
                    SupportedProvider::AzureKeyVault { provider_def } => {
                        if let Some(n) = &provider_def.vault_name {
                            items.push(("azure_vault_name", n.clone()));
                        }
                    }
                    SupportedProvider::Gopass { provider_def } => {
                        if let Some(s) = &provider_def.store {
                            items.push(("gopass_store", s.clone()));
                        }
                    }
                    SupportedProvider::OnePassword { provider_def } => {
                        if let Some(v) = &provider_def.vault {
                            items.push(("op_vault", v.clone()));
                        }
                        if let Some(a) = &provider_def.account {
                            items.push(("op_account", a.clone()));
                        }
                    }
                }
            }
        }

        if let Ok((_, Some(log_path))) = paths::log_config() {
            items.push(("log_path", display_path(&log_path)));
        }
        let mut output = items
            .iter()
            .map(|(name, value)| format!("{name:<30}{value}\n"))
            .collect::<Vec<String>>()
            .join("");
        output.push_str("mesh:\n");
        output.push_str(&render_mesh_info(&app.mesh));
        Ok(output)
    }

    pub fn info(&self, app: &AppConfig) -> Result<String> {
        if let Some(agent) = &self.agent {
            let output = agent.export()?;
            if let Some(session) = &self.session {
                let session = session
                    .export(Some(&self.compression_info(app)?))?
                    .split('\n')
                    .map(|v| format!("  {v}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(format!("{output}session:\n{session}"))
            } else {
                Ok(output)
            }
        } else if let Some(session) = &self.session {
            session.export(Some(&self.compression_info(app)?))
        } else if let Some(role) = &self.role {
            Ok(role.export())
        } else if let Some(rag) = &self.rag {
            rag.export()
        } else {
            self.sysinfo(app)
        }
    }

    pub fn session_info(&self, app: &AppConfig) -> Result<String> {
        if let Some(session) = &self.session {
            let render_options = app.render_options()?;
            let mut markdown_render = crate::render::MarkdownRender::init(render_options)?;
            let agent_info: Option<(String, Vec<String>)> = self.agent.as_ref().map(|agent| {
                let functions = agent
                    .functions()
                    .declarations()
                    .iter()
                    .filter_map(|v| if v.agent { Some(v.name.clone()) } else { None })
                    .collect();
                (agent.name().to_string(), functions)
            });
            session.render(
                &mut markdown_render,
                &agent_info,
                Some(&self.compression_info(app)?),
            )
        } else {
            bail!("No session")
        }
    }

    #[cfg(test)]
    pub fn record_token_usage(&mut self, usage: Option<TokenUsage>, model: &Model) {
        self.record_token_usage_estimated(usage, model, UsageEstimate::default());
    }

    /// Records one chat call of this context's turn. An estimated prompt is
    /// a guess with no cache reads in it, so it neither feeds the cache
    /// hit-rate window nor replaces the last measured prompt size that
    /// compression decisions read.
    pub fn record_token_usage_estimated(
        &mut self,
        usage: Option<TokenUsage>,
        model: &Model,
        estimate: UsageEstimate,
    ) {
        let cost = usage.as_ref().and_then(|u| u.cost_usd(model));
        if let Some(usage) = &usage {
            let label = if self.records_own_usage() {
                "root".to_string()
            } else {
                self.usage_label()
            };
            let billed = usage.billed_cost_usd(model);
            self.account_usage(label, &model.id(), usage, cost, billed, estimate);
            if !estimate.prompt {
                self.observe_cache_hit_rate(usage);
                // Partial usage from an aborted stream lands here on purpose:
                // it is a genuine API-reported prompt measurement, not noise.
                // Only usage-less recordings (failed requests) leave the
                // previous measurement in place.
                let prompt_tokens = usage.total_prompt_tokens();
                if prompt_tokens > 0 {
                    self.last_prompt_token_usage = Some(prompt_tokens as usize);
                }
            }
        }
        self.last_token_usage = usage;
        self.last_cost = cost;
        self.publish_usage_updated();
    }

    /// Records a call made on the context's behalf outside its turn, such as
    /// a compression fold or a session title. It counts toward the session
    /// and run cost but is not a turn: the last-call readings, the cache
    /// window and the run's call count stay as they were.
    pub fn record_side_call_usage(
        &mut self,
        purpose: UsagePurpose,
        model: &Model,
        usage: Option<TokenUsage>,
        estimate: UsageEstimate,
    ) {
        let Some(usage) = usage else {
            return;
        };
        let cost = usage.cost_usd(model);
        let billed = usage.billed_cost_usd(model);
        self.account_usage(
            purpose.label().to_string(),
            &model.id(),
            &usage,
            cost,
            billed,
            estimate,
        );
        self.publish_usage_updated();
    }

    /// Adds one call's usage to the log, the ledger, the session (or the
    /// run's descendant and sessionless totals) and the run usage. Those
    /// totals take the billed cost, so a call with no price is counted as
    /// unpriced rather than free.
    fn account_usage(
        &mut self,
        ledger_label: String,
        model_id: &str,
        usage: &TokenUsage,
        cost: Option<f64>,
        billed: Option<f64>,
        estimate: UsageEstimate,
    ) {
        let agent = self.self_agent_id.as_deref().unwrap_or("root");
        log!(
            token_usage_log_level(&self.app.config),
            "{}",
            token_usage_log_line(agent, model_id, usage, billed)
        );
        let record = UsageRecord {
            label: ledger_label,
            estimated: estimate.any(),
            ..UsageRecord::new(model_id, usage, cost, billed).tagged(&self.usage_tags())
        };
        usage_ledger::write(&self.app.config, &record);
        if let Some(session) = self.session.as_mut() {
            session.accumulate_model_usage(model_id, usage, billed);
            if !self.persists_session
                && let Some(branch_usage) = &self.branch_usage
            {
                record_by_key(&mut branch_usage.lock(), model_id, usage, billed);
            }
        }
        if !self.records_own_usage() {
            self.run_stats
                .record_descendant(&self.usage_label(), model_id, usage, billed);
        } else if self.session.is_none() {
            self.run_stats
                .record_sessionless_own(model_id, usage, billed);
        }
        self.run_usage.record(usage, billed);
    }

    fn publish_usage_updated(&self) {
        // Only the session-owning root context feeds the footer. A child
        // agent or a graph branch (which clones the session but never writes
        // it back) would otherwise overwrite the user's totals with its own.
        if self.self_agent_id.is_none() && self.persists_session {
            let right_prompt = self.render_prompt_right(&self.app.config);
            events::bus().publish(Event::UsageUpdated {
                right_prompt,
                origin: Origin::from(self),
            });
        }
    }

    /// Whether this context's model calls are the root's own usage. A child,
    /// a branch fork or the isolated macro context reports its calls to the
    /// run's descendant ledger instead, which the root's session absorbs.
    fn records_own_usage(&self) -> bool {
        self.self_agent_id.is_none() && self.persists_session && !self.in_isolated_macro()
    }

    /// The name a descendant context's usage is totalled under: the graph
    /// node it runs, else the agent it runs.
    fn usage_label(&self) -> String {
        if let Some(node) = &self.graph_node {
            return node.clone();
        }
        if self.self_agent_id.is_none() && self.in_isolated_macro() {
            return "macro".to_string();
        }
        self.agent
            .as_ref()
            .map(|agent| agent.name().to_string())
            .or_else(|| self.self_agent_id.clone())
            .unwrap_or_else(|| "branch".to_string())
    }

    pub(crate) fn usage_tags(&self) -> UsageTags {
        UsageTags {
            session: self
                .session
                .as_ref()
                .map(|session| session.name().to_string()),
            agent: self.agent.as_ref().map(|agent| agent.name().to_string()),
            agent_id: self.self_agent_id.clone(),
            node: self.graph_node.clone(),
        }
    }

    fn observe_cache_hit_rate(&mut self, usage: &TokenUsage) {
        let threshold = self.app.config.cache_hit_warn_threshold;
        let Some(rate) =
            self.cache_hit_window
                .observe(usage, CACHE_MISS_MIN_PROMPT_TOKENS, threshold)
        else {
            return;
        };
        if self.records_own_usage() {
            let agent = self.agent.as_ref().map_or("root", |agent| agent.name());
            emit_notice(
                self.ui.as_ref(),
                NoticeKind::ToolWarning,
                cache_hit_warning(agent, rate, threshold),
                Origin::from(&*self),
            );
        } else {
            warn!(
                "{}",
                cache_hit_warning(&self.usage_label(), rate, threshold)
            );
        }
    }

    /// Moves the usage the run's other contexts reported into the root's
    /// session, so the session file carries it. Only the root drains: the
    /// ledger is shared by every context in the run.
    pub(super) fn absorb_descendant_usage(&mut self) {
        if !self.records_own_usage() {
            return;
        }
        if let Some(session) = self.session.as_mut() {
            session.absorb_descendants(self.run_stats.take_descendants());
        }
    }

    /// Folds the usage this child's graph branches recorded into its own
    /// session. The run's descendant ledger already counts those calls, so
    /// this only moves them into the child's session file.
    pub(crate) fn absorb_branch_usage(&mut self) {
        let (Some(branch_usage), Some(session)) = (&self.branch_usage, self.session.as_mut())
        else {
            return;
        };
        session.absorb_own_usage(std::mem::take(&mut *branch_usage.lock()));
    }

    /// What `.cost` prints: the session's usage and its descendants', or
    /// this run's when no session holds it. Descendant usage not yet
    /// absorbed into the session is counted too.
    pub fn cost_report(&self) -> String {
        let pending = self.run_stats.descendants();
        match &self.session {
            Some(session) => {
                let mut descendants = session.descendants().clone();
                descendants.merge(&pending);
                let own = UsageEntry {
                    calls: session.usage_by_model().values().map(|e| e.calls).sum(),
                    tokens: session.token_usage().clone(),
                    cost_usd: session.cost(),
                    unpriced_calls: session
                        .usage_by_model()
                        .values()
                        .map(|e| e.unpriced_calls)
                        .sum(),
                };
                render_cost_report(&own, session.usage_by_model(), &descendants, true)
            }
            None => {
                let own_by_model = self.run_stats.sessionless_own();
                let mut own = UsageEntry::default();
                for entry in own_by_model.values() {
                    own.merge(entry);
                }
                render_cost_report(&own, &own_by_model, &pending, false)
            }
        }
    }

    pub fn generate_prompt_context(&self, app: &AppConfig) -> HashMap<&str, String> {
        let mut output = HashMap::new();
        let role = self
            .extract_role_impl(app, false)
            .map(|(role, _)| role)
            .unwrap_or_else(|err| {
                warn!("failed to compute effective role for prompt rendering: {err}");
                Role::default()
            });
        output.insert("model", role.model().id());
        output.insert("client_name", role.model().client_name().to_string());
        output.insert("model_name", role.model().name().to_string());
        output.insert(
            "max_input_tokens",
            role.model()
                .max_input_tokens()
                .unwrap_or_default()
                .to_string(),
        );
        let reasoning_effort = role.reasoning_effort().or_else(|| {
            role.model()
                .default_reasoning_effort()
                .map(|s| s.to_string())
        });
        if let Some(effort) = reasoning_effort {
            output.insert("reasoning_effort", effort.to_string());
        }

        if let Some(temperature) = role.temperature()
            && temperature != 0.0
        {
            output.insert("temperature", temperature.to_string());
        }
        if let Some(top_p) = role.top_p()
            && top_p != 0.0
        {
            output.insert("top_p", top_p.to_string());
        }
        if app.dry_run {
            output.insert("dry_run", "true".to_string());
        }
        if app.stream {
            output.insert("stream", "true".to_string());
        }
        if app.save {
            output.insert("save", "true".to_string());
        }
        if let Some(wrap) = &app.wrap
            && wrap != "no"
        {
            output.insert("wrap", wrap.clone());
        }
        if !role.is_derived() {
            output.insert("role", role.name().to_string());
        }
        if let Some(usage) = &self.last_token_usage {
            if let Some(value) = usage.input_tokens {
                output.insert("last_input_tokens", value.to_string());
            }
            if let Some(value) = usage.output_tokens {
                output.insert("last_output_tokens", value.to_string());
            }
            if let Some(value) = usage.cache_read_input_tokens {
                output.insert("last_cache_read_tokens", value.to_string());
            }
            if let Some(value) = usage.cache_creation_input_tokens {
                output.insert("last_cache_creation_tokens", value.to_string());
            }
            if let Some(value) = self.last_cost {
                let rendered = format!("{value:.4}");
                if rendered != "0.0000" {
                    output.insert("last_cost", rendered);
                }
            }
        }
        if let Some(session) = &self.session {
            output.insert("session", session.name().to_string());
            if let Some(autoname) = session.autoname() {
                output.insert("session_autoname", autoname.to_string());
            }
            output.insert("dirty", session.dirty().to_string());
            let (tokens, percent) = session.tokens_usage();
            output.insert("consume_tokens", tokens.to_string());
            output.insert("consume_percent", percent.to_string());
            output.insert("user_messages_len", session.user_messages_len().to_string());
            let usage = session.token_usage();
            if let Some(value) = usage.input_tokens {
                output.insert("total_input_tokens", value.to_string());
            }
            if let Some(value) = usage.output_tokens {
                output.insert("total_output_tokens", value.to_string());
            }
            if let Some(value) = usage.cache_read_input_tokens {
                output.insert("total_cache_read_tokens", value.to_string());
            }
            if let Some(value) = usage.cache_creation_input_tokens {
                output.insert("total_cache_creation_tokens", value.to_string());
            }
            let rendered = format!("{:.4}", session.cost());
            if rendered != "0.0000" {
                output.insert("total_cost", rendered);
            }
        }
        if let Some(rag) = &self.rag {
            output.insert("rag", rag.name().to_string());
        }
        if let Some(agent) = &self.agent {
            output.insert("agent", agent.name().to_string());
        }
        if !self.pending_images.is_empty() {
            output.insert("images", self.pending_images.len().to_string());
        }

        if app.highlight {
            output.insert("color.reset", "\u{1b}[0m".to_string());
            output.insert("color.black", "\u{1b}[30m".to_string());
            output.insert("color.dark_gray", "\u{1b}[90m".to_string());
            output.insert("color.red", "\u{1b}[31m".to_string());
            output.insert("color.light_red", "\u{1b}[91m".to_string());
            output.insert("color.green", "\u{1b}[32m".to_string());
            output.insert("color.light_green", "\u{1b}[92m".to_string());
            output.insert("color.yellow", "\u{1b}[33m".to_string());
            output.insert("color.light_yellow", "\u{1b}[93m".to_string());
            output.insert("color.blue", "\u{1b}[34m".to_string());
            output.insert("color.light_blue", "\u{1b}[94m".to_string());
            output.insert("color.purple", "\u{1b}[35m".to_string());
            output.insert("color.light_purple", "\u{1b}[95m".to_string());
            output.insert("color.magenta", "\u{1b}[35m".to_string());
            output.insert("color.light_magenta", "\u{1b}[95m".to_string());
            output.insert("color.cyan", "\u{1b}[36m".to_string());
            output.insert("color.light_cyan", "\u{1b}[96m".to_string());
            output.insert("color.white", "\u{1b}[37m".to_string());
            output.insert("color.light_gray", "\u{1b}[97m".to_string());
        }

        output
    }

    pub fn render_prompt_left(&self, app: &AppConfig) -> String {
        let variables = self.generate_prompt_context(app);
        let left_prompt = app.left_prompt.as_deref().unwrap_or(LEFT_PROMPT);
        render_prompt(left_prompt, &variables)
    }

    pub fn render_prompt_right(&self, app: &AppConfig) -> String {
        let variables = self.generate_prompt_context(app);
        let right_prompt = app.right_prompt.as_deref().unwrap_or(RIGHT_PROMPT);
        render_prompt(right_prompt, &variables)
    }

    /// The agent, session, role and RAG part of the REPL's left prompt,
    /// without the model or colours; see [`context_label`].
    pub fn context_label(&self, app: &AppConfig) -> Option<String> {
        context_label(&self.generate_prompt_context(app))
    }
}

/// The context the default `LEFT_PROMPT` shows, read from the variables
/// of [`RequestContext::generate_prompt_context`]: the agent and the
/// session joined by ` > `, the role after the session as `/role` or in
/// its place without one, then ` @rag`. None when none of them is set.
pub fn context_label(vars: &HashMap<&str, String>) -> Option<String> {
    let var = |key: &str| vars.get(key).map(String::as_str).filter(|v| !v.is_empty());
    let mut label = match var("session") {
        Some(session) => {
            let mut label = [var("agent"), Some(session)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" > ");
            if let Some(role) = var("role") {
                label.push('/');
                label.push_str(role);
            }
            label
        }
        None => [var("agent"), var("role")]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" > "),
    };
    if let Some(rag) = var("rag") {
        if !label.is_empty() {
            label.push(' ');
        }
        label.push('@');
        label.push_str(rag);
    }
    (!label.is_empty()).then_some(label)
}

#[cfg(test)]
mod tests;
