use super::*;

use crate::client::structured_output::SchemaDialect;
use crate::client::{
    ChatCompletionsData, Client, ImageUrl, Message, MessageContent, MessageContentPart,
    MessageContentToolCalls, MessageRole, Model, TokenUsage, UsageEstimate,
    estimate_reply_output_tokens, expand_forced_replies, fill_missing_usage, init_client,
    patch_messages,
};
use crate::function::ToolResult;
use crate::mesh::steering::handoff::STEER_HANDOFF_PREAMBLE;
use crate::mesh::steering::{SteerHandle, SteerNotice};
use crate::utils::{
    AbortSignal, IMAGE_SLOT, UserInterrupt, is_loader_protocol, prepare_image_file_blocking,
    render_image_slots, sha256, strip_image_slots,
};

use anyhow::{Context, Result, bail};
use indexmap::IndexSet;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    sync::Arc,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const SUMMARY_MAX_WIDTH: usize = 80;
const DEFAULT_PROMPT_CACHE_TTL: &str = "5m";
const EXTENDED_PROMPT_CACHE_TTL: &str = "1h";

/// The values an agent's or graph llm node's `prompt_cache_ttl` accepts.
pub const PROMPT_CACHE_TTLS: &[&str] = &[DEFAULT_PROMPT_CACHE_TTL, EXTENDED_PROMPT_CACHE_TTL];

pub const TOOL_LOOP_CHECKPOINT_TEXT: &str = "[Context checkpoint: the tool activity above was committed to session history mid-turn so it can be compressed. The task is not finished; it continues in the next turn.]";
pub const TOOL_LOOP_CONTINUE_TEXT: &str = "Continue exactly where you left off. This is an automatic context checkpoint, not a new instruction: the original request and your progress so far are in the history above. Do not restart or re-summarize; proceed with the next step.";

/// A one-shot reply as plain text, with the usage of the call that made it.
/// `usage` is filled with estimates where the provider reported none, and
/// `estimate` says which buckets those are.
#[derive(Debug)]
pub struct ChatText {
    pub text: String,
    pub usage: Option<TokenUsage>,
    pub estimate: UsageEstimate,
    pub model: Model,
}

impl ChatText {
    #[cfg(test)]
    pub fn text_only(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            usage: None,
            estimate: UsageEstimate::default(),
            model: Model::default(),
        }
    }
}

/// The system-prompt line `tui_chart_hint` adds under the TUI. Its field
/// names follow the chart spec in src/tui/rich/chart.rs.
pub(crate) const TUI_CHART_HINT: &str = "Charts: reply with a ```chart block of YAML: type line|scatter|bar|sparkline, title, series[{name,data:[[x,y]...]}], bars[{label,value}] or data[n...] (sparkline).";

/// Every turn pays for the hint, so it stays one short line.
#[cfg(test)]
const TUI_CHART_HINT_BUDGET: usize = 220;

#[derive(Debug, Clone)]
pub struct Input {
    app_config: Arc<AppConfig>,
    stream_enabled: bool,
    session: Option<Session>,
    rag: Option<Arc<Rag>>,
    functions: Option<Vec<FunctionDeclaration>>,
    text: String,
    raw: (String, Vec<String>),
    patched_text: Option<String>,
    request_preamble: Option<String>,
    /// The steers this input's request hands over, sent and stored as the user
    /// message's last part; unlike the request preamble, a stored message keeps it.
    steer_handoff: Vec<(SteerHandle, String)>,
    /// The steers this input carries that the driver commits as handed once the runner
    /// accepts a request built from it: the handoff above, the steers a tool round put
    /// in its results, or an autonomous turn's opening.
    pending_steers: Vec<(SteerHandle, SteerNotice)>,
    /// Sent as its own first block of the user message, so a provider can
    /// cache it apart from the text that follows.
    cached_prefix: Option<String>,
    last_reply: Option<String>,
    continue_output: Option<String>,
    regenerate: bool,
    medias: Vec<String>,
    data_urls: HashMap<String, String>,
    tool_calls: Option<MessageContentToolCalls>,
    role: Role,
    rag_name: Option<String>,
    with_session: bool,
    with_agent: bool,
    /// Earlier turns, oldest first, placed before the current text by `build_messages`;
    /// for a caller that keeps a conversation outside a session. Honoured only on the
    /// role branch (`with_session` false), and callers keep it to user and assistant
    /// turns.
    history: Vec<Message>,
    /// Makes the input eligible for the extended prompt-cache TTL. True for
    /// any input seated on a session, root or spawned child, whose turns can
    /// sit more than five minutes apart waiting on a human, tools or other
    /// agents; `long_lived_with_ttl` sets it for other multi-turn callers.
    /// One-shots keep the default TTL. `resolve_prompt_cache_ttl` decides.
    long_lived: bool,
    agent_prompt_cache_ttl: Option<String>,
    node_prompt_cache_ttl: Option<String>,
    node_prompt_cache_history_ttl: Option<String>,
    /// A spawned child or a graph llm node, which defaults to the 5m TTL.
    is_subordinate: bool,
    chart_hint: bool,
    /// The next request asks for a text-only response: the round just merged
    /// handed the model a mid-turn user message it has to answer visibly.
    reply_only: bool,
}

impl Input {
    /// Text from anywhere but the REPL image route has its `IMAGE_SLOT`s
    /// stripped, so a typed or loaded one cannot place an image.
    pub fn from_str(ctx: &RequestContext, text: &str, role: Option<Role>) -> Result<Self> {
        let text = strip_image_slots(text);
        let chart_hint = role.is_none() && chart_hint(ctx);
        let (role, with_session, with_agent) = resolve_role(ctx, role)?;
        let captured = capture_input_config(ctx, &role);
        Ok(Self {
            app_config: Arc::clone(&ctx.app.config),
            stream_enabled: captured.stream_enabled,
            session: captured.session,
            rag: captured.rag,
            functions: captured.functions,
            text: text.clone(),
            raw: (text, vec![]),
            patched_text: None,
            request_preamble: None,
            steer_handoff: Vec::new(),
            pending_steers: Vec::new(),
            cached_prefix: None,
            last_reply: None,
            continue_output: None,
            regenerate: false,
            medias: Default::default(),
            data_urls: Default::default(),
            tool_calls: None,
            role,
            rag_name: None,
            with_session,
            with_agent,
            history: Vec::new(),
            long_lived: with_session,
            agent_prompt_cache_ttl: captured.agent_prompt_cache_ttl,
            node_prompt_cache_ttl: None,
            node_prompt_cache_history_ttl: None,
            is_subordinate: captured.is_subordinate,
            chart_hint,
            reply_only: false,
        })
    }

    /// `from_str` with an explicit role and `history` ahead of `text`: the context's
    /// session and agent do not ride along, only the turns given.
    pub fn with_history(
        ctx: &RequestContext,
        text: &str,
        role: Role,
        history: Vec<Message>,
    ) -> Result<Self> {
        let mut input = Self::from_str(ctx, text, Some(role))?;
        input.history = history;
        Ok(input)
    }

    /// Marks a multi-turn conversation kept outside a session, such as a
    /// graph llm node's tool loop, as long-lived, with the node's own
    /// `prompt_cache_ttl` if it sets one.
    pub fn long_lived_with_ttl(mut self, node_prompt_cache_ttl: Option<String>) -> Self {
        self.long_lived = true;
        self.node_prompt_cache_ttl = node_prompt_cache_ttl;
        self
    }

    /// A graph llm node's `prompt_cache_history_ttl`; see `history_uses_default_ttl`.
    pub fn with_history_cache_ttl(mut self, ttl: Option<String>) -> Self {
        self.node_prompt_cache_history_ttl = ttl;
        self
    }

    /// Like `from_str` with an explicit role, except the input stays attached
    /// to the ctx session and agent, and `functions` is taken as given rather
    /// than selected from the role. For callers that build the role and tool
    /// set themselves but still want the exchange saved into the session.
    pub fn attached_with_role(
        ctx: &RequestContext,
        text: &str,
        role: Role,
        functions: Option<Vec<FunctionDeclaration>>,
    ) -> Result<Self> {
        let text = strip_image_slots(text);
        let with_session = ctx.session.is_some();
        Ok(Self {
            app_config: Arc::clone(&ctx.app.config),
            stream_enabled: ctx.app.config.stream,
            session: ctx.session.clone(),
            rag: ctx.rag.clone(),
            functions,
            text: text.clone(),
            raw: (text, vec![]),
            patched_text: None,
            request_preamble: None,
            steer_handoff: Vec::new(),
            pending_steers: Vec::new(),
            cached_prefix: None,
            last_reply: None,
            continue_output: None,
            regenerate: false,
            medias: Default::default(),
            data_urls: Default::default(),
            tool_calls: None,
            role,
            rag_name: None,
            with_session,
            with_agent: ctx.agent.is_some(),
            history: Vec::new(),
            long_lived: with_session,
            agent_prompt_cache_ttl: agent_prompt_cache_ttl(ctx),
            node_prompt_cache_ttl: None,
            node_prompt_cache_history_ttl: None,
            is_subordinate: is_subordinate(ctx),
            chart_hint: chart_hint(ctx),
            reply_only: false,
        })
    }

    /// An input carrying only `text`: no session history, no RAG, and no
    /// function declarations. For auxiliary LLM calls (such as session
    /// summarization) whose requests must not grow with the session.
    pub fn detached_text(ctx: &RequestContext, text: &str) -> Self {
        let mut role = Role::new("", "");
        role.set_model(ctx.current_model().clone());
        Self::detached_with_role(ctx, text, role)
    }

    /// `detached_text` under a caller-built `role`. Unlike `from_str`, the
    /// role's tool filter is never consulted, so the agent's built-in
    /// functions are not declared either: auxiliary one-shots whose reply
    /// is read as data must not be able to call anything.
    pub fn detached_with_role(ctx: &RequestContext, text: &str, role: Role) -> Self {
        let text = strip_image_slots(text);
        Self {
            app_config: Arc::clone(&ctx.app.config),
            stream_enabled: ctx.app.config.stream,
            session: None,
            rag: None,
            functions: None,
            text: text.clone(),
            raw: (text, vec![]),
            patched_text: None,
            request_preamble: None,
            steer_handoff: Vec::new(),
            pending_steers: Vec::new(),
            cached_prefix: None,
            last_reply: None,
            continue_output: None,
            regenerate: false,
            medias: Default::default(),
            data_urls: Default::default(),
            tool_calls: None,
            role,
            rag_name: None,
            with_session: false,
            with_agent: false,
            history: Vec::new(),
            long_lived: false,
            agent_prompt_cache_ttl: None,
            node_prompt_cache_ttl: None,
            node_prompt_cache_history_ttl: None,
            is_subordinate: false,
            chart_hint: false,
            reply_only: false,
        }
    }

    pub async fn from_files(
        ctx: &RequestContext,
        raw_text: &str,
        paths: Vec<String>,
        role: Option<Role>,
    ) -> Result<Self> {
        Self::load_files(ctx, &strip_image_slots(raw_text), paths, role).await
    }

    /// `from_files` keeping the `IMAGE_SLOT`s in `raw_text`. Only the REPL
    /// image route, which places every slot itself, may call it.
    pub(crate) async fn from_files_with_image_slots(
        ctx: &RequestContext,
        raw_text: &str,
        paths: Vec<String>,
        role: Option<Role>,
    ) -> Result<Self> {
        Self::load_files(ctx, raw_text, paths, role).await
    }

    async fn load_files(
        ctx: &RequestContext,
        raw_text: &str,
        paths: Vec<String>,
        role: Option<Role>,
    ) -> Result<Self> {
        let loaders = ctx.app.config.document_loaders.clone();
        let (raw_paths, local_paths, remote_urls, external_cmds, protocol_paths, with_last_reply) =
            resolve_paths(&loaders, paths)?;
        let mut last_reply = None;
        let (documents, medias, data_urls) = load_documents(
            &loaders,
            local_paths,
            remote_urls,
            external_cmds,
            protocol_paths,
        )
        .await
        .context("Failed to load files")?;
        let mut texts = vec![];
        if !raw_text.is_empty() {
            texts.push(raw_text.to_string());
        };
        if with_last_reply {
            if let Some(LastMessage { input, output, .. }) = ctx.last_message.as_ref() {
                if !output.is_empty() {
                    last_reply = Some(output.clone())
                } else if let Some(v) = input.last_reply.as_ref() {
                    last_reply = Some(v.clone());
                }
                if let Some(v) = last_reply.clone() {
                    texts.push(format!("\n{}", strip_image_slots(&v)));
                }
            }
            if last_reply.is_none() && documents.is_empty() && medias.is_empty() {
                bail!("No last reply found");
            }
        }
        let documents_len = documents.len();
        for (kind, path, contents) in documents {
            let path = strip_image_slots(&path);
            let contents = strip_image_slots(&contents);
            if documents_len == 1 && raw_text.is_empty() {
                texts.push(format!("\n{contents}"));
            } else {
                texts.push(format!(
                    "\n============ {kind}: {path} ============\n{contents}"
                ));
            }
        }
        let chart_hint = role.is_none() && chart_hint(ctx);
        let (role, with_session, with_agent) = resolve_role(ctx, role)?;
        let captured = capture_input_config(ctx, &role);
        Ok(Self {
            app_config: Arc::clone(&ctx.app.config),
            stream_enabled: captured.stream_enabled,
            session: captured.session,
            rag: captured.rag,
            functions: captured.functions,
            text: texts.join("\n"),
            raw: (raw_text.to_string(), raw_paths),
            patched_text: None,
            request_preamble: None,
            steer_handoff: Vec::new(),
            pending_steers: Vec::new(),
            cached_prefix: None,
            last_reply,
            continue_output: None,
            regenerate: false,
            medias,
            data_urls,
            tool_calls: Default::default(),
            role,
            rag_name: None,
            with_session,
            with_agent,
            history: Vec::new(),
            long_lived: with_session,
            agent_prompt_cache_ttl: captured.agent_prompt_cache_ttl,
            node_prompt_cache_ttl: None,
            node_prompt_cache_history_ttl: None,
            is_subordinate: captured.is_subordinate,
            chart_hint,
            reply_only: false,
        })
    }

    pub async fn from_files_with_spinner(
        ctx: &RequestContext,
        raw_text: &str,
        paths: Vec<String>,
        role: Option<Role>,
        abort_signal: AbortSignal,
    ) -> Result<Self> {
        abortable_run_with_spinner(
            Input::from_files(ctx, raw_text, paths, role),
            "Loading files",
            abort_signal,
            UserInterrupt::Owned,
        )
        .await
    }

    pub fn is_empty(&self) -> bool {
        strip_image_slots(&self.text).is_empty() && self.medias.is_empty()
    }

    pub fn data_urls(&self) -> HashMap<String, String> {
        self.data_urls.clone()
    }

    pub fn declared_function_names(&self) -> HashSet<String> {
        self.functions
            .as_ref()
            .map(|functions| functions.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_default()
    }

    pub fn tool_calls(&self) -> &Option<MessageContentToolCalls> {
        &self.tool_calls
    }

    pub fn text(&self) -> String {
        match self.patched_text.clone() {
            Some(text) => text,
            None => self.text.clone(),
        }
    }

    /// Whether the user's text says anything a retrieval query could use;
    /// a message of only images does not.
    fn has_search_text(&self) -> bool {
        !strip_image_slots(&self.text).trim().is_empty()
    }

    pub fn bare_text(&self) -> &str {
        &self.text
    }

    /// The text the model is sent: the request preamble, when one is set,
    /// ahead of `text()`.
    pub fn text_with_preamble(&self) -> String {
        match &self.request_preamble {
            Some(preamble) => format!("{}\n\n{}", preamble.trim_end(), self.text()),
            None => self.text(),
        }
    }

    pub fn clear_patch(&mut self) {
        self.patched_text = None;
        self.request_preamble = None;
    }

    pub fn set_request_preamble(&mut self, text: impl Into<String>) {
        self.request_preamble = Some(strip_image_slots(&text.into()));
    }

    /// Adds rendered steers to the handoff this input's request carries, after any
    /// already there.
    pub(crate) fn add_steer_handoff(
        &mut self,
        steers: impl IntoIterator<Item = (SteerHandle, String)>,
    ) {
        self.steer_handoff.extend(steers);
    }

    /// Keeps in the handoff only the steers `keep` accepts, for a stored message
    /// whose last request never reached the model.
    pub(crate) fn retain_steer_handoff(&mut self, keep: impl Fn(&SteerHandle) -> bool) {
        self.steer_handoff.retain(|(handle, _)| keep(handle));
    }

    pub(crate) fn attach_steers(
        &mut self,
        steers: impl IntoIterator<Item = (SteerHandle, SteerNotice)>,
    ) {
        self.pending_steers.extend(steers);
    }

    pub(crate) fn pending_steers(&self) -> &[(SteerHandle, SteerNotice)] {
        &self.pending_steers
    }

    /// Declares `declaration` on this input's requests from here on, or withdraws it.
    /// An input that declares no functions is left declaring none.
    pub(crate) fn set_declared(&mut self, declaration: FunctionDeclaration, declared: bool) {
        let Some(functions) = self.functions.as_mut() else {
            return;
        };
        let at = functions.iter().position(|f| f.name == declaration.name);
        match (at, declared) {
            (Some(at), false) => {
                functions.remove(at);
            }
            (None, true) => functions.push(declaration),
            _ => {}
        }
    }

    /// Withdraws every declaration whose name starts with `prefix` from this input's
    /// requests from here on.
    pub(crate) fn withdraw_declared_with_prefix(&mut self, prefix: &str) {
        if let Some(functions) = self.functions.as_mut() {
            functions.retain(|f| !f.name.starts_with(prefix));
        }
    }

    pub fn set_cached_prefix(&mut self, text: impl Into<String>) {
        // An empty cached block is rejected by Anthropic, so blank means none.
        let text = strip_image_slots(&text.into());
        self.cached_prefix = (!text.trim().is_empty()).then_some(text);
    }

    /// Copies the request-only state of `source`. Its text comes along with
    /// its medias, since the `IMAGE_SLOT`s in it place those images and this
    /// input's own constructor stripped them.
    pub(crate) fn carry_patch_from(&mut self, source: &Input) {
        if !source.medias.is_empty() {
            self.text = source.text.clone();
        }
        self.patched_text = source.patched_text.clone();
        self.rag_name = source.rag_name.clone();
        self.raw = source.raw.clone();
        self.medias = source.medias.clone();
        self.data_urls = source.data_urls.clone();
        self.last_reply = source.last_reply.clone();
        self.continue_output = source.continue_output.clone();
    }

    /// Attaches images in the given order, keeping repeats, unlike
    /// `from_files`, which loads each distinct path once.
    pub async fn extend_image_medias(&mut self, paths: &[String]) -> Result<()> {
        for path in paths {
            let contents = prepare_image_file_blocking(path.into())
                .await
                .with_context(|| format!("Unable to read media '{path}'"))?
                .to_data_url();
            self.data_urls.insert(sha256(&contents), path.clone());
            self.medias.push(contents);
            self.raw.1.push(path.clone());
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn set_patched_text(&mut self, text: &str) {
        self.patched_text = Some(text.to_string());
    }

    pub fn medias(&self) -> &[String] {
        &self.medias
    }

    #[cfg(test)]
    pub fn last_reply(&self) -> Option<&str> {
        self.last_reply.as_deref()
    }

    pub fn set_text(&mut self, text: String) {
        self.text = strip_image_slots(&text);
    }

    pub fn stream(&self) -> bool {
        self.stream_enabled && !self.role().model().no_stream()
    }

    pub fn continue_output(&self) -> Option<&str> {
        self.continue_output.as_deref()
    }

    pub fn set_continue_output(&mut self, output: &str) {
        let output = match &self.continue_output {
            Some(v) => format!("{v}{output}"),
            None => output.to_string(),
        };
        self.continue_output = Some(output);
    }

    pub(crate) fn clear_continue_output(&mut self) {
        self.continue_output = None;
    }

    pub(crate) fn clear_continuation(&mut self) {
        self.continue_output = None;
        self.regenerate = false;
    }

    pub fn regenerate(&self) -> bool {
        self.regenerate
    }

    pub fn set_regenerate(&mut self, current_role: Role) {
        if current_role.name() == self.role().name() {
            self.role = current_role;
        }
        self.regenerate = true;
        self.tool_calls = None;
    }

    pub async fn use_embeddings(&mut self, abort_signal: AbortSignal) -> Result<()> {
        if !self.has_search_text() {
            return Ok(());
        }
        if let Some(rag) = &self.rag {
            let result = rag
                .search_with_template(
                    &self.app_config,
                    &self.text,
                    abort_signal,
                    UserInterrupt::Owned,
                )
                .await?;
            self.patched_text = Some(result);
            self.rag_name = Some(rag.name().to_string());
        }
        Ok(())
    }

    pub fn rag_name(&self) -> Option<&str> {
        self.rag_name.as_deref()
    }

    pub fn merge_tool_results(mut self, output: String, tool_results: Vec<ToolResult>) -> Self {
        self.reply_only = false;
        match self.tool_calls.as_mut() {
            Some(exist_tool_results) => {
                exist_tool_results.merge(tool_results, output);
            }
            None => self.tool_calls = Some(MessageContentToolCalls::new(tool_results, output)),
        }
        self
    }

    pub(crate) fn set_reply_only(&mut self, reply_only: bool) {
        self.reply_only = reply_only;
    }

    pub(crate) fn reply_only(&self) -> bool {
        self.reply_only
    }

    /// Records the visible reply of a forced text-only response on the round
    /// that carried the mid-turn message (the in-flight rounds' last result).
    pub(crate) fn attach_forced_reply(&mut self, reply: String) {
        if let Some(last) = self
            .tool_calls
            .as_mut()
            .and_then(|tc| tc.tool_results.last_mut())
        {
            debug_assert!(!last.user_messages.is_empty());
            last.forced_reply = Some(reply);
        }
    }

    pub(crate) fn tool_calls_mut(&mut self) -> Option<&mut MessageContentToolCalls> {
        self.tool_calls.as_mut()
    }

    pub fn into_checkpoint_continuation(mut self, ctx: &RequestContext) -> Self {
        self.tool_calls = None;
        self.text = TOOL_LOOP_CONTINUE_TEXT.into();
        self.raw = (TOOL_LOOP_CONTINUE_TEXT.into(), vec![]);
        self.patched_text = None;
        self.request_preamble = None;
        self.steer_handoff.clear();
        self.cached_prefix = None;
        self.rag_name = None;
        self.medias.clear();
        self.data_urls.clear();
        self.last_reply = None;
        self.continue_output = None;
        self.regenerate = false;
        self.reply_only = false;
        self.refresh_session(ctx);
        self
    }

    pub fn create_client(&self) -> Result<Box<dyn Client>> {
        init_client(&self.app_config, self.role().model().clone())
    }

    pub async fn fetch_chat_text(&self) -> Result<ChatText> {
        let client = self.create_client()?;
        let reply = client.chat_completions(self.clone()).await?;
        let (usage, estimate) = fill_missing_usage(
            reply.usage.clone(),
            true,
            || self.estimate_prompt_tokens(client.model()),
            estimate_reply_output_tokens(&reply),
        );
        Ok(ChatText {
            text: strip_think_tag(&reply.text).to_string(),
            usage,
            estimate,
            model: client.model().clone(),
        })
    }

    /// The prompt tokens this input would send to `model`: its messages and,
    /// when the model takes them, its function declarations.
    pub fn estimate_prompt_tokens(&self, model: &Model) -> u64 {
        let messages = self
            .build_messages()
            .map(|messages| model.total_tokens(&messages))
            .unwrap_or(0);
        let functions = match &self.functions {
            Some(functions) if model.supports_function_calling() => {
                serde_json::to_string(functions)
                    .map(|json| estimate_token_length(&json))
                    .unwrap_or(0)
            }
            _ => 0,
        };
        messages.saturating_add(functions) as u64
    }

    pub fn prepare_completion_data(
        &self,
        model: &Model,
        stream: bool,
    ) -> Result<ChatCompletionsData> {
        guard_medias(&self.medias, model)?;
        let mut messages = self.build_messages()?;
        let current_user = if self.continue_output().is_none() {
            messages.iter().rposition(|message| {
                message.role == MessageRole::User
                    && !matches!(message.content, MessageContent::ToolCalls(_))
            })
        } else {
            None
        };
        limit_outgoing_images(&mut messages, model, current_user);
        expand_forced_replies(&mut messages);
        patch_messages(&mut messages, model);
        model.guard_max_input_tokens(&messages)?;
        let (temperature, top_p) = (self.role().temperature(), self.role().top_p());
        let reasoning_effort = self
            .role()
            .reasoning_effort()
            .or_else(|| model.default_reasoning_effort().map(|s| s.to_string()));
        let functions = if model.supports_function_calling() {
            let fns = self.functions.clone();
            if let Some(vec) = &fns {
                for def in vec {
                    debug!("Function definition: {:?}", def.name);
                }
            }
            fns
        } else {
            None
        };
        let structured_output = if model.supports_structured_output() {
            self.role().structured_output().cloned()
        } else {
            None
        };
        let prompt_cache_ttl = resolve_prompt_cache_ttl(
            self.long_lived,
            self.app_config.prompt_cache_ttl.as_deref(),
            self.agent_prompt_cache_ttl.as_deref(),
            self.node_prompt_cache_ttl.as_deref(),
            self.is_subordinate,
        );
        let history_uses_default_ttl = history_uses_default_ttl(
            prompt_cache_ttl.as_deref(),
            self.node_prompt_cache_history_ttl.as_deref(),
        );
        let forbid_tool_calls = self.reply_only && functions.is_some();
        Ok(ChatCompletionsData {
            messages,
            temperature,
            top_p,
            reasoning_effort,
            functions,
            stream,
            prompt_cache_ttl,
            structured_output,
            cache_leading_user_block: self.cached_prefix.is_some(),
            history_uses_default_ttl,
            forbid_tool_calls,
        })
    }

    /// The dialect the request will be built in when the provider enforces
    /// the role's schema itself, or None when the caller must fall back.
    /// Gated on the client's model because that is the model
    /// `Client::chat_completions` passes to `prepare_completion_data`.
    pub fn native_structured_output(&self, client: &dyn Client) -> Option<SchemaDialect> {
        if self.role().structured_output().is_some() && client.model().supports_structured_output()
        {
            client.native_structured_output_dialect()
        } else {
            None
        }
    }

    pub fn without_structured_output(&self) -> Input {
        let mut input = self.clone();
        input.role.set_structured_output(None);
        // The schema moves into the prompt, which still asks for JSON only.
        input.chart_hint = false;
        input
    }

    pub fn build_messages(&self) -> Result<Vec<Message>> {
        debug_assert!(self.history.is_empty() || !self.with_session);
        let mut messages = if let Some(session) = self.session(&self.session) {
            session.build_messages(self)
        } else {
            let mut messages = self.role().build_messages(self);
            if !self.history.is_empty() {
                // Ahead of the current turn, so a leading system prompt stays first
                // and a trailing continuation stays last.
                let at = messages
                    .iter()
                    .rposition(|message| message.role.is_user())
                    .unwrap_or(messages.len());
                messages.splice(at..at, self.history.iter().cloned());
            }
            messages
        };
        if let Some(tool_calls) = &self.tool_calls {
            messages.push(Message::new(
                MessageRole::Assistant,
                MessageContent::ToolCalls(tool_calls.clone()),
            ))
        }
        if self.chart_hint && self.role().structured_output().is_none() {
            append_chart_hint(&mut messages);
        }
        Ok(messages)
    }

    pub fn echo_messages(&self) -> String {
        if let Some(session) = self.session(&self.session) {
            session.echo_messages(self)
        } else {
            self.role().echo_messages(self)
        }
    }

    pub fn role(&self) -> &Role {
        &self.role
    }

    /// Refuses a message whose images the model cannot take or that exceed
    /// the per-request limits. Runs before anything is sent so a refusal
    /// never reaches the session.
    pub fn guard_images(&self) -> Result<()> {
        guard_medias(&self.medias, self.role().model())
    }

    pub fn app_config(&self) -> &AppConfig {
        &self.app_config
    }

    pub fn set_role_model(&mut self, model: Model) {
        self.role.set_model(model);
    }

    pub fn session<'a>(&self, session: &'a Option<Session>) -> Option<&'a Session> {
        if self.with_session {
            session.as_ref()
        } else {
            None
        }
    }

    /// Re-captures `ctx.session` in place of the snapshot taken at
    /// construction. Session compression mutates the ctx's session, not the
    /// snapshot, so an input that outlives a compression must refresh before
    /// building its next request or it re-sends the pre-compression history.
    pub fn refresh_session(&mut self, ctx: &RequestContext) {
        self.session = ctx.session.clone();
    }

    pub fn session_mut<'a>(&self, session: &'a mut Option<Session>) -> Option<&'a mut Session> {
        if self.with_session {
            session.as_mut()
        } else {
            None
        }
    }

    pub fn with_session(&self) -> bool {
        self.with_session
    }

    pub fn with_agent(&self) -> bool {
        self.with_agent
    }

    pub fn summary(&self) -> String {
        let text: String = render_image_slots(&self.text, self.medias.len())
            .trim()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if text.width_cjk() > SUMMARY_MAX_WIDTH {
            let mut sum_width = 0;
            let mut chars = vec![];
            for c in text.chars() {
                sum_width += c.width_cjk().unwrap_or(1);
                if sum_width > SUMMARY_MAX_WIDTH - 3 {
                    chars.extend(['.', '.', '.']);
                    break;
                }
                chars.push(c);
            }
            chars.into_iter().collect()
        } else {
            text
        }
    }

    pub fn raw(&self) -> String {
        self.raw_with(render_image_slots)
    }

    /// `raw` with the image positions dropped rather than shown.
    pub fn raw_without_image_slots(&self) -> String {
        self.raw_with(|text, _| strip_image_slots(text))
    }

    fn raw_with(&self, show_slots: fn(&str, usize) -> String) -> String {
        let (text, files) = &self.raw;
        let mut segments: Vec<String> = files.iter().map(|f| strip_image_slots(f)).collect();
        if !segments.is_empty() {
            segments.insert(0, ".file".into());
        }
        if !text.is_empty() {
            if !segments.is_empty() {
                segments.push("--".into());
            }
            segments.push(show_slots(text, self.medias.len()));
        }
        segments.join(" ")
    }

    pub fn render(&self) -> String {
        let text = render_image_slots(&self.text(), self.medias.len());
        if self.medias.is_empty() {
            return text;
        }
        let tail_text = if text.is_empty() {
            String::new()
        } else {
            format!(" -- {text}")
        };
        let files: Vec<String> = self
            .medias
            .iter()
            .cloned()
            .map(|url| resolve_data_url(&self.data_urls, url))
            .collect();
        format!(".file {}{}", files.join(" "), tail_text)
    }

    /// `typed_content`, then the steer handoff, when there is one, as a part of its own.
    pub fn message_content(&self) -> MessageContent {
        let content = self.typed_content();
        if self.steer_handoff.is_empty() {
            return content;
        }
        let steers: Vec<&str> = self
            .steer_handoff
            .iter()
            .map(|(_, text)| text.as_str())
            .collect();
        let handoff = MessageContentPart::Text {
            text: format!("{STEER_HANDOFF_PREAMBLE}\n\n{}", steers.join("\n\n")),
        };
        match content {
            MessageContent::Text(text) if text.is_empty() => MessageContent::Array(vec![handoff]),
            MessageContent::Text(text) => {
                MessageContent::Array(vec![MessageContentPart::Text { text }, handoff])
            }
            MessageContent::Array(mut parts) => {
                parts.push(handoff);
                MessageContent::Array(parts)
            }
            tool_calls @ MessageContent::ToolCalls(_) => tool_calls,
        }
    }

    /// Splits the text at each `IMAGE_SLOT`, the i-th slot taking the i-th
    /// image. Slots beyond the images are dropped; images without a slot
    /// follow the text, as `.file` has always sent them. A cached prefix
    /// leads as a part of its own, never joined to the text.
    fn typed_content(&self) -> MessageContent {
        let text = self.text_with_preamble();
        let mut parts: Vec<MessageContentPart> = self
            .cached_prefix
            .iter()
            .map(|prefix| MessageContentPart::Text {
                text: prefix.clone(),
            })
            .collect();
        let leading = parts.len();
        if self.medias.is_empty() {
            let text = strip_image_slots(&text);
            if leading == 0 {
                return MessageContent::Text(text);
            }
            if !text.is_empty() {
                parts.push(MessageContentPart::Text { text });
            }
            return MessageContent::Array(parts);
        }
        let image_part = |url: &String| MessageContentPart::ImageUrl {
            image_url: ImageUrl { url: url.clone() },
        };
        let mut medias = self.medias.iter();
        let mut pending = String::new();
        for (index, piece) in text.split(IMAGE_SLOT).enumerate() {
            if index > 0
                && let Some(url) = medias.next()
            {
                push_trimmed_text(&mut parts, &pending);
                pending.clear();
                parts.push(image_part(url));
            }
            pending.push_str(piece);
        }
        if parts.len() > leading {
            push_trimmed_text(&mut parts, &pending);
        } else if !self.text.is_empty() || self.request_preamble.is_some() {
            parts.push(MessageContentPart::Text { text: pending });
        }
        parts.extend(medias.map(image_part));
        MessageContent::Array(parts)
    }
}

fn push_trimmed_text(parts: &mut Vec<MessageContentPart>, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        parts.push(MessageContentPart::Text { text: text.into() });
    }
}

fn resolve_role(ctx: &RequestContext, role: Option<Role>) -> Result<(Role, bool, bool)> {
    match role {
        Some(v) => Ok((v, false, false)),
        None => Ok((
            ctx.extract_role(ctx.app.config.as_ref())?,
            ctx.session.is_some(),
            ctx.agent.is_some(),
        )),
    }
}

/// Only the root conversation, whose replies the transcript draws, gets the
/// hint. Spawned agents run under a `self_agent_id`, and internal one-shots
/// (summaries, titles, graph nodes) pass their own role to `from_str`, so
/// both are left out. `attached_with_role` builds a turn of the conversation
/// itself (the graph session turn), so it keeps the hint.
fn chart_hint(ctx: &RequestContext) -> bool {
    ctx.app.config.tui_chart_hint && ctx.self_agent_id.is_none() && ctx.ui_kind() == UiKind::Tui
}

/// The hint goes on the request only, never into the session, so a session
/// resumed outside the TUI does not carry it. Every turn appends the same
/// bytes, so a cached system prompt still hits.
fn append_chart_hint(messages: &mut Vec<Message>) {
    match messages.first_mut() {
        Some(Message {
            role: MessageRole::System,
            content: MessageContent::Text(text),
        }) => {
            text.push_str("\n\n");
            text.push_str(TUI_CHART_HINT);
        }
        _ => messages.insert(
            0,
            Message::new(
                MessageRole::System,
                MessageContent::Text(TUI_CHART_HINT.to_string()),
            ),
        ),
    }
}

struct CapturedInputConfig {
    stream_enabled: bool,
    session: Option<Session>,
    rag: Option<Arc<Rag>>,
    functions: Option<Vec<FunctionDeclaration>>,
    agent_prompt_cache_ttl: Option<String>,
    is_subordinate: bool,
}

fn capture_input_config(ctx: &RequestContext, role: &Role) -> CapturedInputConfig {
    CapturedInputConfig {
        stream_enabled: ctx.app.config.stream,
        session: ctx.session.clone(),
        rag: ctx.rag.clone(),
        functions: ctx.select_functions(role),
        agent_prompt_cache_ttl: agent_prompt_cache_ttl(ctx),
        is_subordinate: is_subordinate(ctx),
    }
}

fn agent_prompt_cache_ttl(ctx: &RequestContext) -> Option<String> {
    ctx.agent
        .as_ref()
        .and_then(|agent| agent.prompt_cache_ttl())
        .map(str::to_string)
}

fn is_subordinate(ctx: &RequestContext) -> bool {
    ctx.self_agent_id.is_some() || ctx.in_graph_llm_node
}

/// The TTL a request asks for, or None for the provider default (5m). A
/// global value other than "1h" is a hard off switch. Otherwise the node's
/// setting wins over the agent's, then a global "1h" applies to everyone,
/// and with nothing set a root gets 1h while a subordinate gets 5m. A
/// setting other than "1h" counts as 5m.
fn resolve_prompt_cache_ttl(
    long_lived: bool,
    global: Option<&str>,
    agent: Option<&str>,
    node: Option<&str>,
    is_subordinate: bool,
) -> Option<String> {
    if !long_lived || global.is_some_and(|ttl| ttl != EXTENDED_PROMPT_CACHE_TTL) {
        return None;
    }
    let extended = match node.or(agent) {
        Some(ttl) => ttl == EXTENDED_PROMPT_CACHE_TTL,
        None => global.is_some() || !is_subordinate,
    };
    extended.then(|| EXTENDED_PROMPT_CACHE_TTL.to_string())
}

/// Whether the moving history breakpoints drop to the default TTL while the
/// stable ones keep `resolved`. It only ever shortens: with no extended TTL
/// resolved there is nothing to drop, and any value other than "1h" counts
/// as 5m.
fn history_uses_default_ttl(resolved: Option<&str>, history: Option<&str>) -> bool {
    resolved.is_some() && history.is_some_and(|ttl| ttl != EXTENDED_PROMPT_CACHE_TTL)
}

type ResolvePathsOutput = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    bool,
);

fn resolve_paths(
    loaders: &HashMap<String, String>,
    paths: Vec<String>,
) -> Result<ResolvePathsOutput> {
    let mut raw_paths = IndexSet::new();
    let mut local_paths = IndexSet::new();
    let mut remote_urls = IndexSet::new();
    let mut external_cmds = IndexSet::new();
    let mut protocol_paths = IndexSet::new();
    let mut with_last_reply = false;
    for path in paths {
        if path == "%%" {
            with_last_reply = true;
            raw_paths.insert(path);
        } else if path.starts_with('`') && path.len() > 2 && path.ends_with('`') {
            external_cmds.insert(path[1..path.len() - 1].to_string());
            raw_paths.insert(path);
        } else if is_url(&path) {
            if path.strip_suffix("**").is_some() {
                bail!("Invalid website '{path}'");
            }
            remote_urls.insert(path.clone());
            raw_paths.insert(path);
        } else if is_loader_protocol(loaders, &path) {
            protocol_paths.insert(path.clone());
            raw_paths.insert(path);
        } else {
            let resolved_path = resolve_home_dir(&path);
            let absolute_path = to_absolute_path(&resolved_path)
                .with_context(|| format!("Invalid path '{path}'"))?;
            local_paths.insert(resolved_path);
            raw_paths.insert(absolute_path);
        }
    }
    Ok((
        raw_paths.into_iter().collect(),
        local_paths.into_iter().collect(),
        remote_urls.into_iter().collect(),
        external_cmds.into_iter().collect(),
        protocol_paths.into_iter().collect(),
        with_last_reply,
    ))
}

/// Runs a backtick document command and returns what it wrote, stderr
/// folded in and an error message standing in for output it could not
/// produce. Under the full-screen UI the only stdin is the raw tty the
/// event stream owns, so the command gets none, and the wait is a poll
/// the turn's abort can interrupt: dropping the future kills the child.
async fn run_document_command(cmd: &str) -> String {
    if !crate::tui::active() {
        return duct::cmd(&SHELL.cmd, [SHELL.arg.as_str(), cmd])
            .stderr_to_stdout()
            .unchecked()
            .read()
            .unwrap_or_else(|err| err.to_string());
    }
    match run_document_command_under_tui(cmd).await {
        Ok(text) => text,
        Err(err) => err.to_string(),
    }
}

/// The output pipe is ours rather than duct's: duct reaps the shell the
/// moment it exits, and a reaped pid may be reused, so from then on no
/// group could safely be signalled. Here the shell is reaped only once
/// it has exited AND the pipe has hit EOF; until both hold it stays a
/// zombie, and its pid, which is also its group id, is the drop's to
/// signal.
async fn run_document_command_under_tui(cmd: &str) -> std::io::Result<String> {
    let (mut reader, writer) = std::io::pipe()?;
    let child = {
        let mut command = std::process::Command::new(&SHELL.cmd);
        command
            .args([SHELL.arg.as_str(), cmd])
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        // The command keeps its copies of the write end until it drops
        // here; after that only the processes hold the pipe open.
        command.spawn()?
    };
    let mut child = KillOnDrop(Some(child));
    let output = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map(|_| bytes)
    });
    while !(child.exited()? && output.is_finished()) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    child.reap()?;
    let bytes = output.await.map_err(std::io::Error::other)??;
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches(['\n', '\r'])
        .to_string())
}

/// A document command that does not outlive the future waiting on it.
/// On unix the shell leads its own process group and the drop signals
/// the whole group, so the kill also reaches whatever the shell spawned;
/// killing the shell alone would leave those orphans holding the output
/// pipe. The shell inside is never reaped while the guard is armed, so
/// an exited shell is a zombie whose pid cannot be reused, and the drop
/// signals the group named by that pid unconditionally. The one escape
/// is a grandchild that left the group with setsid: it is neither
/// signalled nor waited on. The drop blocks its thread, a tokio worker
/// when a turn is aborted, until the just-killed shell is reaped; the
/// wait has no bound, but a SIGKILLed shell is reapable at once.
struct KillOnDrop(Option<std::process::Child>);

impl KillOnDrop {
    fn child(&mut self) -> &mut std::process::Child {
        self.0
            .as_mut()
            .expect("the child is only taken by reap or drop")
    }

    /// Whether the shell has exited. On unix this peeks without reaping,
    /// so the shell stays a zombie and its pid stays ours.
    fn exited(&mut self) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            Ok(exited_unreaped(self.child().id() as libc::pid_t))
        }
        #[cfg(not(unix))]
        {
            Ok(self.child().try_wait()?.is_some())
        }
    }

    /// Reaps a shell that has exited and whose pipe has closed, and
    /// disarms the guard: its pid may now belong to another process, so
    /// nothing is signalled later.
    fn reap(mut self) -> std::io::Result<()> {
        let mut child = self.0.take().expect("reap runs once");
        child.wait().map(drop)
    }
}

/// Whether our child `pid` has exited and is still waiting to be reaped.
/// A pid that is no child of ours any more counts as exited.
#[cfg(unix)]
fn exited_unreaped(pid: libc::pid_t) -> bool {
    // SAFETY: all-zero bytes are a valid `siginfo_t`, and `waitid` only
    // writes into it; with WNOHANG a pid that has not exited leaves
    // `si_pid` at zero.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `info` is a live, writable `siginfo_t`.
        if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) } == 0 {
            // SAFETY: `si_pid` is valid for a child-state report.
            return unsafe { info.si_pid() } != 0;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return true;
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        {
            // SAFETY: killpg has no memory-safety preconditions. Nothing
            // has reaped the shell yet, so it is running or a zombie and
            // its pid, which is also its group id, cannot have been
            // reused: the group signalled is the one it leads, however
            // long ago it exited.
            let _ = unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        }
        let _ = child.kill();
        // Only the shell is waited on. A grandchild that left the group
        // with setsid survives the signal, closes the pipe in its own
        // time, and nothing waits on it.
        let _ = child.wait();
    }
}

async fn load_documents(
    loaders: &HashMap<String, String>,
    local_paths: Vec<String>,
    remote_urls: Vec<String>,
    external_cmds: Vec<String>,
    protocol_paths: Vec<String>,
) -> Result<(
    Vec<(&'static str, String, String)>,
    Vec<String>,
    HashMap<String, String>,
)> {
    let mut files = vec![];
    let mut medias = vec![];
    let mut data_urls = HashMap::new();

    for cmd in external_cmds {
        let output = run_document_command(&cmd).await;
        files.push(("CMD", cmd, output));
    }

    let local_files = expand_glob_paths(&local_paths, true).await?;
    for file_path in local_files {
        if is_supported_image_path(&file_path) {
            let contents = prepare_image_file_blocking(file_path.as_str().into())
                .await
                .with_context(|| format!("Unable to read media '{file_path}'"))?
                .to_data_url();
            data_urls.insert(sha256(&contents), file_path);
            medias.push(contents)
        } else {
            let document = load_file(loaders, &file_path)
                .await
                .with_context(|| format!("Unable to read file '{file_path}'"))?;
            files.push(("FILE", file_path, document.contents));
        }
    }

    for file_url in remote_urls {
        let (contents, extension) = fetch_with_loaders(loaders, &file_url, true)
            .await
            .with_context(|| format!("Failed to load url '{file_url}'"))?;
        if extension == MEDIA_URL_EXTENSION {
            data_urls.insert(sha256(&contents), file_url);
            medias.push(contents)
        } else {
            files.push(("URL", file_url, contents));
        }
    }

    for protocol_path in protocol_paths {
        let documents = load_protocol_path(loaders, &protocol_path)
            .await
            .with_context(|| format!("Failed to load from '{protocol_path}'"))?;
        files.extend(
            documents
                .into_iter()
                .map(|document| ("FROM", document.path, document.contents)),
        );
    }

    Ok((files, medias, data_urls))
}

pub fn resolve_data_url(data_urls: &HashMap<String, String>, data_url: String) -> String {
    if data_url.starts_with("data:") {
        let hash = sha256(&data_url);
        if let Some(path) = data_urls.get(&hash) {
            return path.to_string();
        }
        data_url
    } else {
        data_url
    }
}

pub fn vision_unsupported_message(model: &Model) -> String {
    format!(
        "The model '{}' does not accept images. Switch to a vision-capable model, or set 'supports_vision: true' on this model in your config if it does support them.",
        model.id()
    )
}

fn guard_medias(medias: &[String], model: &Model) -> Result<()> {
    if medias.is_empty() {
        return Ok(());
    }
    if !model.supports_vision() {
        bail!("{}", vision_unsupported_message(model));
    }
    let base64_bytes: usize = medias.iter().map(|url| data_url_base64_len(url)).sum();
    if medias.len() > MAX_REQUEST_IMAGES || base64_bytes > MAX_REQUEST_IMAGE_BASE64_BYTES {
        const MB: f64 = 1024.0 * 1024.0;
        bail!(
            "This message carries {} images ({:.1} MB); the limit is {MAX_REQUEST_IMAGES} images and {} MB per request.",
            medias.len(),
            base64_bytes as f64 / MB,
            MAX_REQUEST_IMAGE_BASE64_BYTES as f64 / MB
        );
    }
    Ok(())
}

fn data_url_base64_len(url: &str) -> usize {
    url.split_once(',')
        .map_or(url.len(), |(_, data)| data.len())
}

const IMAGES_UNSUPPORTED_REASON: &str = "the current model does not accept images";
const IMAGES_OVER_BUDGET_REASON: &str = "older image dropped to stay within the request size limit";

/// The number of oldest history images still to refuse, consumed as history
/// images are visited oldest first.
struct ImageBudget {
    to_drop: usize,
}

impl ImageBudget {
    fn admit(&mut self) -> bool {
        if self.to_drop == 0 {
            return true;
        }
        self.to_drop -= 1;
        false
    }
}

/// Base64 sizes of the images a message carries, in the order they are sent.
fn image_sizes(message: &Message) -> Vec<usize> {
    match &message.content {
        MessageContent::Array(parts) => parts
            .iter()
            .filter_map(|part| match part {
                MessageContentPart::ImageUrl { image_url } => {
                    Some(data_url_base64_len(&image_url.url))
                }
                MessageContentPart::Text { .. } => None,
            })
            .collect(),
        MessageContent::ToolCalls(tool_calls) => tool_calls
            .tool_results
            .iter()
            .flat_map(|result| &result.attachments)
            .map(|attachment| attachment.data.len())
            .collect(),
        MessageContent::Text(_) => vec![],
    }
}

/// Counts every image in the request, the current message's included, and
/// picks how many of the oldest history images go. The cut depends only on
/// the totals, so the same history always yields the same request.
fn oldest_history_images_to_drop(messages: &[Message], current_user: Option<usize>) -> usize {
    let mut history = Vec::new();
    let mut count = 0;
    let mut bytes = 0;
    for (idx, message) in messages.iter().enumerate() {
        let sizes = image_sizes(message);
        count += sizes.len();
        bytes += sizes.iter().sum::<usize>();
        let is_history_image_message = Some(idx) != current_user
            && (message.role == MessageRole::User
                || matches!(message.content, MessageContent::ToolCalls(_)));
        if is_history_image_message {
            history.extend(sizes);
        }
    }

    let count_to_drop = history_images_to_drop(count);
    let bytes_to_drop = history_image_bytes_to_drop(bytes);
    let mut dropped = 0;
    let mut dropped_bytes = 0;
    for size in history {
        if dropped >= count_to_drop && dropped_bytes >= bytes_to_drop {
            break;
        }
        dropped += 1;
        dropped_bytes += size;
    }
    dropped
}

/// Keeps history images within what the model and the per-request limits
/// accept, replacing each dropped image with a short note. Over a limit, the
/// oldest images go in blocks (see `history_images_to_drop`) so the prompt
/// prefix providers cache does not shift on every turn. It rewrites only the
/// outgoing copy and never fails: an error here would be written into the
/// session as a failed turn. The current user message's images are never
/// dropped; `guard_medias` has already checked them on their own.
fn limit_outgoing_images(messages: &mut [Message], model: &Model, current_user: Option<usize>) {
    let vision = model.supports_vision();
    let reason = if vision {
        IMAGES_OVER_BUDGET_REASON
    } else {
        IMAGES_UNSUPPORTED_REASON
    };
    let mut budget = ImageBudget {
        to_drop: if vision {
            oldest_history_images_to_drop(messages, current_user)
        } else {
            usize::MAX
        },
    };

    for (idx, message) in messages.iter_mut().enumerate() {
        if Some(idx) == current_user {
            continue;
        }
        match &mut message.content {
            MessageContent::Array(parts) if message.role == MessageRole::User => {
                let total = parts.len();
                parts.retain(|part| {
                    !matches!(part, MessageContentPart::ImageUrl { .. }) || budget.admit()
                });
                let dropped = total - parts.len();
                if dropped > 0 {
                    parts.push(MessageContentPart::Text {
                        text: format!("[{dropped} image(s) omitted: {reason}]"),
                    });
                }
            }
            MessageContent::ToolCalls(tool_calls) => {
                for result in tool_calls.tool_results.iter_mut() {
                    let (tool_dropped, user_dropped) = result.retain_attachments(|| budget.admit());
                    if tool_dropped + user_dropped == 0 {
                        continue;
                    }
                    let mut output = json!({ "result": result.output.take() });
                    if tool_dropped > 0 {
                        output["images_omitted"] = json!(format!(
                            "{tool_dropped} image(s) from this tool were omitted: {reason}"
                        ));
                    }
                    if user_dropped > 0 {
                        output["user_images_omitted"] = json!(format!(
                            "{user_dropped} image(s) from the user's message were omitted: {reason}"
                        ));
                    }
                    result.output = output;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::structured_output::StructuredOutputSpec;
    use crate::client::{ClientConfig, ModelData};
    use crate::config::request_context::RequestContext;
    use crate::config::session::KeepPolicy;
    use crate::config::{AppState, WorkingMode};
    use crate::function::{ImageAttachment, ToolCall};
    use crate::supervisor::notification::FORCED_REPLY_RESUME_TEXT;
    use serde_json::json;
    use std::fs;
    use std::sync::Arc;
    use std::time::SystemTime;

    fn default_app_state() -> Arc<AppState> {
        Arc::new(AppState::test_default())
    }

    fn create_test_ctx() -> RequestContext {
        RequestContext::new(default_app_state(), WorkingMode::Cmd)
    }

    #[test]
    fn resolve_role_with_explicit_role() {
        let ctx = create_test_ctx();
        let role = Role::new("custom", "be helpful");
        let (resolved, with_session, with_agent) = resolve_role(&ctx, Some(role)).unwrap();
        assert_eq!(resolved.name(), "custom");
        assert!(!with_session);
        assert!(!with_agent);
    }

    #[test]
    fn resolve_role_without_role_no_session_no_agent() {
        let ctx = create_test_ctx();
        let (resolved, with_session, with_agent) = resolve_role(&ctx, None).unwrap();
        assert_eq!(resolved.name(), "");
        assert!(!with_session);
        assert!(!with_agent);
    }

    #[test]
    fn resolve_role_without_role_with_session() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let (_resolved, with_session, with_agent) = resolve_role(&ctx, None).unwrap();
        assert!(with_session);
        assert!(!with_agent);
    }

    #[test]
    fn resolve_role_explicit_role_overrides_session_flag() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let role = Role::new("explicit", "prompt");
        let (_resolved, with_session, _with_agent) = resolve_role(&ctx, Some(role)).unwrap();
        assert!(!with_session);
    }

    #[test]
    fn detached_text_input_carries_no_session_history_or_functions() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let earlier = Input::from_str(&ctx, "earlier question", None).unwrap();
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&earlier, "earlier answer")
            .unwrap();

        let detached = Input::detached_text(&ctx, "summarize the above");
        let messages = detached.build_messages().unwrap();
        assert_eq!(messages.len(), 1, "must contain only the detached text");
        assert!(messages[0].role.is_user());
        assert_eq!(messages[0].content.to_text(), "summarize the above");
        assert!(detached.declared_function_names().is_empty());
        assert!(!detached.with_session());
        assert!(!detached.with_agent());
    }

    #[test]
    fn detached_with_role_keeps_the_role_but_declares_no_functions() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut role = Role::new("classifier", "answer in json");
        role.set_model(Model::from_config("openai", &[ModelData::new("router")]).remove(0));

        let detached = Input::detached_with_role(&ctx, "decide", role);

        assert_eq!(detached.role().name(), "classifier");
        assert_eq!(detached.role().prompt(), "answer in json");
        assert_eq!(detached.role().model().id(), "openai:router");
        assert!(detached.functions.is_none());
        assert!(detached.declared_function_names().is_empty());
        assert!(!detached.with_session());
        assert!(!detached.with_agent());
        let messages = detached.build_messages().unwrap();
        assert_eq!(messages.len(), 2, "system prompt plus the detached text");
        assert_eq!(messages[1].content.to_text(), "decide");
    }

    #[test]
    fn refresh_session_rebuilds_from_compressed_session() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        for i in 0..4 {
            let question =
                Input::from_str(&ctx, &format!("question {i}: {}", "x".repeat(500)), None).unwrap();
            ctx.session
                .as_mut()
                .unwrap()
                .add_message(&question, &"y".repeat(500))
                .unwrap();
        }

        let mut input = Input::from_str(&ctx, "retry me", None).unwrap();
        let stale = serde_json::to_string(&input.build_messages().unwrap()).unwrap();

        ctx.session.as_mut().unwrap().compress(
            "recap".into(),
            KeepPolicy {
                last: 1,
                tokens: usize::MAX,
            },
        );

        assert_eq!(
            serde_json::to_string(&input.build_messages().unwrap()).unwrap(),
            stale,
            "the snapshot captured at construction must be untouched by compression"
        );

        input.refresh_session(&ctx);
        let refreshed = serde_json::to_string(&input.build_messages().unwrap()).unwrap();
        assert!(
            refreshed.len() < stale.len(),
            "a refreshed input must build a strictly smaller request after compression"
        );
    }

    #[test]
    fn refresh_session_snapshot_keeps_mesh_instance_id_same_session() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::from_str(&ctx, "hello", None).unwrap();
        assert_eq!(input.session.as_ref().unwrap().mesh_instance_id(), None);

        let id = ctx
            .session
            .as_mut()
            .unwrap()
            .ensure_mesh_instance_id()
            .to_string();
        input.refresh_session(&ctx);

        assert_eq!(
            input.session.as_ref().unwrap().mesh_instance_id(),
            Some(id.as_str()),
            "a refreshed request snapshot is the same session, not a new lineage"
        );
    }

    #[test]
    fn capture_input_config_snapshot_keeps_mesh_instance_id_same_session() {
        let mut ctx = create_test_ctx();
        let mut session = Session::default();
        let id = session.ensure_mesh_instance_id().to_string();
        ctx.session = Some(session);
        let role = Role::new("custom", "be helpful");

        let captured = capture_input_config(&ctx, &role);

        assert_eq!(
            captured.session.as_ref().unwrap().mesh_instance_id(),
            Some(id.as_str())
        );
    }

    #[test]
    fn resolve_paths_detects_last_reply_syntax() {
        let loaders = HashMap::new();
        let (_, _, _, _, _, with_last_reply) =
            resolve_paths(&loaders, vec!["%%".to_string()]).unwrap();
        assert!(with_last_reply);
    }

    #[test]
    fn resolve_paths_detects_url() {
        let loaders = HashMap::new();
        let (_, local, remote, _, _, _) =
            resolve_paths(&loaders, vec!["https://example.com".to_string()]).unwrap();
        assert!(local.is_empty());
        assert_eq!(remote, vec!["https://example.com"]);
    }

    #[test]
    fn resolve_paths_detects_external_command() {
        let loaders = HashMap::new();
        let (_, _, _, external, _, _) =
            resolve_paths(&loaders, vec!["`echo hello`".to_string()]).unwrap();
        assert_eq!(external, vec!["echo hello"]);
    }

    #[test]
    fn resolve_paths_empty_input() {
        let loaders = HashMap::new();
        let (raw, local, remote, external, protocol, with_last) =
            resolve_paths(&loaders, vec![]).unwrap();
        assert!(raw.is_empty());
        assert!(local.is_empty());
        assert!(remote.is_empty());
        assert!(external.is_empty());
        assert!(protocol.is_empty());
        assert!(!with_last);
    }

    #[test]
    fn resolve_paths_rejects_url_with_glob_suffix() {
        let loaders = HashMap::new();
        let result = resolve_paths(&loaders, vec!["https://example.com**".to_string()]);
        assert!(result.is_err());
    }

    #[test]
    fn resolve_paths_mixed_inputs() {
        let loaders = HashMap::new();
        let paths = vec![
            "%%".to_string(),
            "https://example.com".to_string(),
            "`ls`".to_string(),
        ];
        let (_, _, remote, external, _, with_last) = resolve_paths(&loaders, paths).unwrap();
        assert!(with_last);
        assert_eq!(remote.len(), 1);
        assert_eq!(external.len(), 1);
    }

    #[test]
    fn input_from_str_captures_text() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "hello world", None).unwrap();
        assert_eq!(input.text(), "hello world");
    }

    #[test]
    fn input_from_str_with_explicit_role() {
        let ctx = create_test_ctx();
        let role = Role::new("pirate", "you are a pirate");
        let input = Input::from_str(&ctx, "ahoy", Some(role)).unwrap();
        assert_eq!(input.role().name(), "pirate");
        assert!(!input.with_agent());
    }

    #[test]
    fn input_from_str_captures_stream_from_config() {
        let mut state = AppState::test_default();
        let mut config = (*state.config).clone();
        config.stream = false;
        state.config = Arc::new(config);
        let ctx = RequestContext::new(Arc::new(state), WorkingMode::Cmd);
        let input = Input::from_str(&ctx, "test", None).unwrap();
        assert!(!input.stream_enabled);
    }

    #[test]
    fn input_is_empty_with_no_text_and_no_medias() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "", None).unwrap();
        assert!(input.is_empty());
    }

    #[test]
    fn input_is_not_empty_with_text() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "hello", None).unwrap();
        assert!(!input.is_empty());
    }

    #[test]
    fn input_set_text_changes_text() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "original", None).unwrap();
        input.set_text("modified".to_string());
        assert_eq!(input.text(), "modified");
    }

    #[test]
    fn input_text_returns_patched_when_set() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "original", None).unwrap();
        input.patched_text = Some("patched".to_string());
        assert_eq!(input.text(), "patched");
    }

    #[test]
    fn input_clear_patch_restores_original() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "original", None).unwrap();
        input.patched_text = Some("patched".to_string());
        input.clear_patch();
        assert_eq!(input.text(), "original");
    }

    #[test]
    fn input_bare_text_ignores_patch() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "original", None).unwrap();
        input.set_patched_text("patched");
        assert_eq!(input.text(), "patched");
        assert_eq!(input.bare_text(), "original");
    }

    #[test]
    fn input_set_continue_output_accumulates() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "test", None).unwrap();
        assert!(input.continue_output().is_none());
        input.set_continue_output("first ");
        assert_eq!(input.continue_output(), Some("first "));
        input.set_continue_output("second");
        assert_eq!(input.continue_output(), Some("first second"));
    }

    #[test]
    fn input_set_regenerate_sets_flag_and_clears_tool_calls() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "test", None).unwrap();
        let role = input.role().clone();
        assert!(!input.regenerate());
        input.set_regenerate(role);
        assert!(input.regenerate());
        assert!(input.tool_calls().is_none());
    }

    #[test]
    fn input_summary_truncates_long_text() {
        let ctx = create_test_ctx();
        let long_text = "a".repeat(200);
        let input = Input::from_str(&ctx, &long_text, None).unwrap();
        let summary = input.summary();
        assert!(summary.len() < 200);
        assert!(summary.ends_with("..."));
    }

    #[test]
    fn input_summary_preserves_short_text() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "short", None).unwrap();
        assert_eq!(input.summary(), "short");
    }

    #[test]
    fn input_raw_with_no_files() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "hello", None).unwrap();
        assert_eq!(input.raw(), "hello");
    }

    #[test]
    fn input_render_with_no_medias() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "hello", None).unwrap();
        assert_eq!(input.render(), "hello");
    }

    #[test]
    fn input_with_agent_false_when_no_agent() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", None).unwrap();
        assert!(!input.with_agent());
    }

    #[test]
    fn input_session_returns_none_when_with_session_false() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", Some(Role::new("r", "p"))).unwrap();
        let session = Some(Session::default());
        assert!(input.session(&session).is_none());
    }

    #[test]
    fn input_session_returns_some_when_with_session_true() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let input = Input::from_str(&ctx, "test", None).unwrap();
        let session = Some(Session::default());
        assert!(input.session(&session).is_some());
    }

    fn prompt_cache_ttl_of(input: &Input) -> Option<String> {
        input
            .prepare_completion_data(input.role().model(), false)
            .unwrap()
            .prompt_cache_ttl
    }

    #[test]
    fn root_session_turn_requests_the_extended_prompt_cache_ttl() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let input = Input::from_str(&ctx, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&input).as_deref(), Some("1h"));
    }

    #[test]
    fn sessionless_and_detached_inputs_keep_the_default_prompt_cache_ttl() {
        let mut ctx = create_test_ctx();
        let sessionless = Input::from_str(&ctx, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&sessionless), None);

        ctx.session = Some(Session::default());
        let detached = Input::detached_with_role(&ctx, "test", Role::new("r", "p"));
        assert_eq!(prompt_cache_ttl_of(&detached), None);
    }

    fn session_seated_child_of(parent: &RequestContext) -> RequestContext {
        let mut child = RequestContext::new_for_child(
            Arc::clone(&parent.app),
            parent,
            1,
            Arc::new(crate::supervisor::mailbox::Inbox::new()),
            "agent_test_1".to_string(),
        );
        child.session = Some(Session::default());
        child
    }

    #[test]
    fn spawned_child_session_turn_requests_the_default_prompt_cache_ttl() {
        let child = session_seated_child_of(&create_test_ctx());
        let input = Input::from_str(&child, "test", None).unwrap();
        assert!(input.with_session());
        assert_eq!(prompt_cache_ttl_of(&input), None);
    }

    fn with_agent_prompt_cache_ttl(mut ctx: RequestContext, ttl: &str) -> RequestContext {
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "test-agent".to_string(),
            prompt_cache_ttl: Some(ttl.to_string()),
            ..AgentConfig::default()
        }));
        ctx
    }

    #[test]
    fn agent_prompt_cache_ttl_1h_extends_its_child_turns() {
        let child = with_agent_prompt_cache_ttl(session_seated_child_of(&create_test_ctx()), "1h");
        let input = Input::from_str(&child, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&input).as_deref(), Some("1h"));
    }

    #[test]
    fn node_prompt_cache_ttl_1h_extends_a_graph_llm_node() {
        let mut ctx = create_test_ctx();
        ctx.in_graph_llm_node = true;
        let role = Some(Role::new("r", "p"));
        let default = Input::from_str(&ctx, "test", role.clone())
            .unwrap()
            .long_lived_with_ttl(None);
        assert_eq!(prompt_cache_ttl_of(&default), None);

        let extended = Input::from_str(&ctx, "test", role)
            .unwrap()
            .long_lived_with_ttl(Some("1h".to_string()));
        assert_eq!(prompt_cache_ttl_of(&extended).as_deref(), Some("1h"));
    }

    #[test]
    fn history_uses_default_ttl_only_shortens_an_extended_ttl() {
        let cases: &[(Option<&str>, Option<&str>, bool)] = &[
            (None, Some("5m"), false),
            (Some("1h"), None, false),
            (Some("1h"), Some("5m"), true),
            (Some("1h"), Some("1h"), false),
            (Some("1h"), Some("bogus"), true),
        ];
        for &(resolved, history, expected) in cases {
            assert_eq!(
                history_uses_default_ttl(resolved, history),
                expected,
                "resolved={resolved:?} history={history:?}"
            );
        }
    }

    #[test]
    fn node_prompt_cache_history_ttl_reaches_the_completion_data() {
        let graph_node_ctx = |global: Option<&str>| {
            let mut app = AppState::test_default();
            app.config = Arc::new(AppConfig {
                prompt_cache_ttl: global.map(str::to_string),
                ..AppConfig::default()
            });
            let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
            ctx.in_graph_llm_node = true;
            ctx
        };
        let data_of = |ctx: &RequestContext| {
            let input = Input::from_str(ctx, "test", Some(Role::new("r", "p")))
                .unwrap()
                .long_lived_with_ttl(Some("1h".to_string()))
                .with_history_cache_ttl(Some("5m".to_string()));
            let data = input
                .prepare_completion_data(input.role().model(), false)
                .unwrap();
            (data.prompt_cache_ttl, data.history_uses_default_ttl)
        };

        assert_eq!(
            data_of(&graph_node_ctx(None)),
            (Some("1h".to_string()), true)
        );
        assert_eq!(data_of(&graph_node_ctx(Some("5m"))), (None, false));
    }

    #[test]
    fn global_prompt_cache_ttl_1h_extends_spawned_child_turns() {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            prompt_cache_ttl: Some("1h".to_string()),
            ..AppConfig::default()
        });
        let ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let child = session_seated_child_of(&ctx);
        let input = Input::from_str(&child, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&input).as_deref(), Some("1h"));
    }

    #[test]
    fn resolve_prompt_cache_ttl_precedence() {
        type Case<'a> = (
            bool,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            bool,
            Option<&'a str>,
        );
        let cases: &[Case] = &[
            (true, None, None, None, false, Some("1h")),
            (true, None, None, None, true, None),
            (false, None, Some("1h"), Some("1h"), false, None),
            (true, Some("5m"), Some("1h"), Some("1h"), false, None),
            (true, Some("10m"), None, None, false, None),
            (true, Some("1h"), None, None, true, Some("1h")),
            (true, Some("1h"), Some("5m"), None, true, None),
            (true, Some("1h"), None, Some("5m"), false, None),
            (true, None, Some("1h"), None, true, Some("1h")),
            (true, None, Some("5m"), None, false, None),
            (true, None, Some("1h"), Some("5m"), true, None),
            (true, None, Some("5m"), Some("1h"), true, Some("1h")),
        ];
        for &(long_lived, global, agent, node, is_subordinate, expected) in cases {
            assert_eq!(
                resolve_prompt_cache_ttl(long_lived, global, agent, node, is_subordinate)
                    .as_deref(),
                expected,
                "long_lived={long_lived} global={global:?} agent={agent:?} node={node:?} \
                 is_subordinate={is_subordinate}"
            );
        }
    }

    #[test]
    fn explicit_role_input_requests_the_extended_ttl_only_when_marked_long_lived() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let one_shot = Input::from_str(&ctx, "test", Some(Role::new("r", "p"))).unwrap();
        assert_eq!(prompt_cache_ttl_of(&one_shot), None);

        let marked = Input::from_str(&ctx, "test", Some(Role::new("r", "p")))
            .unwrap()
            .long_lived_with_ttl(None);
        assert_eq!(prompt_cache_ttl_of(&marked).as_deref(), Some("1h"));
    }

    #[test]
    fn detached_text_keeps_the_default_prompt_cache_ttl() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let detached = Input::detached_text(&ctx, "test");
        assert_eq!(prompt_cache_ttl_of(&detached), None);
    }

    #[test]
    fn prompt_cache_ttl_knob_set_to_5m_keeps_the_default_ttl() {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            prompt_cache_ttl: Some("5m".to_string()),
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.session = Some(Session::default());
        let input = Input::from_str(&ctx, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&input), None);

        let child = session_seated_child_of(&ctx);
        let child_input = Input::from_str(&child, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&child_input), None);

        let opted_in_child = with_agent_prompt_cache_ttl(session_seated_child_of(&ctx), "1h");
        let opted_in_input = Input::from_str(&opted_in_child, "test", None).unwrap();
        assert_eq!(prompt_cache_ttl_of(&opted_in_input), None);

        let marked = Input::from_str(&ctx, "test", Some(Role::new("r", "p")))
            .unwrap()
            .long_lived_with_ttl(Some("1h".to_string()));
        assert_eq!(prompt_cache_ttl_of(&marked), None);
    }

    fn structured_spec() -> StructuredOutputSpec {
        StructuredOutputSpec {
            name: "answer".to_string(),
            schema: json!({"type": "object"}),
        }
    }

    fn structured_model(supports_structured_output: bool) -> Model {
        let mut data = ModelData::new("structured");
        data.supports_function_calling = true;
        data.supports_structured_output = supports_structured_output;
        Model::from_config("openai", &[data]).remove(0)
    }

    fn structured_input(
        spec: Option<StructuredOutputSpec>,
        supports_structured_output: bool,
        functions: Option<Vec<FunctionDeclaration>>,
    ) -> Input {
        let mut input = Input::from_str(&create_test_ctx(), "test", None).unwrap();
        input.set_role_model(structured_model(supports_structured_output));
        input.role.set_structured_output(spec);
        input.functions = functions;
        input
    }

    #[test]
    fn prepare_completion_data_gates_structured_output_on_spec_and_model_flag() {
        let cases = [
            (None, true, None),
            (Some(structured_spec()), false, None),
            (Some(structured_spec()), true, Some(structured_spec())),
        ];
        for (spec, flag, expected) in cases {
            for functions in [None, Some(vec![declaration("lookup")])] {
                let input = structured_input(spec.clone(), flag, functions);
                let model = input.role().model().clone();

                let data = input.prepare_completion_data(&model, false).unwrap();
                let baseline = input
                    .without_structured_output()
                    .prepare_completion_data(&model, false)
                    .unwrap();

                assert_eq!(
                    data.structured_output, expected,
                    "spec {spec:?} flag {flag}"
                );
                assert_eq!(
                    format!("{:?}", data.functions),
                    format!("{:?}", baseline.functions)
                );
                assert!(baseline.structured_output.is_none());
            }
        }
    }

    fn structured_clients() -> Arc<AppConfig> {
        Arc::new(AppConfig {
            clients: vec![
                ClientConfig::OpenAIConfig(Default::default()),
                ClientConfig::CohereConfig(Default::default()),
            ],
            ..AppConfig::default()
        })
    }

    #[test]
    fn native_structured_output_requires_spec_model_flag_and_client_dialect() {
        let app_config = structured_clients();
        let client_for = |client_name: &str, flag: bool| {
            let mut data = ModelData::new("structured");
            data.supports_structured_output = flag;
            init_client(
                &app_config,
                Model::from_config(client_name, &[data]).remove(0),
            )
            .unwrap()
        };
        let with_spec = structured_input(Some(structured_spec()), true, None);
        let without_spec = structured_input(None, true, None);

        assert_eq!(
            with_spec.native_structured_output(client_for("openai", true).as_ref()),
            Some(SchemaDialect::OpenAiStrict)
        );
        assert_eq!(
            with_spec.native_structured_output(client_for("openai", false).as_ref()),
            None
        );
        assert_eq!(
            without_spec.native_structured_output(client_for("openai", true).as_ref()),
            None
        );
        assert_eq!(
            with_spec.native_structured_output(client_for("cohere", true).as_ref()),
            None
        );
    }

    #[test]
    fn without_structured_output_clears_only_the_spec() {
        let input = structured_input(Some(structured_spec()), true, Some(vec![declaration("f")]));

        let stripped = input.without_structured_output();

        assert!(stripped.role().structured_output().is_none());
        assert_eq!(input.role().structured_output(), Some(&structured_spec()));
        assert_eq!(stripped.role().model().id(), input.role().model().id());
        assert_eq!(
            format!("{:?}", stripped.functions),
            format!("{:?}", input.functions)
        );
        assert_eq!(
            format!("{:?}", stripped.build_messages().unwrap()),
            format!("{:?}", input.build_messages().unwrap())
        );
        assert_eq!(stripped.text(), input.text());
    }

    #[test]
    fn set_role_model_swaps_model_preserving_with_session() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::from_str(&ctx, "test", None).unwrap();
        assert!(input.with_session());
        input.set_role_model(Model::new("provider", "compress-model"));
        assert_eq!(input.role().model().id(), "provider:compress-model");
        assert!(input.with_session());
    }

    #[test]
    fn is_supported_image_path_recognizes_image_extensions() {
        assert!(is_supported_image_path("photo.png"));
        assert!(is_supported_image_path("photo.jpeg"));
        assert!(is_supported_image_path("photo.jpg"));
        assert!(is_supported_image_path("photo.webp"));
        assert!(is_supported_image_path("photo.gif"));
        assert!(is_supported_image_path("PHOTO.PNG"));
    }

    #[test]
    fn is_supported_image_path_rejects_non_image_extensions() {
        assert!(!is_supported_image_path("file.txt"));
        assert!(!is_supported_image_path("file.rs"));
        assert!(!is_supported_image_path("file.pdf"));
    }

    #[test]
    fn resolve_data_url_returns_path_for_known_hash() {
        let mut data_urls = HashMap::new();
        let data_url = "data:image/png;base64,abc123";
        let hash = sha256(data_url);
        data_urls.insert(hash, "/path/to/image.png".to_string());
        let result = resolve_data_url(&data_urls, data_url.to_string());
        assert_eq!(result, "/path/to/image.png");
    }

    #[test]
    fn resolve_data_url_returns_original_for_non_data_url() {
        let data_urls = HashMap::new();
        let result = resolve_data_url(&data_urls, "https://example.com/image.png".to_string());
        assert_eq!(result, "https://example.com/image.png");
    }

    fn run_async<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn from_files_loads_single_text_file() {
        let dir = env::temp_dir().join(format!(
            "coyote-input-test-{}",
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        create_dir_all(&dir).unwrap();
        let file_path = dir.join("test.txt");
        fs::write(&file_path, "file content here").unwrap();

        let ctx = create_test_ctx();
        let input = run_async(Input::from_files(
            &ctx,
            "question",
            vec![file_path.to_string_lossy().to_string()],
            None,
        ))
        .unwrap();

        assert!(input.text().contains("file content here"));
        assert!(input.text().contains("question"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_files_strips_image_slots_from_loaded_documents() {
        let dir = env::temp_dir().join(format!(
            "coyote-input-slot-test-{}",
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        create_dir_all(&dir).unwrap();
        let file_path = dir.join("doc.txt");
        fs::write(&file_path, format!("before{IMAGE_SLOT}after")).unwrap();

        let ctx = create_test_ctx();
        let input = run_async(Input::from_files(
            &ctx,
            "question",
            vec![file_path.to_string_lossy().to_string()],
            None,
        ))
        .unwrap();

        assert!(input.text().contains("beforeafter"));
        assert!(!input.text().contains(IMAGE_SLOT));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_files_loads_multiple_files() {
        let dir = env::temp_dir().join(format!(
            "coyote-input-test-multi-{}",
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "content A").unwrap();
        fs::write(dir.join("b.txt"), "content B").unwrap();

        let ctx = create_test_ctx();
        let input = run_async(Input::from_files(
            &ctx,
            "question",
            vec![
                dir.join("a.txt").to_string_lossy().to_string(),
                dir.join("b.txt").to_string_lossy().to_string(),
            ],
            None,
        ))
        .unwrap();

        assert!(input.text().contains("content A"));
        assert!(input.text().contains("content B"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_files_with_no_paths_just_text() {
        let ctx = create_test_ctx();
        let input = run_async(Input::from_files(&ctx, "just text", vec![], None)).unwrap();
        assert_eq!(input.text(), "just text");
    }

    #[test]
    fn from_files_rejects_text_file_named_as_image() {
        let dir = env::temp_dir().join(format!(
            "coyote-input-test-fake-image-{}",
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        create_dir_all(&dir).unwrap();
        let file_path = dir.join("x.png");
        fs::write(&file_path, "not an image").unwrap();

        let ctx = create_test_ctx();
        let err = run_async(Input::from_files(
            &ctx,
            "question",
            vec![file_path.to_string_lossy().to_string()],
            None,
        ))
        .unwrap_err();

        assert!(format!("{err:#}").contains(&file_path.display().to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_files_with_external_command() {
        let ctx = create_test_ctx();
        let input = run_async(Input::from_files(
            &ctx,
            "question",
            vec!["`echo hello from cmd`".to_string()],
            None,
        ))
        .unwrap();
        assert!(input.text().contains("hello from cmd"));
    }

    #[cfg(unix)]
    mod tui_document_commands {
        use super::*;
        use serial_test::serial;

        /// Under the full-screen UI a document command that reads stdin gets
        /// none, so `cat -` returns at once with nothing instead of waiting on
        /// a tty the event stream owns.
        #[test]
        #[serial]
        fn a_document_command_under_the_tui_reads_no_stdin() {
            let _tui_on = crate::tui::OwnerGuard::tui_for_test();
            let started = std::time::Instant::now();

            let output = run_async(run_document_command("cat -; echo done-k2m"));

            assert_eq!(output, "done-k2m");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
        }

        /// Runs `script` as a document command under the TUI and drops the
        /// future as soon as `ready` reads a pid out of `pid_file`.
        /// Returns that pid and how long the drop took. The script is
        /// written beside the pid file and `exec`ed into `sh`, so its `$$`
        /// and `$!` do not depend on whatever `$SHELL` the command line
        /// uses and `$$` is the group leader's pid.
        fn drop_document_command_once_pid_written(
            script: &str,
            pid_file: &std::path::Path,
            ready: impl Fn(&str) -> Option<i32>,
        ) -> (i32, std::time::Duration) {
            let _tui_on = crate::tui::OwnerGuard::tui_for_test();
            let script_file = pid_file.with_extension("sh");
            fs::write(&script_file, script).unwrap();
            let command = format!("exec sh '{}'", script_file.display());
            let mut dropped_at = None;
            let pid = run_async(async {
                let command = run_document_command(&command);
                tokio::pin!(command);
                loop {
                    tokio::select! {
                        output = &mut command => panic!("the command finished early: {output}"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                            if let Some(pid) = fs::read_to_string(pid_file)
                                .ok()
                                .and_then(|text| ready(&text))
                            {
                                dropped_at = Some(std::time::Instant::now());
                                break pid;
                            }
                        }
                    }
                }
            });
            (pid, dropped_at.unwrap().elapsed())
        }

        fn whole_pid(text: &str) -> Option<i32> {
            text.trim().parse().ok()
        }

        /// A reaped pid answers ESRCH to a null signal; a zombie or a
        /// still-running process answers 0.
        fn process_alive(pid: i32) -> bool {
            // SAFETY: a null signal only checks the pid.
            unsafe { libc::kill(pid, 0) == 0 }
        }

        /// Fails unless `pid` is gone within `deadline`; a pid still alive
        /// at the deadline is killed on the way out so the failed test
        /// leaves nothing behind. A reaped pid answers ESRCH to a null
        /// signal; a zombie or a still-running process answers 0.
        fn assert_process_gone(pid: i32, deadline: std::time::Duration, what: &str) {
            let deadline = std::time::Instant::now() + deadline;
            while process_alive(pid) {
                if std::time::Instant::now() >= deadline {
                    // SAFETY: kill takes a pid and a signal number and touches no memory.
                    let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
                    panic!("{what} (pid {pid}) outlived its future");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }

        /// Dropping the future that waits on a document command under the
        /// TUI, which is what an aborted turn does, kills the command instead
        /// of leaving it to finish on its own.
        #[test]
        #[serial]
        fn dropping_a_document_command_under_the_tui_kills_it() {
            let dir = env::temp_dir().join(format!(
                "coyote-input-test-kill-{}",
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            create_dir_all(&dir).unwrap();
            let pid_file = dir.join("pid");
            let script = format!("echo $$ > '{}'; sleep 30", pid_file.display());
            let (pid, _) = drop_document_command_once_pid_written(&script, &pid_file, whole_pid);
            assert_process_gone(
                pid,
                std::time::Duration::from_secs(5),
                "the document command",
            );
            let _ = fs::remove_dir_all(&dir);
        }

        /// A piped or backgrounded document command leaves the real work in a
        /// grandchild of the shell. The drop kills the whole process group
        /// and comes back promptly rather than waiting on the orphan.
        #[test]
        #[serial]
        fn dropping_a_document_command_kills_its_grandchildren_too() {
            let dir = env::temp_dir().join(format!(
                "coyote-input-test-killpg-{}",
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            create_dir_all(&dir).unwrap();
            let pid_file = dir.join("pid");
            let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
            let (grandchild, drop_took) =
                drop_document_command_once_pid_written(&script, &pid_file, whole_pid);
            assert!(
                drop_took < std::time::Duration::from_secs(2),
                "dropping the command took {drop_took:?}"
            );
            assert_process_gone(
                grandchild,
                std::time::Duration::from_secs(2),
                "the grandchild of the document command",
            );
            let _ = fs::remove_dir_all(&dir);
        }

        /// A shell that backgrounds its work and exits without waiting on
        /// it leaves the grandchild alone in the group. The exited shell
        /// stays a zombie, so its pid still names the group when the drop
        /// signals it: the grandchild dies with it, and the drop comes
        /// back promptly rather than waiting on the pipe it held.
        #[test]
        #[serial]
        fn dropping_a_document_command_whose_shell_already_exited_kills_the_orphan_still_in_the_group()
         {
            let dir = env::temp_dir().join(format!(
                "coyote-input-test-orphan-{}",
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            create_dir_all(&dir).unwrap();
            let pid_file = dir.join("pid");
            let script = format!("sleep 30 & echo $$ $! > '{}'", pid_file.display());
            // The drop waits for the shell to have exited while its pid is
            // still held: a running shell would take the grandchild with
            // it for the ordinary reason.
            let (grandchild, drop_took) =
                drop_document_command_once_pid_written(&script, &pid_file, |text| {
                    let (shell, grandchild) = text.trim().split_once(' ')?;
                    let shell: i32 = shell.parse().ok()?;
                    (process_alive(shell) && exited_unreaped(shell))
                        .then(|| grandchild.parse().ok())?
                });
            assert!(
                drop_took < std::time::Duration::from_secs(2),
                "dropping the command took {drop_took:?}"
            );
            assert_process_gone(
                grandchild,
                std::time::Duration::from_secs(2),
                "the orphaned grandchild of the document command",
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn from_files_nonexistent_file_errors() {
        let ctx = create_test_ctx();
        let result = run_async(Input::from_files(
            &ctx,
            "question",
            vec!["/nonexistent/path/xyz.txt".to_string()],
            None,
        ));
        assert!(result.is_err());
    }

    fn tool_result(id: &str, output: &str) -> ToolResult {
        ToolResult::new(
            ToolCall::new("t".into(), json!({}), Some(id.to_string())),
            json!(output),
        )
    }

    #[test]
    fn merge_tool_results_first_merge_creates_container() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", None).unwrap();

        let input =
            input.merge_tool_results("assistant text".into(), vec![tool_result("id-1", "ok")]);

        let tool_calls = input.tool_calls().as_ref().unwrap();
        assert_eq!(tool_calls.text, "assistant text");
        assert!(!tool_calls.sequence);
        assert_eq!(tool_calls.tool_results.len(), 1);
        assert!(tool_calls.tool_results[0].text.is_none());
        assert!(tool_calls.round_starts.is_empty());
    }

    #[test]
    fn merge_tool_results_second_merge_marks_sequence_and_tags_text() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", None)
            .unwrap()
            .merge_tool_results("assistant text".into(), vec![tool_result("id-1", "ok")]);

        let input =
            input.merge_tool_results("second text".into(), vec![tool_result("id-2", "ok2")]);

        let tool_calls = input.tool_calls().as_ref().unwrap();
        assert!(tool_calls.sequence);
        assert_eq!(tool_calls.tool_results.len(), 2);
        assert_eq!(tool_calls.text, "assistant text");
        assert!(tool_calls.tool_results[0].text.is_none());
        assert_eq!(
            tool_calls.tool_results[1].text,
            Some("second text".to_string())
        );
        assert_eq!(tool_calls.round_starts, vec![1]);
    }

    /// Regression: rounds where the model emitted only tool calls (no
    /// narration text) carry no text marker, so `round_starts` is the only
    /// record of the round boundary — it must be set on every merge.
    #[test]
    fn merge_tool_results_records_round_starts_for_textless_rounds() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", None)
            .unwrap()
            .merge_tool_results(String::new(), vec![tool_result("id-1", "ok")])
            .merge_tool_results(
                String::new(),
                vec![tool_result("id-2", "ok2"), tool_result("id-3", "ok3")],
            )
            .merge_tool_results(String::new(), vec![tool_result("id-4", "ok4")]);

        let tool_calls = input.tool_calls().as_ref().unwrap();
        assert!(tool_calls.sequence);
        assert_eq!(tool_calls.tool_results.len(), 4);
        assert!(tool_calls.tool_results.iter().all(|t| t.text.is_none()));
        assert_eq!(tool_calls.round_starts, vec![1, 3]);
    }

    fn mid_turn_result(id: &str) -> ToolResult {
        let mut result = tool_result(id, "ok");
        result.user_messages = vec!["are you there?".into()];
        result
    }

    #[test]
    fn forbid_tool_calls_needs_reply_only_and_declared_functions() {
        for (reply_only, functions, expected) in [
            (false, Some(vec![declaration("lookup")]), false),
            (true, None, false),
            (true, Some(vec![declaration("lookup")]), true),
        ] {
            let mut input = structured_input(None, false, functions)
                .merge_tool_results(String::new(), vec![mid_turn_result("id-1")]);
            input.set_reply_only(reply_only);
            let model = input.role().model().clone();

            let data = input.prepare_completion_data(&model, false).unwrap();

            assert_eq!(data.forbid_tool_calls, expected, "reply_only {reply_only}");
        }
    }

    #[test]
    fn a_forced_reply_is_sent_with_the_resume_prompt_but_never_built_into_history() {
        let mut input = structured_input(None, false, Some(vec![declaration("lookup")]))
            .merge_tool_results(String::new(), vec![mid_turn_result("id-1")]);
        input.attach_forced_reply("on it".into());
        let model = input.role().model().clone();

        let sent = input
            .prepare_completion_data(&model, false)
            .unwrap()
            .messages;
        let built = input.build_messages().unwrap();

        let tail: Vec<_> = sent[sent.len() - 2..]
            .iter()
            .map(|m| (m.role, m.content.to_text()))
            .collect();
        assert_eq!(
            tail,
            vec![
                (MessageRole::Assistant, "on it".to_string()),
                (MessageRole::User, FORCED_REPLY_RESUME_TEXT.to_string()),
            ]
        );
        assert!(
            built
                .iter()
                .all(|m| !m.content.to_text().contains(FORCED_REPLY_RESUME_TEXT))
        );
        let Some(MessageContent::ToolCalls(tool_calls)) = built.last().map(|m| &m.content) else {
            panic!("the built history ends with the tool rounds");
        };
        assert_eq!(
            tool_calls.tool_results[0].forced_reply.as_deref(),
            Some("on it")
        );
    }

    #[test]
    fn attach_forced_reply_lands_on_the_last_in_flight_result() {
        let mut input = Input::from_str(&create_test_ctx(), "test", None)
            .unwrap()
            .merge_tool_results(String::new(), vec![tool_result("id-1", "ok")])
            .merge_tool_results(
                String::new(),
                vec![tool_result("id-2", "ok"), mid_turn_result("id-3")],
            );

        input.attach_forced_reply("reply".into());

        let replies: Vec<_> = input
            .tool_calls()
            .as_ref()
            .unwrap()
            .tool_results
            .iter()
            .map(|r| r.forced_reply.as_deref())
            .collect();
        assert_eq!(replies, vec![None, None, Some("reply")]);
    }

    #[test]
    fn merging_a_round_or_checkpointing_clears_reply_only() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::from_str(&ctx, "test", None)
            .unwrap()
            .merge_tool_results(String::new(), vec![mid_turn_result("id-1")]);
        input.set_reply_only(true);

        let mut merged = input
            .clone()
            .merge_tool_results(String::new(), vec![tool_result("id-2", "ok")]);
        assert!(!merged.reply_only());

        merged.set_reply_only(true);
        assert!(!merged.into_checkpoint_continuation(&ctx).reply_only());
    }

    #[test]
    fn build_messages_wraps_tool_results_in_single_assistant_message() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "test", None)
            .unwrap()
            .merge_tool_results("assistant text".into(), vec![tool_result("id-1", "ok")])
            .merge_tool_results("second text".into(), vec![tool_result("id-2", "ok2")]);

        let messages = input.build_messages().unwrap();

        let tool_call_messages: Vec<_> = messages
            .iter()
            .filter(|m| matches!(m.content, MessageContent::ToolCalls(_)))
            .collect();
        assert_eq!(tool_call_messages.len(), 1);
        let message = tool_call_messages[0];
        assert!(matches!(message.role, MessageRole::Assistant));
        let MessageContent::ToolCalls(tool_calls) = &message.content else {
            unreachable!();
        };
        assert_eq!(tool_calls.tool_results.len(), 2);
    }

    fn turn(role: MessageRole, text: &str) -> Message {
        Message::new(role, MessageContent::Text(text.to_string()))
    }

    fn roles_and_texts(messages: &[Message]) -> Vec<(MessageRole, String)> {
        messages
            .iter()
            .map(|message| (message.role, message.content.to_text()))
            .collect()
    }

    #[test]
    fn with_history_places_the_turns_between_the_system_prompt_and_the_current_text() {
        let ctx = create_test_ctx();
        let history = vec![
            turn(MessageRole::User, "first question"),
            turn(MessageRole::Assistant, "first answer"),
        ];
        let input =
            Input::with_history(&ctx, "second question", Role::new("r", "be terse"), history)
                .unwrap();

        assert_eq!(
            roles_and_texts(&input.build_messages().unwrap()),
            vec![
                (MessageRole::System, "be terse".to_string()),
                (MessageRole::User, "first question".to_string()),
                (MessageRole::Assistant, "first answer".to_string()),
                (MessageRole::User, "second question".to_string()),
            ]
        );
        assert!(!input.with_session());
        assert!(!input.with_agent());
    }

    #[test]
    fn with_history_under_an_empty_prompt_leads_with_the_turns() {
        let ctx = create_test_ctx();
        let history = vec![
            turn(MessageRole::User, "first question"),
            turn(MessageRole::Assistant, "first answer"),
        ];
        let input =
            Input::with_history(&ctx, "second question", Role::new("r", ""), history).unwrap();

        assert_eq!(
            roles_and_texts(&input.build_messages().unwrap()),
            vec![
                (MessageRole::User, "first question".to_string()),
                (MessageRole::Assistant, "first answer".to_string()),
                (MessageRole::User, "second question".to_string()),
            ]
        );
    }

    #[test]
    fn with_history_survives_merged_tool_results() {
        let ctx = create_test_ctx();
        let history = vec![
            turn(MessageRole::User, "first question"),
            turn(MessageRole::Assistant, "first answer"),
        ];
        let input = Input::with_history(&ctx, "now", Role::new("r", "be terse"), history)
            .unwrap()
            .merge_tool_results("calling".into(), vec![tool_result("id-1", "ok")])
            .merge_tool_results("again".into(), vec![tool_result("id-2", "ok2")]);

        let messages = input.build_messages().unwrap();
        assert_eq!(messages.len(), 5, "{messages:?}");
        assert_eq!(
            roles_and_texts(&messages[..4]),
            vec![
                (MessageRole::System, "be terse".to_string()),
                (MessageRole::User, "first question".to_string()),
                (MessageRole::Assistant, "first answer".to_string()),
                (MessageRole::User, "now".to_string()),
            ]
        );
        assert!(matches!(messages[4].content, MessageContent::ToolCalls(_)));
    }

    #[test]
    fn with_history_lands_after_the_roles_few_shot_cases() {
        let ctx = create_test_ctx();
        let history = vec![
            turn(MessageRole::User, "first question"),
            turn(MessageRole::Assistant, "first answer"),
        ];
        let role = Role::new(
            "r",
            "be terse\n### INPUT:\nping\n### OUTPUT:\npong\n### INPUT:\nhi\n### OUTPUT:\nhey\n",
        );
        let input = Input::with_history(&ctx, "second question", role, history).unwrap();

        assert_eq!(
            roles_and_texts(&input.build_messages().unwrap()),
            vec![
                (MessageRole::System, "be terse".to_string()),
                (MessageRole::User, "ping".to_string()),
                (MessageRole::Assistant, "pong".to_string()),
                (MessageRole::User, "hi".to_string()),
                (MessageRole::Assistant, "hey".to_string()),
                (MessageRole::User, "first question".to_string()),
                (MessageRole::Assistant, "first answer".to_string()),
                (MessageRole::User, "second question".to_string()),
            ]
        );
    }

    #[test]
    fn with_history_keeps_the_continuation_last() {
        let ctx = create_test_ctx();
        let history = vec![
            turn(MessageRole::User, "first question"),
            turn(MessageRole::Assistant, "first answer"),
        ];
        let mut input =
            Input::with_history(&ctx, "second question", Role::new("r", "be terse"), history)
                .unwrap();
        input.set_continue_output("so far ");

        assert_eq!(
            roles_and_texts(&input.build_messages().unwrap()),
            vec![
                (MessageRole::System, "be terse".to_string()),
                (MessageRole::User, "first question".to_string()),
                (MessageRole::Assistant, "first answer".to_string()),
                (MessageRole::User, "second question".to_string()),
                (MessageRole::Assistant, "so far ".to_string()),
            ]
        );
    }

    #[test]
    fn from_str_carries_no_history() {
        let ctx = create_test_ctx();
        let input = Input::from_str(&ctx, "alone", Some(Role::new("r", "be terse"))).unwrap();
        assert!(input.history.is_empty());
        assert_eq!(
            roles_and_texts(&input.build_messages().unwrap()),
            vec![
                (MessageRole::System, "be terse".to_string()),
                (MessageRole::User, "alone".to_string()),
            ]
        );
    }

    #[test]
    fn into_checkpoint_continuation_resets_turn_state_keeps_role_session_functions() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::from_str(&ctx, "do things", None)
            .unwrap()
            .merge_tool_results("round one".into(), vec![tool_result("id-1", "ok")]);
        input.patched_text = Some("patched".into());
        input.rag_name = Some("docs".into());
        input.medias.push("data:image/png;base64,abc".into());
        input.data_urls.insert("hash".into(), "/img.png".into());
        input.last_reply = Some("earlier".into());
        let role_name = input.role().name().to_string();
        let functions = input.declared_function_names();

        let earlier = Input::from_str(&ctx, "earlier", None).unwrap();
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&earlier, "answer")
            .unwrap();

        let next = input.into_checkpoint_continuation(&ctx);

        assert!(next.tool_calls().is_none());
        assert_eq!(next.text(), TOOL_LOOP_CONTINUE_TEXT);
        assert_eq!(next.raw(), TOOL_LOOP_CONTINUE_TEXT);
        assert!(next.patched_text.is_none());
        assert!(next.rag_name().is_none());
        assert!(next.medias.is_empty());
        assert!(next.data_urls().is_empty());
        assert!(next.last_reply.is_none());
        assert!(next.continue_output().is_none());
        assert!(!next.regenerate());
        assert_eq!(next.role().name(), role_name);
        assert_eq!(next.declared_function_names(), functions);
        assert!(next.with_session());
        assert_eq!(
            next.session.as_ref().unwrap().messages().len(),
            ctx.session.as_ref().unwrap().messages().len(),
            "the continuation must carry the ctx session, not the stale snapshot"
        );
    }

    #[test]
    fn clear_continuation_drops_continue_output_and_regenerate_only() {
        let ctx = create_test_ctx();
        let role = ctx.extract_role(&ctx.app.config).unwrap();
        let mut input = Input::from_str(&ctx, "go on", Some(role.clone())).unwrap();
        input.set_continue_output("the first half");
        input.set_regenerate(role);
        input.set_patched_text("go on (with retrieved context)");
        assert!(input.continue_output().is_some());
        assert!(input.regenerate());

        input.clear_continuation();

        assert!(input.continue_output().is_none());
        assert!(!input.regenerate());
        assert_eq!(input.bare_text(), "go on");
        assert_eq!(
            input.patched_text.as_deref(),
            Some("go on (with retrieved context)")
        );
    }

    fn declaration(name: &str) -> FunctionDeclaration {
        FunctionDeclaration {
            name: name.to_string(),
            description: String::new(),
            parameters: Default::default(),
            agent: false,
        }
    }

    fn session_texts(ctx: &RequestContext) -> Vec<(bool, String)> {
        ctx.session
            .as_ref()
            .unwrap()
            .messages()
            .iter()
            .map(|m| (m.role.is_user(), m.content.to_text()))
            .collect()
    }

    #[test]
    fn set_declared_adds_a_declaration_once_and_withdraws_it() {
        let ctx = create_test_ctx();
        let functions = Some(vec![declaration("fs_read")]);
        let mut input =
            Input::attached_with_role(&ctx, "hi", Role::new("r", ""), functions).unwrap();
        let names = |input: &Input| {
            let mut names: Vec<String> = input.declared_function_names().into_iter().collect();
            names.sort();
            names
        };

        input.set_declared(declaration("answer"), true);
        input.set_declared(declaration("answer"), true);
        assert_eq!(input.functions.as_ref().unwrap().len(), 2);
        assert_eq!(names(&input), ["answer", "fs_read"]);

        input.set_declared(declaration("answer"), false);
        assert_eq!(names(&input), ["fs_read"]);

        let mut bare = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        bare.set_declared(declaration("answer"), true);
        assert!(bare.functions.is_none());
    }

    #[test]
    fn withdraw_declared_with_prefix_removes_only_the_matching_declarations() {
        let ctx = create_test_ctx();
        let functions = Some(vec![
            declaration("user__ask"),
            declaration("fs_read"),
            declaration("user__confirm"),
        ]);
        let mut input =
            Input::attached_with_role(&ctx, "hi", Role::new("r", ""), functions).unwrap();

        input.withdraw_declared_with_prefix("user__");

        assert_eq!(
            input.declared_function_names(),
            HashSet::from(["fs_read".to_string()])
        );
        let mut bare = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        bare.withdraw_declared_with_prefix("user__");
        assert!(bare.functions.is_none());
    }

    #[test]
    fn attached_with_role_keeps_session_and_given_functions_where_from_str_detaches() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());

        let attached = Input::attached_with_role(
            &ctx,
            "hi",
            Role::new("r", ""),
            Some(vec![declaration("fs_read")]),
        )
        .unwrap();
        assert!(attached.with_session());
        assert_eq!(
            attached.declared_function_names(),
            HashSet::from(["fs_read".to_string()])
        );
        assert_eq!(attached.role().name(), "r");

        let detached = Input::from_str(&ctx, "hi", Some(Role::new("r", ""))).unwrap();
        assert!(!detached.with_session());
    }

    #[test]
    fn attached_with_role_exchange_is_saved_into_the_session() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let app = ctx.app.config.clone();
        let input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();

        ctx.save_message(&app, &input, "answer").unwrap();

        assert_eq!(
            session_texts(&ctx),
            vec![(true, "hi".to_string()), (false, "answer".to_string())]
        );
    }

    #[test]
    fn request_preamble_prefixes_the_request_but_never_the_stored_or_displayed_text() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let app = ctx.app.config.clone();
        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        input.set_request_preamble("Last graph run\n");

        assert_eq!(
            input.message_content().to_text(),
            "Last graph run\n\nhi",
            "a rendered preamble's trailing newline must not widen the gap"
        );
        assert_eq!(input.text(), "hi");
        assert_eq!(input.raw(), "hi");
        assert_eq!(input.summary(), "hi");
        assert_eq!(input.render(), "hi");

        ctx.save_message(&app, &input, "answer").unwrap();
        assert_eq!(
            session_texts(&ctx),
            vec![(true, "hi".to_string()), (false, "answer".to_string())]
        );
    }

    fn handle(id: &str) -> SteerHandle {
        SteerHandle::mint(&"ab".repeat(16), &"cd".repeat(16), id).unwrap()
    }

    /// The handoff is sent and stored as its own last part, kept apart from the
    /// request preamble, so the next turn's request still carries it while the
    /// displayed text stays what the user typed.
    #[test]
    fn a_steer_handoff_is_sent_and_stored_but_never_displayed() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let app = ctx.app.config.clone();
        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        input.set_request_preamble("Last graph run");
        input.add_steer_handoff([(handle("m-1"), "Steer one".into())]);
        input.add_steer_handoff([(handle("m-2"), "Steer two".into())]);

        let handoff = format!("{STEER_HANDOFF_PREAMBLE}\n\nSteer one\n\nSteer two");
        let MessageContent::Array(parts) = input.message_content() else {
            panic!("a handoff makes the content an array");
        };
        assert!(matches!(&parts[..], [
            MessageContentPart::Text { text: typed },
            MessageContentPart::Text { text: stored },
        ] if typed == "Last graph run\n\nhi" && *stored == handoff));
        assert_eq!(input.text(), "hi");
        assert_eq!(input.raw(), "hi");
        assert_eq!(input.render(), "hi");

        ctx.save_message(&app, &input, "answer").unwrap();
        let stored = &ctx.session.as_ref().unwrap().messages()[0];
        assert_eq!(stored.content.as_text(), Some("hi"));
        assert_eq!(stored.content.render_input(|url| url.into(), &None), "hi");
        let next = Input::attached_with_role(&ctx, "next", Role::new("r", ""), None).unwrap();
        let sent: Vec<String> = ctx
            .session
            .as_ref()
            .unwrap()
            .build_messages(&next)
            .iter()
            .map(|message| message.content.to_text())
            .collect();
        assert_eq!(
            sent,
            [format!("hi\n\n{handoff}"), "answer".into(), "next".into()]
        );
    }

    #[test]
    fn retain_steer_handoff_keeps_only_the_steers_it_accepts() {
        let ctx = create_test_ctx();
        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        input.add_steer_handoff([
            (handle("m-1"), "Steer one".into()),
            (handle("m-2"), "Steer two".into()),
        ]);

        input.retain_steer_handoff(|kept| *kept == handle("m-2"));
        assert_eq!(
            input.message_content().to_text(),
            format!("hi\n\n{STEER_HANDOFF_PREAMBLE}\n\nSteer two")
        );

        input.retain_steer_handoff(|_| false);
        assert_eq!(input.message_content().to_text(), "hi");
    }

    #[test]
    fn into_checkpoint_continuation_drops_the_steer_handoff_but_keeps_its_steers() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        let handle = handle("m-1");
        input.add_steer_handoff([(handle.clone(), "Steer one".into())]);
        input.attach_steers([(handle.clone(), SteerNotice::fixture("Alex", "Tidy"))]);

        let next = input.into_checkpoint_continuation(&ctx);

        assert_eq!(next.message_content().to_text(), TOOL_LOOP_CONTINUE_TEXT);
        let [(kept, _)] = next.pending_steers() else {
            panic!("the steers wait for the request that sends their results");
        };
        assert_eq!(*kept, handle);
    }

    #[test]
    fn request_preamble_is_emitted_as_a_text_part_even_without_typed_text() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "", None).unwrap();
        input.medias.push("data:image/png;base64,abc".into());
        input.set_request_preamble("Last graph run");

        let MessageContent::Array(parts) = input.message_content() else {
            panic!("multimodal input must build an array");
        };
        assert_eq!(parts.len(), 2);
        assert!(matches!(
            &parts[0],
            MessageContentPart::Text { text } if text.starts_with("Last graph run")
        ));
    }

    #[test]
    fn text_with_preamble_is_the_text_part_of_the_request() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "hi", None).unwrap();
        input.set_patched_text("hi (with retrieved context)");
        assert_eq!(
            input.text_with_preamble(),
            input.message_content().to_text()
        );
        assert_eq!(input.text_with_preamble(), "hi (with retrieved context)");

        input.set_request_preamble("Last graph run\n");
        assert_eq!(
            input.text_with_preamble(),
            input.message_content().to_text()
        );
        assert_eq!(
            input.text_with_preamble(),
            "Last graph run\n\nhi (with retrieved context)"
        );

        input.medias.push("data:image/png;base64,abc".into());
        let MessageContent::Array(parts) = input.message_content() else {
            panic!("multimodal input must build an array");
        };
        assert!(matches!(
            &parts[0],
            MessageContentPart::Text { text } if *text == input.text_with_preamble()
        ));
    }

    #[test]
    fn into_checkpoint_continuation_drops_request_preamble() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        input.set_request_preamble("Last graph run");

        let next = input.into_checkpoint_continuation(&ctx);

        assert_eq!(next.message_content().to_text(), TOOL_LOOP_CONTINUE_TEXT);
    }

    #[test]
    fn carry_patch_from_copies_the_patch_rag_name_files_medias_and_last_reply() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut source = Input::from_str(&ctx, "hi", None).unwrap();
        source.set_patched_text("hi (with retrieved context)");
        source.rag_name = Some("docs".into());
        source.raw = ("hi".into(), vec!["/img.png".into(), "%%".into()]);
        source.medias.push("data:image/png;base64,abc".into());
        source
            .data_urls
            .insert(sha256("data:image/png;base64,abc"), "/img.png".into());
        source.last_reply = Some("earlier".into());
        source.set_request_preamble("source preamble");

        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        input.set_request_preamble("builder preamble");
        input.carry_patch_from(&source);

        assert_eq!(input.text(), source.text());
        assert_eq!(input.bare_text(), source.bare_text());
        assert_eq!(input.rag_name(), Some("docs"));
        assert_eq!(input.raw(), ".file /img.png %% -- hi");
        assert_eq!(input.medias(), source.medias());
        assert_eq!(input.data_urls(), source.data_urls());
        assert_eq!(
            input.render(),
            ".file /img.png -- hi (with retrieved context)"
        );
        assert_eq!(input.last_reply(), Some("earlier"));
        assert_eq!(input.request_preamble.as_deref(), Some("builder preamble"));

        input.clear_patch();
        assert_eq!(input.text(), "hi");
        assert!(input.request_preamble.is_none());
    }

    #[test]
    fn carry_patch_from_copies_the_continue_output() {
        let mut ctx = create_test_ctx();
        ctx.session = Some(Session::default());
        let mut source = Input::from_str(&ctx, "hi", None).unwrap();
        source.set_continue_output("partial");

        let mut input = Input::attached_with_role(&ctx, "hi", Role::new("r", ""), None).unwrap();
        assert!(input.continue_output().is_none());
        input.carry_patch_from(&source);

        assert_eq!(input.continue_output(), Some("partial"));
    }

    fn model_with_vision(supports_vision: bool) -> Model {
        let mut data = ModelData::new("eyes");
        data.supports_vision = supports_vision;
        Model::from_config("openai", &[data]).remove(0)
    }

    fn input_with_images(supports_vision: bool, medias: Vec<String>) -> Input {
        let mut input = Input::from_str(&create_test_ctx(), "look", None).unwrap();
        input.set_role_model(model_with_vision(supports_vision));
        input.medias = medias;
        input
    }

    fn png_data_url(base64_len: usize) -> String {
        format!("data:image/png;base64,{}", "A".repeat(base64_len))
    }

    /// Text parts as their text and image parts as `image:<url>`.
    fn part_list(content: MessageContent) -> Vec<String> {
        let MessageContent::Array(parts) = content else {
            panic!("expected a part list: {content:?}");
        };
        parts
            .into_iter()
            .map(|part| match part {
                MessageContentPart::Text { text } => text,
                MessageContentPart::ImageUrl { image_url } => format!("image:{}", image_url.url),
            })
            .collect()
    }

    fn input_with_text_and_images(text: &str, medias: Vec<String>) -> Input {
        let mut input = input_with_images(true, medias);
        input.text = text.into();
        input
    }

    #[test]
    fn message_content_places_each_image_at_its_slot() {
        let (one, two) = (png_data_url(1), png_data_url(2));
        let input = input_with_text_and_images(
            &format!("Something here {IMAGE_SLOT} Something else {IMAGE_SLOT}"),
            vec![one.clone(), two.clone()],
        );

        assert_eq!(
            part_list(input.message_content()),
            vec![
                "Something here".to_string(),
                format!("image:{one}"),
                "Something else".to_string(),
                format!("image:{two}"),
            ]
        );
    }

    #[test]
    fn message_content_appends_images_without_a_slot() {
        let (one, two) = (png_data_url(1), png_data_url(2));
        let input = input_with_text_and_images(
            &format!("see {IMAGE_SLOT} then"),
            vec![one.clone(), two.clone()],
        );

        assert_eq!(
            part_list(input.message_content()),
            vec![
                "see".to_string(),
                format!("image:{one}"),
                "then".to_string(),
                format!("image:{two}"),
            ]
        );
    }

    #[test]
    fn message_content_drops_slots_beyond_the_images() {
        let one = png_data_url(1);
        let input = input_with_text_and_images(
            &format!("{IMAGE_SLOT} a{IMAGE_SLOT} here"),
            vec![one.clone()],
        );

        assert_eq!(
            part_list(input.message_content()),
            vec![format!("image:{one}"), "a here".to_string()]
        );
    }

    #[test]
    fn message_content_keeps_typed_markers_as_text() {
        let one = png_data_url(1);
        let input =
            input_with_text_and_images(&format!("[Image #1] a {IMAGE_SLOT} b"), vec![one.clone()]);

        assert_eq!(
            part_list(input.message_content()),
            vec![
                "[Image #1] a".to_string(),
                format!("image:{one}"),
                "b".to_string()
            ]
        );
    }

    #[test]
    fn message_content_with_only_slots_has_no_text_parts() {
        let one = png_data_url(1);
        let input = input_with_text_and_images(&format!(" {IMAGE_SLOT} "), vec![one.clone()]);

        assert_eq!(
            part_list(input.message_content()),
            vec![format!("image:{one}")]
        );
    }

    #[test]
    fn message_content_without_images_drops_stray_slots() {
        let input = input_with_text_and_images(&format!("a{IMAGE_SLOT}b"), vec![]);

        assert!(matches!(input.message_content(), MessageContent::Text(text) if text == "ab"));
    }

    #[test]
    fn cached_prefix_leads_as_its_own_part_and_asks_for_its_own_breakpoint() {
        let mut input = input_with_text_and_images("item text", vec![]);
        let model = input.role().model().clone();
        assert!(
            !input
                .prepare_completion_data(&model, false)
                .unwrap()
                .cache_leading_user_block
        );
        input.set_cached_prefix("shared facts");

        assert_eq!(
            part_list(input.message_content()),
            vec!["shared facts".to_string(), "item text".to_string()]
        );
        assert!(
            input
                .prepare_completion_data(&model, false)
                .unwrap()
                .cache_leading_user_block
        );
        assert_eq!(input.text(), "item text");
    }

    #[test]
    fn blank_cached_prefix_clears_it() {
        let mut input = input_with_text_and_images("item text", vec![]);
        let model = input.role().model().clone();
        input.set_cached_prefix("shared facts");

        input.set_cached_prefix(format!(" {IMAGE_SLOT}\n"));

        assert!(
            matches!(input.message_content(), MessageContent::Text(text) if text == "item text")
        );
        assert!(
            !input
                .prepare_completion_data(&model, false)
                .unwrap()
                .cache_leading_user_block
        );
    }

    #[test]
    fn cached_prefix_leads_ahead_of_text_and_images() {
        let one = png_data_url(1);
        let mut input =
            input_with_text_and_images(&format!("look {IMAGE_SLOT} here"), vec![one.clone()]);
        input.set_cached_prefix("shared facts");

        assert_eq!(
            part_list(input.message_content()),
            vec![
                "shared facts".to_string(),
                "look".to_string(),
                format!("image:{one}"),
                "here".to_string(),
            ]
        );
    }

    #[test]
    fn preamble_and_retrieved_text_cannot_move_the_users_image() {
        let one = png_data_url(1);
        let mut input =
            input_with_text_and_images(&format!("look {IMAGE_SLOT} here"), vec![one.clone()]);
        input.set_request_preamble(format!("run said [Image #1] and {IMAGE_SLOT}"));

        assert_eq!(
            part_list(input.message_content()),
            vec![
                "run said [Image #1] and\n\nlook".to_string(),
                format!("image:{one}"),
                "here".to_string(),
            ]
        );
    }

    #[test]
    fn display_shows_each_slot_as_its_marker() {
        let one = png_data_url(1);
        let mut input =
            input_with_text_and_images(&format!("see {IMAGE_SLOT} now"), vec![one.clone()]);
        input.raw = (format!("see {IMAGE_SLOT} now"), vec!["/a.png".into()]);

        assert_eq!(input.summary(), "see [Image #1] now");
        assert_eq!(input.raw(), ".file /a.png -- see [Image #1] now");
        assert_eq!(input.raw_without_image_slots(), ".file /a.png -- see  now");
        assert!(
            input.render().ends_with(" -- see [Image #1] now"),
            "{}",
            input.render()
        );
    }

    #[test]
    fn display_drops_slots_past_the_images() {
        let one = png_data_url(1);
        let text = format!("see {IMAGE_SLOT} and {IMAGE_SLOT} now");
        let mut input = input_with_text_and_images(&text, vec![one.clone()]);
        input.raw = (text, vec![]);

        assert_eq!(input.summary(), "see [Image #1] and  now");
        assert_eq!(input.raw(), "see [Image #1] and  now");
        assert!(
            input.render().ends_with(" -- see [Image #1] and  now"),
            "{}",
            input.render()
        );
    }

    #[test]
    fn image_only_text_has_nothing_to_search() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "", None).unwrap();
        input.text = format!("{IMAGE_SLOT} {IMAGE_SLOT}");
        assert!(!input.has_search_text());
        input.text = format!("{IMAGE_SLOT} what is this?");
        assert!(input.has_search_text());
    }

    #[test]
    fn typed_image_slots_are_stripped_at_every_constructor() {
        let ctx = create_test_ctx();
        let typed = format!("a{IMAGE_SLOT}b");

        let from_str = Input::from_str(&ctx, &typed, None).unwrap();
        let attached = Input::attached_with_role(&ctx, &typed, Role::new("", ""), None).unwrap();
        let detached = Input::detached_with_role(&ctx, &typed, Role::new("", ""));
        let from_files = run_async(Input::from_files(&ctx, &typed, vec![], None)).unwrap();

        for input in [from_str, attached, detached, from_files] {
            assert_eq!(input.text(), "ab");
            assert_eq!(input.raw(), "ab");
        }
    }

    #[test]
    fn set_text_strips_image_slots() {
        let ctx = create_test_ctx();
        let mut input = Input::from_str(&ctx, "before", None).unwrap();

        input.set_text(format!("a{IMAGE_SLOT}b"));

        assert_eq!(input.text(), "ab");
    }

    #[test]
    fn only_the_image_route_constructor_keeps_slots() {
        let ctx = create_test_ctx();
        let text = format!("a{IMAGE_SLOT}b");

        let input = run_async(Input::from_files_with_image_slots(
            &ctx,
            &text,
            vec![],
            None,
        ))
        .unwrap();

        assert_eq!(input.text(), text);
    }

    #[test]
    fn a_lone_typed_slot_is_empty_input() {
        let input = Input::from_str(&create_test_ctx(), &IMAGE_SLOT.to_string(), None).unwrap();

        assert!(input.is_empty());
    }

    #[test]
    fn file_images_still_follow_the_text() {
        let dir = env::temp_dir().join(format!(
            "coyote-input-test-file-image-{}",
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        create_dir_all(&dir).unwrap();
        let shot = dir.join("a.png");
        image::DynamicImage::new_rgba8(2, 2)
            .save_with_format(&shot, image::ImageFormat::Png)
            .unwrap();
        let ctx = create_test_ctx();

        let input = run_async(Input::from_files(
            &ctx,
            "hi",
            vec![shot.to_string_lossy().to_string()],
            None,
        ))
        .unwrap();

        let parts = part_list(input.message_content());
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], "hi");
        assert!(parts[1].starts_with("image:data:image/png"), "{parts:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_images_allows_text_only_on_non_vision_model() {
        input_with_images(false, vec![]).guard_images().unwrap();
    }

    #[test]
    fn guard_images_refuses_images_on_non_vision_model() {
        let err = input_with_images(false, vec![png_data_url(8)])
            .guard_images()
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "The model 'openai:eyes' does not accept images. Switch to a vision-capable model, or set 'supports_vision: true' on this model in your config if it does support them."
        );
    }

    #[test]
    fn guard_images_allows_the_maximum_image_count() {
        let medias = vec![png_data_url(8); MAX_REQUEST_IMAGES];
        input_with_images(true, medias).guard_images().unwrap();
    }

    #[test]
    fn guard_images_refuses_too_many_images() {
        let medias = vec![png_data_url(8); MAX_REQUEST_IMAGES + 1];
        let err = input_with_images(true, medias).guard_images().unwrap_err();

        assert_eq!(
            err.to_string(),
            "This message carries 21 images (0.0 MB); the limit is 20 images and 20 MB per request."
        );
    }

    #[test]
    fn guard_images_refuses_oversized_base64_total() {
        let half = MAX_REQUEST_IMAGE_BASE64_BYTES / 2;
        let medias = vec![png_data_url(half), png_data_url(half + 1)];
        let err = input_with_images(true, medias).guard_images().unwrap_err();

        assert_eq!(
            err.to_string(),
            "This message carries 2 images (20.0 MB); the limit is 20 images and 20 MB per request."
        );
    }

    #[test]
    fn prepare_completion_data_refuses_images_for_a_non_vision_model() {
        let input = input_with_images(true, vec![png_data_url(8)]);

        let err = input
            .prepare_completion_data(&model_with_vision(false), false)
            .unwrap_err();

        assert!(err.to_string().contains("does not accept images"), "{err}");
    }

    const OVER_BUDGET_NOTE: &str = "older image dropped to stay within the request size limit";

    fn image_part(base64_len: usize) -> MessageContentPart {
        MessageContentPart::ImageUrl {
            image_url: ImageUrl {
                url: png_data_url(base64_len),
            },
        }
    }

    fn user_images(count: usize, base64_len: usize) -> Message {
        let mut parts = vec![MessageContentPart::Text {
            text: "see these".into(),
        }];
        parts.extend((0..count).map(|_| image_part(base64_len)));
        Message::new(MessageRole::User, MessageContent::Array(parts))
    }

    fn attachment(source: &str, base64_len: usize) -> ImageAttachment {
        ImageAttachment {
            source: source.into(),
            mime_type: "image/png".into(),
            data: "A".repeat(base64_len),
        }
    }

    /// One tool result per entry of `per_result`, each carrying that many
    /// attachments labelled `<label>-<result>-<index>`.
    fn tool_images(
        label: &str,
        per_result: &[usize],
        base64_len: usize,
    ) -> MessageContentToolCalls {
        let results = per_result
            .iter()
            .enumerate()
            .map(|(r, &count)| {
                ToolResult::new(
                    ToolCall::new("fs_read".into(), json!({}), Some(format!("{label}-{r}"))),
                    json!("read"),
                )
                .with_attachments(
                    (0..count)
                        .map(|i| attachment(&format!("{label}-{r}-{i}"), base64_len))
                        .collect(),
                )
            })
            .collect();
        MessageContentToolCalls::new(results, String::new())
    }

    fn tool_message(tool_calls: MessageContentToolCalls) -> Message {
        Message::new(
            MessageRole::Assistant,
            MessageContent::ToolCalls(tool_calls),
        )
    }

    fn text_message(text: &str) -> Message {
        Message::new(MessageRole::User, MessageContent::Text(text.into()))
    }

    fn image_count(message: &Message) -> usize {
        match &message.content {
            MessageContent::Array(parts) => parts
                .iter()
                .filter(|part| matches!(part, MessageContentPart::ImageUrl { .. }))
                .count(),
            MessageContent::ToolCalls(tool_calls) => tool_calls
                .tool_results
                .iter()
                .map(|result| result.attachments.len())
                .sum(),
            MessageContent::Text(_) => 0,
        }
    }

    fn last_text_part(message: &Message) -> &str {
        match &message.content {
            MessageContent::Array(parts) => match parts.last() {
                Some(MessageContentPart::Text { text }) => text,
                other => panic!("last part is not text: {other:?}"),
            },
            other => panic!("not a part list: {other:?}"),
        }
    }

    fn tool_results(message: &Message) -> &[ToolResult] {
        match &message.content {
            MessageContent::ToolCalls(tool_calls) => &tool_calls.tool_results,
            other => panic!("not a tool message: {other:?}"),
        }
    }

    fn as_json(messages: &[Message]) -> serde_json::Value {
        serde_json::to_value(messages).unwrap()
    }

    #[test]
    fn limit_outgoing_images_drops_the_oldest_ten_of_twenty_five() {
        let mut messages = vec![
            user_images(3, 8),
            tool_message(tool_images("b", &[4], 8)),
            user_images(8, 8),
            tool_message(tool_images("d", &[5, 5], 8)),
            text_message("and now?"),
        ];
        let stored = messages.clone();

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(4));

        assert_eq!(image_count(&messages[0]), 0);
        assert_eq!(
            last_text_part(&messages[0]),
            format!("[3 image(s) omitted: {OVER_BUDGET_NOTE}]")
        );
        let emptied = &tool_results(&messages[1])[0];
        assert!(emptied.attachments.is_empty());
        assert_eq!(
            emptied.output,
            json!({
                "result": "read",
                "images_omitted": format!("4 image(s) from this tool were omitted: {OVER_BUDGET_NOTE}"),
            })
        );
        assert_eq!(image_count(&messages[2]), 5);
        assert_eq!(
            last_text_part(&messages[2]),
            format!("[3 image(s) omitted: {OVER_BUDGET_NOTE}]")
        );
        assert_eq!(as_json(&messages[3..]), as_json(&stored[3..]));
        assert_eq!(messages.iter().map(image_count).sum::<usize>(), 15);
    }

    /// A tool result holding two tool images and then the three images of
    /// a line the user sent mid-turn.
    fn tool_and_user_images() -> MessageContentToolCalls {
        let user_paths: Vec<String> = (1..=3).map(|n| format!("/tmp/user-{n}.png")).collect();
        let mut result = ToolResult::new(
            ToolCall::new("fs_read".into(), json!({}), Some("t".into())),
            json!("read"),
        )
        .with_attachments(
            ["/tmp/tool-1.png", "/tmp/tool-2.png"]
                .into_iter()
                .chain(user_paths.iter().map(String::as_str))
                .map(|source| attachment(source, 8))
                .collect(),
        );
        result.user_messages = vec!["see [Image #1], [Image #2] and [Image #3]".into()];
        result.user_message_images = vec![user_paths.clone()];
        result.user_images = user_paths;
        MessageContentToolCalls::new(vec![result], String::new())
    }

    fn labels(result: &ToolResult) -> Vec<String> {
        result
            .labeled_attachments("t")
            .map(|(label, _)| label)
            .collect()
    }

    #[test]
    fn limit_outgoing_images_keeps_the_users_image_numbers_as_the_cut_reaches_them() {
        let mut messages = vec![
            user_images(8, 8),
            tool_message(tool_and_user_images()),
            user_images(11, 8),
            text_message("and now?"),
        ];

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(3));

        let result = &tool_results(&messages[1])[0];
        assert_eq!(
            labels(result),
            [
                "Image #1 from the user's message sent mid-turn",
                "Image #2 from the user's message sent mid-turn",
                "Image #3 from the user's message sent mid-turn",
            ]
        );
        assert_eq!(result.user_images.len(), 3);
        assert_eq!(
            result.output,
            json!({
                "result": "read",
                "images_omitted": format!("2 image(s) from this tool were omitted: {OVER_BUDGET_NOTE}"),
            })
        );

        let mut messages = vec![
            user_images(6, 8),
            tool_message(tool_and_user_images()),
            user_images(12, 8),
            text_message("and now?"),
        ];

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(3));

        let result = &tool_results(&messages[1])[0];
        assert_eq!(
            labels(result),
            ["Image #3 from the user's message sent mid-turn"]
        );
        assert_eq!(result.user_images, ["/tmp/user-3.png"]);
        assert_eq!(
            result.output,
            json!({
                "result": "read",
                "images_omitted": format!("2 image(s) from this tool were omitted: {OVER_BUDGET_NOTE}"),
                "user_images_omitted": format!("2 image(s) from the user's message were omitted: {OVER_BUDGET_NOTE}"),
            })
        );
    }

    /// `n` user turns carrying one image each, then a text-only current turn.
    fn image_turns(n: usize, base64_len: usize) -> Vec<Message> {
        let mut messages: Vec<_> = (0..n)
            .map(|i| {
                Message::new(
                    MessageRole::User,
                    MessageContent::Array(vec![
                        MessageContentPart::Text {
                            text: format!("turn {i}"),
                        },
                        image_part(base64_len),
                    ]),
                )
            })
            .collect();
        messages.push(text_message("and now?"));
        messages
    }

    fn dropped_turns(messages: &[Message]) -> usize {
        messages
            .iter()
            .take_while(|message| {
                matches!(&message.content, MessageContent::Array(_)) && image_count(message) == 0
            })
            .count()
    }

    #[test]
    fn limit_outgoing_images_drops_the_oldest_in_blocks_of_ten() {
        for (n, expected_dropped) in [(20, 0), (21, 10), (25, 10), (30, 10), (31, 20)] {
            let mut messages = image_turns(n, 8);

            limit_outgoing_images(&mut messages, &model_with_vision(true), Some(n));

            assert_eq!(dropped_turns(&messages), expected_dropped, "n = {n}");
            assert_eq!(
                messages.iter().map(image_count).sum::<usize>(),
                n - expected_dropped,
                "n = {n}"
            );
        }
    }

    #[test]
    fn limit_outgoing_images_keeps_the_prefix_stable_as_images_are_added() {
        let mut fewer = image_turns(21, 8);
        let mut more = image_turns(22, 8);

        limit_outgoing_images(&mut fewer, &model_with_vision(true), Some(21));
        limit_outgoing_images(&mut more, &model_with_vision(true), Some(22));

        assert_eq!(image_count(&fewer[10]), 1);
        assert_eq!(
            serde_json::to_string(&fewer[..11]).unwrap(),
            serde_json::to_string(&more[..11]).unwrap()
        );
    }

    #[test]
    fn limit_outgoing_images_drops_the_oldest_in_byte_blocks() {
        let two_mb = 2 * 1024 * 1024;
        for (n, expected_dropped) in [(10, 0), (11, 5), (15, 5), (16, 10)] {
            let mut messages = image_turns(n, two_mb);

            limit_outgoing_images(&mut messages, &model_with_vision(true), Some(n));

            assert_eq!(dropped_turns(&messages), expected_dropped, "n = {n}");
            assert_eq!(
                messages.iter().map(image_count).sum::<usize>(),
                n - expected_dropped,
                "n = {n}"
            );
        }
    }

    #[test]
    fn limit_outgoing_images_counts_interleaved_parts_in_order() {
        let interleaved = Message::new(
            MessageRole::User,
            MessageContent::Array(vec![
                image_part(8),
                MessageContentPart::Text {
                    text: "between".into(),
                },
                image_part(8),
                image_part(8),
            ]),
        );
        let mut messages = vec![
            user_images(9, 8),
            interleaved,
            user_images(9, 8),
            text_message("and now?"),
        ];

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(3));

        assert_eq!(image_count(&messages[0]), 0);
        let MessageContent::Array(parts) = &messages[1].content else {
            panic!("{:?}", messages[1].content);
        };
        let shape: Vec<_> = parts
            .iter()
            .map(|part| match part {
                MessageContentPart::Text { text } => text.as_str(),
                MessageContentPart::ImageUrl { .. } => "image",
            })
            .collect();
        let note = format!("[1 image(s) omitted: {OVER_BUDGET_NOTE}]");
        assert_eq!(shape, ["between", "image", "image", note.as_str()]);
        assert_eq!(image_count(&messages[2]), 9);
    }

    #[test]
    fn limit_outgoing_images_within_budget_leaves_messages_unchanged() {
        let mut messages = vec![
            user_images(2, 64),
            tool_message(tool_images("b", &[2, 1], 64)),
            user_images(1, 64),
        ];
        let stored = messages.clone();

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(2));

        assert_eq!(as_json(&messages), as_json(&stored));
    }

    #[test]
    fn limit_outgoing_images_strips_every_history_image_for_a_non_vision_model() {
        let image_only = Message::new(
            MessageRole::User,
            MessageContent::Array(vec![image_part(8), image_part(8)]),
        );
        let mut messages = vec![
            image_only,
            tool_message(tool_images("b", &[1], 8)),
            text_message("and now?"),
        ];

        limit_outgoing_images(&mut messages, &model_with_vision(false), Some(2));

        let MessageContent::Array(parts) = &messages[0].content else {
            panic!("{:?}", messages[0].content);
        };
        assert_eq!(parts.len(), 1);
        assert_eq!(
            last_text_part(&messages[0]),
            "[2 image(s) omitted: the current model does not accept images]"
        );
        let result = &tool_results(&messages[1])[0];
        assert!(result.attachments.is_empty());
        assert_eq!(
            result.output,
            json!({
                "result": "read",
                "images_omitted": "1 image(s) from this tool were omitted: the current model does not accept images",
            })
        );
    }

    #[test]
    fn limit_outgoing_images_never_drops_the_current_message_images() {
        let mut messages = vec![
            tool_message(tool_images("b", &[1], 8)),
            user_images(MAX_REQUEST_IMAGES, 8),
        ];

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(1));

        assert_eq!(image_count(&messages[0]), 0);
        assert_eq!(image_count(&messages[1]), MAX_REQUEST_IMAGES);
    }

    #[test]
    fn limit_outgoing_images_keeps_the_current_message_images_when_history_overflows() {
        let mut messages = image_turns(25, 8);
        messages.pop();
        messages.push(user_images(5, 8));

        limit_outgoing_images(&mut messages, &model_with_vision(true), Some(25));

        assert_eq!(dropped_turns(&messages), 10);
        assert_eq!(image_count(&messages[25]), 5);
    }

    #[test]
    fn prepare_completion_data_strips_tool_attachments_for_a_non_vision_model() {
        let mut input = input_with_images(false, vec![]);
        input.tool_calls = Some(tool_images("b", &[1], 8));
        let stored = serde_json::to_value(&input.tool_calls).unwrap();

        let data = input
            .prepare_completion_data(&model_with_vision(false), false)
            .unwrap();

        let result = &tool_results(data.messages.last().unwrap())[0];
        assert!(result.attachments.is_empty());
        assert_eq!(result.output["result"], json!("read"));
        assert!(result.output["images_omitted"].is_string());
        assert_eq!(serde_json::to_value(&input.tool_calls).unwrap(), stored);
    }

    mod chart_hint {
        use super::*;
        use crate::config::UiMode;
        use crate::testing::AtomicFlagGuard;
        use crate::utils::{ACP_SERVER, HEADLESS};
        use serial_test::serial;

        fn chart_ctx(mode: WorkingMode, ui: UiMode, hint: bool) -> RequestContext {
            let app = AppState {
                config: Arc::new(AppConfig {
                    ui: Some(ui),
                    tui_chart_hint: hint,
                    ..AppConfig::default()
                }),
                ..AppState::test_default()
            };
            RequestContext::new(Arc::new(app), mode)
        }

        fn hints(messages: &[Message]) -> usize {
            messages
                .iter()
                .map(|m| m.content.to_text().matches(TUI_CHART_HINT).count())
                .sum()
        }

        #[test]
        fn the_hint_is_one_short_pinned_line() {
            assert_eq!(
                TUI_CHART_HINT,
                "Charts: reply with a ```chart block of YAML: type line|scatter|bar|sparkline, title, series[{name,data:[[x,y]...]}], bars[{label,value}] or data[n...] (sparkline)."
            );
            assert!(TUI_CHART_HINT.len() <= TUI_CHART_HINT_BUDGET);
            assert!(TUI_CHART_HINT.is_ascii());
            assert!(!TUI_CHART_HINT.contains('\n'));
        }

        /// Every request of a TUI session carries the hint once, with the
        /// same system bytes each turn, while the session stores none.
        #[test]
        #[serial]
        fn a_tui_session_sends_the_hint_once_per_request_and_never_stores_it() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let mut ctx = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let mut session = Session::default();
            session.set_role(Role::new("", "be brief"));
            ctx.session = Some(session);

            let first = Input::from_str(&ctx, "one", None).unwrap();
            let first_messages = first.build_messages().unwrap();
            assert_eq!(hints(&first_messages), 1);
            ctx.session
                .as_mut()
                .unwrap()
                .add_message(&first, "reply one")
                .unwrap();

            let second = Input::from_str(&ctx, "two", None).unwrap();
            let second_messages = second.build_messages().unwrap();
            assert_eq!(hints(&second_messages), 1);
            assert_eq!(second_messages[0].role, MessageRole::System);
            assert_eq!(
                second_messages[0].content.to_text(),
                first_messages[0].content.to_text()
            );

            let session = ctx.session.as_ref().unwrap();
            assert_eq!(hints(session.messages()), 0);
            assert!(!serde_yaml::to_string(session).unwrap().contains("```chart"));
        }

        #[test]
        #[serial]
        fn a_request_without_a_system_prompt_gets_one_holding_the_hint() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let ctx = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let mut role = Role::default();
            role.set_model(ctx.current_model().clone());

            let messages = Input::attached_with_role(&ctx, "hi", role, None)
                .unwrap()
                .build_messages()
                .unwrap();

            assert_eq!(messages[0].role, MessageRole::System);
            assert_eq!(messages[0].content.to_text(), TUI_CHART_HINT);
            assert_eq!(messages[1].content.to_text(), "hi");
        }

        #[test]
        #[serial]
        fn the_hint_follows_the_role_prompt() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let ctx = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let mut role = Role::new("", "be brief");
            role.set_model(ctx.current_model().clone());

            let messages = Input::attached_with_role(&ctx, "hi", role, None)
                .unwrap()
                .build_messages()
                .unwrap();

            let system = messages[0].content.to_text();
            assert!(system.starts_with("be brief"), "{system}");
            assert!(system.ends_with(TUI_CHART_HINT), "{system}");
        }

        #[test]
        #[serial]
        fn a_spawned_agent_under_the_tui_gets_no_hint() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let _tui_on = crate::tui::OwnerGuard::tui_for_test();
            let parent = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let child = RequestContext::new_for_child(
                Arc::clone(&parent.app),
                &parent,
                1,
                Arc::new(crate::supervisor::mailbox::Inbox::new()),
                "agent_test_1".to_string(),
            );

            let root = Input::from_str(&parent, "hi", None).unwrap();
            assert_eq!(hints(&root.build_messages().unwrap()), 1);
            let spawned = Input::from_str(&child, "hi", None).unwrap();
            assert_eq!(hints(&spawned.build_messages().unwrap()), 0);
        }

        /// The JSON extractor and graph nodes with an output schema must
        /// reply with JSON only, so a chart hint would contradict them.
        #[test]
        #[serial]
        fn a_structured_output_role_gets_no_hint() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let ctx = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let mut role = Role::new("", "answer in JSON");
            role.set_model(ctx.current_model().clone());
            role.set_structured_output(Some(structured_spec()));

            let input = Input::attached_with_role(&ctx, "hi", role, None).unwrap();
            assert_eq!(hints(&input.build_messages().unwrap()), 0);
            let prompt_carried = input.without_structured_output();
            assert_eq!(hints(&prompt_carried.build_messages().unwrap()), 0);
        }

        /// The summarizer, the session autonamer and graph nodes pass their
        /// own role, unlike a turn of the conversation itself.
        #[test]
        #[serial]
        fn an_explicit_role_helper_request_gets_no_hint() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            let ctx = chart_ctx(WorkingMode::Repl, UiMode::Tui, true);
            let mut role = Role::new("summarizer", "summarize");
            role.set_model(ctx.current_model().clone());

            let turn = Input::from_str(&ctx, "hi", None).unwrap();
            assert_eq!(hints(&turn.build_messages().unwrap()), 1);
            let helper = Input::from_str(&ctx, "hi", Some(role)).unwrap();
            assert_eq!(hints(&helper.build_messages().unwrap()), 0);
        }

        /// The REPL and one-shot runs draw no charts, and the key is off by
        /// default.
        #[test]
        #[serial]
        fn the_hint_is_absent_outside_the_tui_and_when_the_key_is_off() {
            let _acp_off = AtomicFlagGuard::set(&ACP_SERVER, false);
            let _headless_off = AtomicFlagGuard::set(&HEADLESS, false);
            for (mode, ui, hint) in [
                (WorkingMode::Cmd, UiMode::Tui, true),
                (WorkingMode::Repl, UiMode::Repl, true),
                (WorkingMode::Repl, UiMode::Tui, false),
            ] {
                let mut ctx = chart_ctx(mode, ui, hint);
                ctx.session = Some(Session::default());
                let input = Input::from_str(&ctx, "one", None).unwrap();
                assert_eq!(hints(&input.build_messages().unwrap()), 0, "{ui:?} {hint}");
            }
        }
    }
}
