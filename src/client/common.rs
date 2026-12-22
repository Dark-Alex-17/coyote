use super::*;

use super::access_token::{distrust_access_token, get_access_token};
use super::structured_output::{SchemaDialect, StructuredOutputSpec};
use crate::config::{RenderMode, RunCallOutcome, paths};
use crate::events::{Event, NoticeKind, Origin, bus};
use crate::hooks::{self, HookEvent};
use crate::prompt::{self, Prompter};
use crate::turn::{BusyGuard, emit_assistant_text, emit_notice};
use crate::{
    config::{AppConfig, Input, RequestContext},
    function::{FunctionDeclaration, ToolCall, ToolResult, eval_tool_calls, loop_guard_exempt},
    render::render_stream,
    utils::*,
};

use crate::vault::Vault;
use anyhow::{Context, Result, bail};
use fancy_regex::Regex;
use indexmap::IndexMap;
use parking_lot::Mutex;
use reqwest::{Client as ReqwestClient, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub const MODELS_YAML: &str = include_str!("../../models.yaml");

pub static ALL_PROVIDER_MODELS: LazyLock<Vec<ProviderModels>> = LazyLock::new(|| {
    paths::local_models_override()
        .ok()
        .unwrap_or_else(|| serde_yaml::from_str(MODELS_YAML).unwrap())
});

static EMBEDDING_MODEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"((^|/)(bge-|e5-|uae-|gte-|text-)|embed|multilingual|minilm)").unwrap()
});

static ESCAPE_SLASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?<!\\)/").unwrap());

#[async_trait::async_trait]
pub trait Client: Sync + Send {
    fn app_config(&self) -> &AppConfig;

    fn extra_config(&self) -> Option<&ExtraConfig>;

    fn patch_config(&self) -> Option<&RequestPatch>;

    fn name(&self) -> &str;

    fn model(&self) -> &Model;

    fn supports_oauth(&self) -> bool {
        false
    }

    fn native_structured_output_dialect(&self) -> Option<SchemaDialect> {
        None
    }

    fn completion_data(&self, input: &Input, stream: bool) -> Result<ChatCompletionsData> {
        let mut data = input.prepare_completion_data(self.model(), stream)?;
        drop_unwritten_structured_output(self.native_structured_output_dialect(), &mut data);
        Ok(data)
    }

    fn build_client(&self) -> Result<ReqwestClient> {
        let mut builder = ReqwestClient::builder();
        let extra = self.extra_config();
        let timeout = extra.and_then(|v| v.connect_timeout).unwrap_or(10);
        let read_timeout = extra.and_then(|v| v.read_timeout).unwrap_or(300);
        if let Some(proxy) = extra.and_then(|v| v.proxy.as_deref()) {
            builder = set_proxy(builder, proxy)?;
        }
        if let Some(user_agent) = self.app_config().user_agent.as_ref() {
            builder = builder.user_agent(user_agent);
        }
        if read_timeout > 0 {
            builder = builder.read_timeout(Duration::from_secs(read_timeout));
        }
        let client = builder
            .connect_timeout(Duration::from_secs(timeout))
            .build()
            .with_context(|| "Failed to build client")?;
        Ok(client)
    }

    /// On a 401 the cached access token is distrusted and the call retried
    /// exactly once; the retry re-runs the per-client prepare step, which
    /// sees the rejection marker, force-refreshes the token, and rebuilds
    /// the whole request. A second 401 propagates the original error; any
    /// other retry failure propagates as-is.
    async fn chat_completions(&self, input: Input) -> Result<ChatCompletionsOutput> {
        if self.app_config().dry_run {
            let content = input.echo_messages();
            return Ok(ChatCompletionsOutput::new(&content));
        }
        let client = self.build_client()?;
        let data = self.completion_data(&input, false)?;
        let err = match self.chat_completions_inner(&client, data).await {
            Ok(output) => return Ok(output),
            Err(err) => err,
        };
        let ret = if should_retry_auth(&err, self.name()) {
            debug!(
                "provider '{}' rejected access token (401); refreshing and retrying once",
                self.name()
            );
            let data = self.completion_data(&input, false)?;
            match self.chat_completions_inner(&client, data).await {
                Err(retry_err) if is_auth_error(&retry_err) => Err(err),
                ret => ret,
            }
        } else {
            Err(err)
        };
        ret.with_context(|| "Failed to call chat-completions api")
    }

    /// Same retry-once-on-401 semantics as [`Self::chat_completions`], but
    /// only while the handler has received nothing yet: retrying after
    /// partial output has streamed would render it to the user twice. The
    /// retry lives inside the same `select!` arm so abort stays responsive.
    async fn chat_completions_streaming(
        &self,
        input: &Input,
        handler: &mut SseHandler,
    ) -> Result<()> {
        let abort_signal = handler.abort();
        let input = input.clone();
        tokio::select! {
            ret = async {
                if self.app_config().dry_run {
                    let content = input.echo_messages();
                    handler.text(&content)?;
                    return Ok(());
                }
                let client = self.build_client()?;
                let data = self.completion_data(&input, true)?;
                let err = match self.chat_completions_streaming_inner(&client, handler, data).await {
                    Ok(()) => return Ok(()),
                    Err(err) => err,
                };
                if handler.has_received_content() || !should_retry_auth(&err, self.name()) {
                    return Err(err);
                }
                debug!(
                    "provider '{}' rejected access token (401); refreshing and retrying once",
                    self.name()
                );
                let data = self.completion_data(&input, true)?;
                match self.chat_completions_streaming_inner(&client, handler, data).await {
                    Err(retry_err) if is_auth_error(&retry_err) => Err(err),
                    ret => ret,
                }
            } => {
                handler.done();
                ret.with_context(|| "Failed to call chat-completions api")
            }
            _ = wait_abort_signal(&abort_signal) => {
                handler.done();
                Ok(())
            },
        }
    }

    /// Same retry-once-on-401 semantics as [`Self::chat_completions`]
    /// (gemini OAuth embeddings route here).
    async fn embeddings(&self, data: &EmbeddingsData) -> Result<EmbeddingsResponse> {
        let client = self.build_client()?;
        let err = match self.embeddings_inner(&client, data).await {
            Ok(output) => return Ok(output),
            Err(err) => err,
        };
        let ret = if should_retry_auth(&err, self.name()) {
            debug!(
                "provider '{}' rejected access token (401); refreshing and retrying once",
                self.name()
            );
            match self.embeddings_inner(&client, data).await {
                Err(retry_err) if is_auth_error(&retry_err) => Err(err),
                ret => ret,
            }
        } else {
            Err(err)
        };
        ret.context("Failed to call embeddings api")
    }

    async fn rerank(&self, data: &RerankData) -> Result<RerankResponse> {
        let client = self.build_client()?;
        self.rerank_inner(&client, data)
            .await
            .context("Failed to call rerank api")
    }

    async fn chat_completions_inner(
        &self,
        client: &ReqwestClient,
        data: ChatCompletionsData,
    ) -> Result<ChatCompletionsOutput>;

    async fn chat_completions_streaming_inner(
        &self,
        client: &ReqwestClient,
        handler: &mut SseHandler,
        data: ChatCompletionsData,
    ) -> Result<()>;

    async fn embeddings_inner(
        &self,
        _client: &ReqwestClient,
        _data: &EmbeddingsData,
    ) -> Result<EmbeddingsResponse> {
        bail!("The client doesn't support embeddings api")
    }

    async fn rerank_inner(
        &self,
        _client: &ReqwestClient,
        _data: &RerankData,
    ) -> Result<RerankResponse> {
        bail!("The client doesn't support rerank api")
    }

    fn request_builder(
        &self,
        client: &reqwest::Client,
        mut request_data: RequestData,
    ) -> RequestBuilder {
        self.patch_request_data(&mut request_data);
        request_data.into_builder(client)
    }

    /// Patches are chat-shaped unless keyed otherwise: on the Responses wire
    /// only the `responses` sub-patch of a model patch and the `responses`
    /// section of a client patch apply, so chat-only keys never leak into a
    /// responses body.
    fn patch_request_data(&self, request_data: &mut RequestData) {
        let model_type = self.model().model_type();
        let wire = request_data.wire;
        if let Some(patch) = self.model().patch() {
            match wire {
                WireApi::Chat => request_data.apply_patch(patch.clone()),
                WireApi::Responses => {
                    if let Some(patch) = patch.get("responses") {
                        request_data.apply_patch(patch.clone());
                    }
                }
            }
        }

        let api_name = match wire {
            WireApi::Responses => "responses",
            WireApi::Chat => model_type.api_name(),
        };
        let patch_map = std::env::var(get_env_name(&format!(
            "patch_{}_{api_name}",
            self.model().client_name(),
        )))
        .ok()
        .and_then(|v| serde_json::from_str(&v).ok())
        .or_else(|| {
            self.patch_config().and_then(|v| match wire {
                WireApi::Responses => v.responses.clone(),
                WireApi::Chat => model_type.extract_patch(v).cloned(),
            })
        });
        let patch_map = match patch_map {
            Some(v) => v,
            _ => return,
        };
        for (key, patch) in patch_map {
            let key = ESCAPE_SLASH_RE.replace_all(&key, r"\/");
            if let Ok(regex) = Regex::new(&format!("^({key})$"))
                && let Ok(true) = regex.is_match(self.model().name())
            {
                request_data.apply_patch(patch);
                return;
            }
        }
    }
}

/// A client with no native dialect has no way to send the spec, so it
/// never reaches that client's body builder.
fn drop_unwritten_structured_output(
    dialect: Option<SchemaDialect>,
    data: &mut ChatCompletionsData,
) {
    if dialect.is_none() {
        data.structured_output = None;
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self::OpenAIConfig(OpenAIConfig::default())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ExtraConfig {
    pub proxy: Option<String>,
    pub connect_timeout: Option<u64>,
    pub read_timeout: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RequestPatch {
    pub chat_completions: Option<ApiPatch>,
    pub responses: Option<ApiPatch>,
    pub embeddings: Option<ApiPatch>,
    pub rerank: Option<ApiPatch>,
}

pub type ApiPatch = IndexMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WireApi {
    Responses,
    Chat,
}

#[derive(Debug)]
pub struct RequestData {
    pub url: String,
    pub headers: IndexMap<String, String>,
    pub body: Value,
    pub wire: WireApi,
}

impl RequestData {
    pub fn new<T>(url: T, body: Value) -> Self
    where
        T: std::fmt::Display,
    {
        Self {
            url: url.to_string(),
            headers: Default::default(),
            body,
            wire: WireApi::Chat,
        }
    }

    pub fn wire(mut self, wire: WireApi) -> Self {
        self.wire = wire;
        self
    }

    pub fn bearer_auth<T>(&mut self, auth: T)
    where
        T: std::fmt::Display,
    {
        self.headers
            .insert("authorization".into(), format!("Bearer {auth}"));
    }

    pub fn header<K, V>(&mut self, key: K, value: V)
    where
        K: std::fmt::Display,
        V: std::fmt::Display,
    {
        self.headers.insert(key.to_string(), value.to_string());
    }

    pub fn into_builder(self, client: &ReqwestClient) -> RequestBuilder {
        let RequestData {
            url, headers, body, ..
        } = self;
        debug!("Request {url} {body}");

        let mut builder = client.post(url);
        for (key, value) in headers {
            builder = builder.header(key, value);
        }
        builder = builder.json(&body);
        builder
    }

    pub fn apply_patch(&mut self, patch: Value) {
        if let Some(patch_url) = patch["url"].as_str() {
            self.url = patch_url.into();
        }
        if let Some(patch_body) = patch.get("body") {
            json_patch::merge(&mut self.body, patch_body)
        }
        if let Some(patch_headers) = patch["headers"].as_object() {
            for (key, value) in patch_headers {
                if let Some(value) = value.as_str() {
                    self.header(key, value)
                } else if value.is_null() {
                    self.headers.swap_remove(key);
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct ChatCompletionsData {
    pub messages: Vec<Message>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub reasoning_effort: Option<String>,
    pub functions: Option<Vec<FunctionDeclaration>>,
    pub stream: bool,
    /// Cache TTL for the system prompt and tool declarations (`"1h"`), or
    /// None for the provider default. Only the Anthropic clients read it.
    pub prompt_cache_ttl: Option<String>,
    /// Set from the role's spec when the model's capability flag allows it
    /// and the client has a native dialect: Some means this client writes it
    /// into the body. See `Client::completion_data`.
    pub structured_output: Option<StructuredOutputSpec>,
    /// Asks the Anthropic clients for a cache breakpoint on the first block of
    /// the first user message, which then holds a prefix shared across calls.
    pub cache_leading_user_block: bool,
    /// The two moving history breakpoints omit `ttl` (provider default 5m)
    /// while the stable ones keep `prompt_cache_ttl`. Only the Anthropic
    /// format clients read it.
    pub history_uses_default_ttl: bool,
    /// Asks for a text-only response while the tools stay declared: the
    /// response right after a round that handed the model a mid-turn user
    /// message. Only set when `functions` is Some, and only the Claude
    /// Messages format clients read it.
    pub forbid_tool_calls: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ChatCompletionsOutput {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub thinking: Vec<ThinkingBlock>,
    /// Reasoning the provider returned with no block to replay (Gemini
    /// thought parts, Cohere thinking content). Shown only; never stored
    /// in history or sent back.
    pub display_thinking: Vec<String>,
    pub usage: Option<TokenUsage>,
    /// Set when the provider stopped on a refusal after writing some of the reply. The
    /// text is still returned as the answer; the callers call `RunUsage::record_refusal`
    /// for it and nothing else changes. A stream reports the same case through
    /// `SseHandler::refused_after_output`.
    pub refusal: Option<ProviderRefusal>,
}

impl ChatCompletionsOutput {
    pub fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    /// The part of `cache_creation_input_tokens` written at the 1h TTL; the
    /// rest was written at the default 5m TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_1h_input_tokens: Option<u64>,
}

/// Anthropic bills a 1h cache write at twice the base input price.
const CACHE_WRITE_1H_INPUT_PRICE_MULTIPLIER: f64 = 2.0;

impl TokenUsage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
            && self.cache_creation_1h_input_tokens.is_none()
    }

    /// Prompt-side tokens the API reported for one request: fresh input plus
    /// cache writes and cache reads. The buckets are disjoint (see
    /// [`Self::billed_cost_usd`]), so the terms sum without adjustment; saturating.
    pub fn total_prompt_tokens(&self) -> u64 {
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
            .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
    }

    pub fn accumulate(&mut self, other: &TokenUsage) {
        fn add(acc: &mut Option<u64>, value: Option<u64>) {
            if let Some(value) = value {
                *acc = Some(acc.unwrap_or(0).saturating_add(value));
            }
        }
        add(&mut self.input_tokens, other.input_tokens);
        add(&mut self.output_tokens, other.output_tokens);
        add(
            &mut self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        add(
            &mut self.cache_read_input_tokens,
            other.cache_read_input_tokens,
        );
        add(
            &mut self.cache_creation_1h_input_tokens,
            other.cache_creation_1h_input_tokens,
        );
    }

    /// Cache writes at the default 5m TTL: the total less the 1h part, saturating.
    pub fn cache_creation_5m_input_tokens(&self) -> u64 {
        self.cache_creation_input_tokens
            .unwrap_or(0)
            .saturating_sub(self.cache_creation_1h_input_tokens.unwrap_or(0))
    }

    /// [`Self::billed_cost_usd`] for display: a zero total is `None`,
    /// nothing billed, nothing to show.
    pub fn cost_usd(&self, model: &Model) -> Option<f64> {
        self.billed_cost_usd(model).filter(|total| *total > 0.0)
    }

    /// USD cost of this usage at the given model's prices (USD per 1M
    /// tokens), used for run accounting. The four reported buckets are
    /// disjoint on both Anthropic direct and Bedrock Converse (`input_tokens`
    /// excludes cache tokens), so the terms sum without adjustment; the 1h
    /// part is a subset of the cache writes, not a fifth bucket. Strict on missing
    /// prices: any nonzero component without a price yields `None` rather
    /// than a silent undercount. Unlike [`Self::cost_usd`], a zero total is a
    /// known cost. Cache writes are priced per TTL: 5m at the catalog's
    /// cache-write price, 1h at a multiple of the input price.
    /// A long-context tier, chosen by [`Self::total_prompt_tokens`], reprices
    /// every bucket (see [`Model::prices_for`]).
    pub fn billed_cost_usd(&self, model: &Model) -> Option<f64> {
        fn term(tokens: Option<u64>, price: Option<f64>) -> Option<f64> {
            match tokens.unwrap_or(0) {
                0 => Some(0.0),
                tokens => Some(tokens as f64 * price? / 1_000_000.0),
            }
        }
        let prices = model.prices_for(self.total_prompt_tokens());
        let write_1h_price = prices
            .input
            .map(|price| price * CACHE_WRITE_1H_INPUT_PRICE_MULTIPLIER);
        Some(
            term(self.input_tokens, prices.input)?
                + term(self.output_tokens, prices.output)?
                + term(self.cache_read_input_tokens, prices.cache_read)?
                + term(
                    Some(self.cache_creation_5m_input_tokens()),
                    prices.cache_write,
                )?
                + term(self.cache_creation_1h_input_tokens, write_1h_price)?,
        )
    }
}

/// Usage of one whole run: every API call that reported usage from a context and its
/// branch forks, readable by whoever holds a clone of the handle after the context
/// itself is gone.
#[derive(Debug, Default)]
pub struct RunUsage {
    inner: Mutex<RunUsageSnapshot>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RunUsageSnapshot {
    pub tokens: TokenUsage,
    /// Summed over the priced calls only; `None` until one call is priced.
    pub cost_usd: Option<f64>,
    /// Every `record` call; the caller decides what counts as reported usage.
    pub calls: u32,
    /// Calls whose usage could not be priced, so `cost_usd` undercounts by them.
    pub unpriced_calls: u32,
    /// Set by [`RunUsage::record_refusal`]. Only the envoy reads it, to keep such a
    /// reply out of its thread memory.
    pub refused_after_output: bool,
}

impl RunUsage {
    pub fn record(&self, usage: &TokenUsage, cost_usd: Option<f64>) {
        let mut inner = self.inner.lock();
        inner.tokens.accumulate(usage);
        match cost_usd {
            Some(cost) => inner.cost_usd = Some(inner.cost_usd.unwrap_or(0.0) + cost),
            None => inner.unpriced_calls = inner.unpriced_calls.saturating_add(1),
        }
        inner.calls = inner.calls.saturating_add(1);
    }

    /// Notes that a call in this run came back with text and a provider refusal.
    pub fn record_refusal(&self) {
        self.inner.lock().refused_after_output = true;
    }

    pub fn snapshot(&self) -> RunUsageSnapshot {
        self.inner.lock().clone()
    }
}

impl RunUsageSnapshot {
    /// Prompt-side tokens (input, cache reads, cache writes) plus output, saturating.
    pub fn total_tokens(&self) -> u64 {
        self.tokens
            .total_prompt_tokens()
            .saturating_add(self.tokens.output_tokens.unwrap_or(0))
    }
}

#[derive(Debug)]
pub struct EmbeddingsData {
    pub texts: Vec<String>,
    pub query: bool,
}

impl EmbeddingsData {
    pub fn new(texts: Vec<String>, query: bool) -> Self {
        Self { texts, query }
    }

    /// chars/4 estimate of the input tokens, for providers that report none.
    pub fn estimated_usage(&self) -> TokenUsage {
        let input: usize = self
            .texts
            .iter()
            .map(|text| estimate_token_length(text))
            .sum();
        TokenUsage {
            input_tokens: Some(input as u64),
            ..Default::default()
        }
    }
}

pub type EmbeddingsOutput = Vec<Vec<f32>>;

#[derive(Debug, Default)]
pub struct EmbeddingsResponse {
    pub vectors: EmbeddingsOutput,
    /// `None` when the provider reports no usage.
    pub usage: Option<TokenUsage>,
}

#[derive(Debug)]
pub struct RerankData {
    pub query: String,
    pub documents: Vec<String>,
    pub top_n: usize,
}

impl RerankData {
    pub fn new(query: String, documents: Vec<String>, top_n: usize) -> Self {
        Self {
            query,
            documents,
            top_n,
        }
    }

    /// chars/4 estimate of the input tokens, for providers that report none.
    /// The query is counted once per document, as rerank providers bill it.
    pub fn estimated_usage(&self) -> TokenUsage {
        let query = estimate_token_length(&self.query) * self.documents.len();
        let documents: usize = self
            .documents
            .iter()
            .map(|doc| estimate_token_length(doc))
            .sum();
        TokenUsage {
            input_tokens: Some((query + documents) as u64),
            ..Default::default()
        }
    }
}

pub type RerankOutput = Vec<RerankResult>;

#[derive(Debug, Default)]
pub struct RerankResponse {
    pub results: RerankOutput,
    /// `None` when the provider reports no usage.
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Deserialize)]
pub struct RerankResult {
    pub index: usize,
}

pub type PromptAction<'a> = (&'a str, &'a str, Option<&'a str>, bool);

/// Says why a typed client name is refused, or `None` to accept it.
pub type NameCheck<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

/// The human chose to go back and pick another client name rather than
/// reuse a vault secret the name already maps to.
#[derive(Debug)]
pub(crate) struct ChooseAnotherName;

impl std::fmt::Display for ChooseAnotherName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Choose a different client name")
    }
}

impl std::error::Error for ChooseAnotherName {}

/// The keys among `keys` that already exist in the vault and that the human
/// agreed to reuse. Checked before any value is asked or written, since
/// backends disagree on duplicates: some error, others overwrite silently.
/// Reuse is the only offer unless the caller asked for the client name, in
/// which case going back to that question surfaces as [`ChooseAnotherName`].
pub(crate) fn reuse_existing_secrets(
    vault: &Vault,
    keys: &[String],
    name_asked: bool,
    prompter: &dyn Prompter,
) -> Result<HashSet<String>> {
    if keys.is_empty() {
        return Ok(HashSet::new());
    }
    let existing: HashSet<String> = vault.list_secrets(false)?.into_iter().collect();
    reuse_listed_secrets(&existing, keys, name_asked, prompter)
}

fn reuse_listed_secrets(
    existing: &HashSet<String>,
    keys: &[String],
    name_asked: bool,
    prompter: &dyn Prompter,
) -> Result<HashSet<String>> {
    let mut reused = HashSet::new();
    for key in keys.iter().filter(|key| existing.contains(*key)) {
        let reuse = format!("Reuse the existing secret {key}");
        let mut options = vec![reuse.clone()];
        if name_asked {
            options.push(ChooseAnotherName.to_string());
        }
        let question = format!("The vault already holds a secret named {key}:");
        if prompt::select_closed(prompter, &question, options)? != reuse {
            return Err(ChooseAnotherName.into());
        }
        reused.insert(key.clone());
    }
    Ok(reused)
}

pub(crate) fn validate_client_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Client name cannot be empty");
    }

    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("Invalid client name '{name}': only letters, digits, '-', and '_' are allowed");
    }

    Ok(())
}

/// `name` is the client name the caller asked for; `None` names the client
/// after its type and offers no way back to a name question.
pub async fn create_config(
    prompts: &[PromptAction<'static>],
    client: &str,
    name: Option<&str>,
    vault: &Vault,
    prompter: &dyn Prompter,
) -> Result<(String, Value)> {
    let name_asked = name.is_some();
    let name = name.unwrap_or(client);
    let mut config = json!({
        "type": client,
    });
    if name != client {
        config["name"] = name.into();
    }
    let env_name = |key: &str| {
        format!("{name}-{key}")
            .to_ascii_uppercase()
            .replace("_", "-")
    };
    let secret_keys: Vec<String> = prompts
        .iter()
        .filter(|(_, _, _, is_secret)| *is_secret)
        .map(|(key, ..)| env_name(key))
        .collect();
    let reused = reuse_existing_secrets(vault, &secret_keys, name_asked, prompter)?;
    for (key, desc, help_message, is_secret) in prompts {
        let env_name = env_name(key);
        let required = std::env::var(&env_name).is_err();
        let value = if !is_secret {
            prompt_input_string(prompter, desc, required, *help_message)?
        } else {
            if !reused.contains(&env_name) {
                vault.add_secret(&env_name, prompter)?;
            }
            format!("{{{{{}}}}}", env_name)
        };
        if !value.is_empty() {
            config[key] = value.into();
        }
    }
    let model = set_client_models_config(&mut config, client, name, None, prompter).await?;
    let clients = json!(vec![config]);
    Ok((model, clients))
}

/// `client` is the provider key picked from the client list. `name`, when
/// the caller asked for it, replaces the generic provider's name question.
/// `name_check` returns why the generic provider's typed name is refused,
/// so it is asked again before anything reaches the vault.
pub async fn create_openai_compatible_client_config(
    client: &str,
    name: Option<&str>,
    name_check: Option<NameCheck<'_>>,
    vault: &Vault,
    prompter: &dyn Prompter,
) -> Result<Option<(String, Value)>> {
    openai_compatible_client_config_with(client, name, name_check, vault, prompter, fetch_models)
        .await
}

async fn openai_compatible_client_config_with(
    client: &str,
    name: Option<&str>,
    name_check: Option<NameCheck<'_>>,
    vault: &Vault,
    prompter: &dyn Prompter,
    fetcher: impl AsyncFnOnce(&str, Option<&str>) -> Result<Vec<String>>,
) -> Result<Option<(String, Value)>> {
    let api_base = OPENAI_COMPATIBLE_PROVIDERS
        .into_iter()
        .find(|(name, _)| client == *name)
        .map(|(_, api_base)| api_base)
        .unwrap_or("http(s)://{API_ADDR}/v1");

    // A caller that vets the typed name is one that can ask for it again.
    let name_asked = name.is_some() || name_check.is_some();
    let name = match name {
        Some(name) => name.to_string(),
        None if client == OpenAICompatibleClient::NAME => {
            prompt_provider_name(prompter, name_check)?
        }
        None => client.to_string(),
    };

    let mut config = json!({
        "type": OpenAICompatibleClient::NAME,
    });
    if name != OpenAICompatibleClient::NAME {
        config["name"] = name.as_str().into();
    }

    let api_base = if api_base.contains('{') {
        prompt_input_string(
            prompter,
            "API Base",
            true,
            Some(&format!("e.g. {api_base}")),
        )?
    } else {
        api_base.to_string()
    };
    config["api_base"] = api_base.into();

    let has_bundled_oauth = ALL_PROVIDER_MODELS
        .iter()
        .any(|p| p.provider == client && p.oauth.is_some());

    let use_oauth = if has_bundled_oauth {
        let choice = prompt::select_closed(
            prompter,
            "Authentication method:",
            vec!["API Key".to_string(), "OAuth".to_string()],
        )?;
        choice == "OAuth"
    } else {
        false
    };

    let mut api_key = None;
    if use_oauth {
        config["auth"] = "oauth".into();
    } else {
        let key_name = api_key_name(&name);
        let placeholder = format!("{{{{{key_name}}}}}");
        // The key is optional, so a vault that cannot list (sandbox, remote
        // backend down) must not stop setup of a keyless server. A typed key
        // is refused instead, since storing it could overwrite a secret the
        // listing would have offered for reuse.
        let listing = vault.list_secrets(false);
        let reused = match &listing {
            Ok(names) => {
                let existing: HashSet<String> = names.iter().cloned().collect();
                reuse_listed_secrets(
                    &existing,
                    std::slice::from_ref(&key_name),
                    name_asked,
                    prompter,
                )?
            }
            Err(_) => HashSet::new(),
        };
        if reused.contains(&key_name) {
            api_key = Some(vault.get_secret(&key_name, false)?);
            config["api_key"] = placeholder.into();
        } else {
            let value = prompt::password(prompter, "API Key (optional):")?;
            if !value.is_empty() {
                listing.with_context(|| {
                    format!(
                        "{key_name} was not stored: the vault could not be checked for an existing secret"
                    )
                })?;
                vault.set_secret_value(&key_name, &value)?;
                config["api_key"] = placeholder.into();
                api_key = Some(value);
            }
        }
    }

    let model = set_client_models_config_with(
        &mut config,
        client,
        &name,
        api_key.as_deref(),
        prompter,
        fetcher,
    )
    .await?;
    let clients = json!(vec![config]);
    Ok(Some((model, clients)))
}

/// The name a client's API key goes by, both as the vault secret and as the
/// environment variable read in its place.
pub(crate) fn api_key_name(name: &str) -> String {
    format!("{name}_API_KEY")
        .to_ascii_uppercase()
        .replace('-', "_")
}

/// The generic provider's name: spaces become '-', and anything else
/// outside `[A-Za-z0-9_-]`, or refused by `name_check`, is asked again.
/// Surrounding whitespace is dropped first.
fn prompt_provider_name(
    prompter: &dyn Prompter,
    name_check: Option<NameCheck<'_>>,
) -> Result<String> {
    let label = "Provider Name (required):";
    let mut question = label.to_string();
    loop {
        let name = prompt::required_input(prompter, &question, None, None)?
            .trim()
            .replace(' ', "-");
        let refusal = match validate_client_name(&name) {
            Ok(()) => name_check.and_then(|check| check(&name)),
            Err(err) => Some(err.to_string()),
        };
        match refusal {
            None => return Ok(name),
            Some(reason) => question = prompt::reask(&format!("{reason}."), label),
        }
    }
}

fn llm_request_extras(client: &dyn Client) -> Vec<(&'static str, String)> {
    vec![
        ("COYOTE_LLM_PROVIDER", client.name().to_string()),
        ("COYOTE_LLM_MODEL", client.model().id()),
    ]
}

fn llm_completed_extras(client: &dyn Client, started_at: Instant) -> Vec<(&'static str, String)> {
    let mut extras = llm_request_extras(client);
    extras.push((
        "COYOTE_LLM_DURATION_MS",
        started_at.elapsed().as_millis().to_string(),
    ));
    extras
}

fn llm_failed_extras(
    client: &dyn Client,
    err: Option<&anyhow::Error>,
    aborted: bool,
) -> Vec<(&'static str, String)> {
    let mut extras = llm_request_extras(client);
    if aborted {
        extras.push(("COYOTE_LLM_ERROR_KIND", "aborted".to_string()));
    } else if let Some(api_err) = err.and_then(|err| err.downcast_ref::<ApiStatusError>()) {
        extras.push(("COYOTE_LLM_ERROR_KIND", "api_error".to_string()));
        extras.push(("COYOTE_LLM_STATUS", api_err.status.to_string()));
    } else {
        extras.push(("COYOTE_LLM_ERROR_KIND", "other".to_string()));
    }
    extras.push((
        "COYOTE_LLM_ERROR",
        // The immediate error only, matching COYOTE_TOOL_ERROR; the context
        // chain below it stays out of the env.
        err.map(|err| err.to_string())
            .unwrap_or_else(|| "Aborted.".to_string()),
    ));

    extras
}

fn succeeded_call<'a>(usage: Option<&'a TokenUsage>, model: &Model) -> RunCallOutcome<'a> {
    RunCallOutcome::Succeeded {
        usage,
        cost: usage.and_then(|usage| usage.billed_cost_usd(model)),
    }
}

/// A streamed call's usage, with estimates for what the provider did not
/// report. A stream that delivered content or ran to completion was billed;
/// one aborted or failed before any content is charged only what the
/// provider reported. A stream cut short keeps no reported output count
/// below what it streamed: Claude reports a provisional output count in
/// `message_start` that only `message_delta` finalises.
fn streamed_usage(
    mut usage: Option<TokenUsage>,
    has_content: bool,
    completed: bool,
    output_estimate: u64,
    prompt_tokens: impl FnOnce() -> u64,
) -> (Option<TokenUsage>, UsageEstimate) {
    if !completed
        && let Some(usage) = usage.as_mut()
        && usage
            .output_tokens
            .is_some_and(|output| output < output_estimate)
    {
        usage.output_tokens = None;
    }
    fill_missing_usage(
        usage,
        has_content || completed,
        prompt_tokens,
        output_estimate,
    )
}

pub async fn call_chat_completions(
    input: &Input,
    print: bool,
    extract_code: bool,
    client: &dyn Client,
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
) -> Result<(String, Vec<ToolResult>)> {
    let is_child_agent = ctx.current_depth > 0;
    let suppress_spinner = is_child_agent || ctx.render_mode == RenderMode::Silent;
    hooks::fire(
        HookEvent::LlmRequestStarted,
        ctx,
        &llm_request_extras(client),
        None,
    );
    let request_started_at = Instant::now();
    let ui = Arc::clone(&ctx.ui);
    let busy = (!suppress_spinner).then(|| BusyGuard::show(ui.as_ref(), "Generating"));
    // Spinner suppression and interrupt ownership are different questions:
    // an agent node running inline in a graph turn has depth > 0 (no spinner
    // of its own) yet still owns the turn's Ctrl-C, while a spawned child
    // does not, so the policy is not derived from `is_child_agent`.
    // The empty message keeps this helper's own spinner dark (the sink owns
    // the indicator); the call stays for its Ctrl-C and abort arms.
    let ret = abortable_run_with_spinner(
        client.chat_completions(input.clone()),
        "",
        abort_signal.clone(),
        ctx.interrupt_policy(),
    )
    .await;
    drop(busy);

    match ret {
        Ok(ret) => {
            hooks::fire(
                HookEvent::LlmRequestCompleted,
                ctx,
                &llm_completed_extras(client, request_started_at),
                None,
            );
            let output_estimate = estimate_reply_output_tokens(&ret);
            let ChatCompletionsOutput {
                mut text,
                tool_calls,
                thinking,
                display_thinking,
                usage,
                refusal,
            } = ret;
            let (usage, estimate) = fill_missing_usage(
                usage,
                true,
                || input.estimate_prompt_tokens(client.model()),
                output_estimate,
            );
            ctx.record_run_call(succeeded_call(usage.as_ref(), client.model()));
            // The non-streaming transport only learns of thinking after the
            // fact; the back-to-back pair, published ahead of the text, keeps
            // bus consumers consistent with what a streamed reply would have
            // published. OpenAI-compatible replies fold `reasoning_content`
            // into the text as a `<think>` span and leave `thinking` empty.
            let carried_thinking = !thinking.is_empty()
                || !display_thinking.is_empty()
                || text.trim_start().starts_with("<think>");
            if carried_thinking && ctx.render_mode != RenderMode::Silent {
                let origin = Origin::from(&*ctx);
                bus().publish(Event::ThinkingStarted {
                    origin: origin.clone(),
                });
                for block in &thinking {
                    publish_thinking_text(block, &origin);
                }
                for text in &display_thinking {
                    publish_display_thinking(text, &origin);
                }
                bus().publish(Event::ThinkingStopped { origin });
            }
            if !text.is_empty() {
                if extract_code {
                    text = extract_code_block(&strip_think_tag(&text)).to_string();
                }
                if print && !json_output() {
                    emit_assistant_text(ui.as_ref(), &ctx.app.config, &text, Origin::from(&*ctx))?;
                }
            }
            ctx.record_token_usage_estimated(usage, client.model(), estimate);
            if refusal.is_some() {
                ctx.run_usage.record_refusal();
            }
            finish_completion(ctx, text, tool_calls, thinking).await
        }
        Err(err) => {
            ctx.record_run_call(RunCallOutcome::Failed);
            hooks::fire(
                HookEvent::LlmRequestFailed,
                ctx,
                &llm_failed_extras(client, Some(&err), abort_signal.aborted()),
                None,
            );
            Err(err)
        }
    }
}

pub async fn call_chat_completions_streaming(
    input: &Input,
    client: &dyn Client,
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
) -> Result<(String, Vec<ToolResult>)> {
    call_chat_completions_streaming_to(StreamTarget::Terminal, input, client, ctx, abort_signal)
        .await
}

/// Where a streaming reply's deltas go once the SSE handler has parsed them.
pub enum StreamTarget {
    /// The process terminal through `ctx.ui`.
    Terminal,
}

/// Republishes each text delta on the event bus and hands the event on to
/// `out`. Stops on `Done`, when the handler drops its sender, or when the
/// consumer behind `out` has gone away (a sink that aborted is not an error).
async fn forward_deltas(
    mut rx: UnboundedReceiver<SseEvent>,
    out: UnboundedSender<SseEvent>,
    origin: Origin,
) {
    while let Some(ev) = rx.recv().await {
        if let SseEvent::Text(t) = &ev {
            bus().publish(Event::TextDelta {
                text: t.clone(),
                origin: origin.clone(),
            });
        }
        let done = matches!(ev, SseEvent::Done);
        if out.send(ev).is_err() || done {
            break;
        }
    }
}

pub async fn call_chat_completions_streaming_to(
    target: StreamTarget,
    input: &Input,
    client: &dyn Client,
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
) -> Result<(String, Vec<ToolResult>)> {
    let (tx, rx) = unbounded_channel();
    let mut handler = SseHandler::new(tx, abort_signal.clone());
    let origin = Origin::from(&*ctx);
    handler.set_origin(origin.clone());
    let silent = ctx.render_mode == RenderMode::Silent;
    if silent {
        handler.set_silent(true);
    }
    let ui = Arc::clone(&ctx.ui);

    hooks::fire(
        HookEvent::LlmRequestStarted,
        ctx,
        &llm_request_extras(client),
        None,
    );
    let request_started_at = Instant::now();
    // A silent run keeps the plain drain even when `ctx.ui` would render:
    // graph branches and the ACP server rely on nothing reaching the
    // terminal from here.
    let (send_ret, render_ret) = match target {
        StreamTarget::Terminal if silent => tokio::join!(
            client.chat_completions_streaming(input, &mut handler),
            render_stream(rx, client.app_config(), abort_signal.clone(), true),
        ),
        StreamTarget::Terminal => {
            let (sink_tx, sink_rx) = unbounded_channel();
            let (send_ret, (), render_ret) = tokio::join!(
                client.chat_completions_streaming(input, &mut handler),
                forward_deltas(rx, sink_tx, origin.clone()),
                ui.stream(client.app_config(), sink_rx, abort_signal.clone()),
            );
            (send_ret, render_ret)
        }
    };

    let aborted_ctrlc = handler.abort().aborted_ctrlc();
    let aborted_ctrld = handler.abort().aborted_ctrld();
    let output_estimate = handler.output_token_estimate();
    let has_content = handler.has_received_content();
    let refused_after_output = handler.refused_after_output();

    // Record usage before any early return: the provider bills an interrupted
    // call's input tokens (reported in message_start), so abort and error
    // paths must still count toward the session totals.
    let (text, tool_calls, thinking, usage) = handler.take();
    let (usage, estimate) = streamed_usage(
        usage,
        has_content,
        send_ret.is_ok() && !aborted_ctrlc && !aborted_ctrld,
        output_estimate,
        || input.estimate_prompt_tokens(client.model()),
    );
    let succeeded = !aborted_ctrld && !aborted_ctrlc && render_ret.is_ok() && send_ret.is_ok();
    ctx.record_run_call(if succeeded {
        succeeded_call(usage.as_ref(), client.model())
    } else {
        RunCallOutcome::Failed
    });
    ctx.record_token_usage_estimated(usage, client.model(), estimate);
    if refused_after_output {
        ctx.run_usage.record_refusal();
    }

    if aborted_ctrld {
        hooks::fire(
            HookEvent::LlmRequestFailed,
            ctx,
            &llm_failed_extras(client, None, true),
            None,
        );
        bail!("Aborted.");
    }

    if let Err(err) = render_ret {
        hooks::fire(
            HookEvent::LlmRequestFailed,
            ctx,
            &llm_failed_extras(client, Some(&err), false),
            None,
        );
        return Err(err);
    }

    if aborted_ctrlc {
        hooks::fire(
            HookEvent::LlmRequestFailed,
            ctx,
            &llm_failed_extras(client, None, true),
            None,
        );
        if !ctx.working_mode.is_repl() || ctx.session.is_none() {
            bail!("Aborted.");
        }

        if text.is_empty() {
            if !silent && *IS_STDOUT_TERMINAL {
                println!();
                emit_notice(
                    ui.as_ref(),
                    NoticeKind::Interrupted,
                    error_text("Response interrupted"),
                    origin,
                );
            }

            return Ok(("".to_string(), vec![]));
        }

        if !silent && *IS_STDOUT_TERMINAL {
            println!();
            emit_notice(
                ui.as_ref(),
                NoticeKind::Interrupted,
                error_text("Response interrupted"),
                origin,
            );
        }

        return Ok((text, vec![]));
    }

    match send_ret {
        Ok(_) => {
            hooks::fire(
                HookEvent::LlmRequestCompleted,
                ctx,
                &llm_completed_extras(client, request_started_at),
                None,
            );
            if !silent && !text.is_empty() && !text.ends_with('\n') {
                println!();
            }
            finish_completion(ctx, text, tool_calls, thinking).await
        }
        Err(err) => {
            if !silent && !text.is_empty() {
                println!();
            }
            hooks::fire(
                HookEvent::LlmRequestFailed,
                ctx,
                &llm_failed_extras(client, Some(&err), false),
                None,
            );
            Err(err)
        }
    }
}

/// Streaming transport for graph `llm` nodes: accumulates the reply and the
/// transport itself renders nothing; no spinner, delta, or reasoning
/// (tool-call rendering inside `eval_tool_calls` is unchanged from the
/// non-streaming path). Because chunks arrive as they are generated, the
/// reqwest `read_timeout` bounds only stalls between chunks; the caller's
/// own deadline bounds the whole generation. Parity with the non-streaming
/// transport is kept deliberately: the handler's call-loop detection is off
/// (that path never had it), and a model the catalog marks `no_stream`
/// takes the non-streaming request, raced against the abort. An abort
/// observed after the provider call fails outright. Partial output is
/// never returned as success.
pub async fn call_chat_completions_streaming_quiet(
    input: &Input,
    client: &dyn Client,
    ctx: &mut RequestContext,
    abort_signal: AbortSignal,
) -> Result<(String, Vec<ToolResult>)> {
    hooks::fire(
        HookEvent::LlmRequestStarted,
        ctx,
        &llm_request_extras(client),
        None,
    );
    let request_started_at = Instant::now();
    if client.model().no_stream() {
        let output = tokio::select! {
            ret = client.chat_completions(input.clone()) => match ret {
                Ok(output) => output,
                Err(err) => {
                    ctx.record_run_call(RunCallOutcome::Failed);
                    hooks::fire(
                        HookEvent::LlmRequestFailed,
                        ctx,
                        &llm_failed_extras(client, Some(&err), false),
                        None,
                    );
                    return Err(err);
                }
            },
            _ = wait_abort_signal(&abort_signal) => {
                ctx.record_run_call(RunCallOutcome::Failed);
                hooks::fire(
                    HookEvent::LlmRequestFailed,
                    ctx,
                    &llm_failed_extras(client, None, true),
                    None,
                );
                bail!("Aborted.")
            }
        };
        let output_estimate = estimate_reply_output_tokens(&output);
        let ChatCompletionsOutput {
            text,
            tool_calls,
            thinking,
            display_thinking: _,
            usage,
            refusal,
        } = output;
        let (usage, estimate) = fill_missing_usage(
            usage,
            true,
            || input.estimate_prompt_tokens(client.model()),
            output_estimate,
        );
        let aborted = abort_signal.aborted();
        ctx.record_run_call(if aborted {
            RunCallOutcome::Failed
        } else {
            succeeded_call(usage.as_ref(), client.model())
        });
        ctx.record_token_usage_estimated(usage, client.model(), estimate);
        if refusal.is_some() {
            ctx.run_usage.record_refusal();
        }
        if aborted {
            hooks::fire(
                HookEvent::LlmRequestFailed,
                ctx,
                &llm_failed_extras(client, None, true),
                None,
            );
            bail!("Aborted.");
        }
        hooks::fire(
            HookEvent::LlmRequestCompleted,
            ctx,
            &llm_completed_extras(client, request_started_at),
            None,
        );
        return finish_completion(ctx, text, tool_calls, thinking).await;
    }

    // `_rx` outlives the call so `handler.done()` still finds a receiver.
    let (tx, _rx) = unbounded_channel();
    let mut handler = SseHandler::new(tx, abort_signal.clone());
    handler.set_origin(Origin::from(&*ctx));
    handler.set_silent(true);
    handler.set_call_loop_detection(false);

    let send_ret = client.chat_completions_streaming(input, &mut handler).await;

    let output_estimate = handler.output_token_estimate();
    let has_content = handler.has_received_content();
    let refused_after_output = handler.refused_after_output();
    let (text, tool_calls, thinking, usage) = handler.take();
    let aborted = abort_signal.aborted();
    let (usage, estimate) = streamed_usage(
        usage,
        has_content,
        send_ret.is_ok() && !aborted,
        output_estimate,
        || input.estimate_prompt_tokens(client.model()),
    );
    ctx.record_run_call(if aborted || send_ret.is_err() {
        RunCallOutcome::Failed
    } else {
        succeeded_call(usage.as_ref(), client.model())
    });
    ctx.record_token_usage_estimated(usage, client.model(), estimate);
    if refused_after_output {
        ctx.run_usage.record_refusal();
    }

    if aborted {
        hooks::fire(
            HookEvent::LlmRequestFailed,
            ctx,
            &llm_failed_extras(client, None, true),
            None,
        );
        bail!("Aborted.");
    }
    if let Err(err) = send_ret {
        hooks::fire(
            HookEvent::LlmRequestFailed,
            ctx,
            &llm_failed_extras(client, Some(&err), false),
            None,
        );
        return Err(err);
    }

    hooks::fire(
        HookEvent::LlmRequestCompleted,
        ctx,
        &llm_completed_extras(client, request_started_at),
        None,
    );
    finish_completion(ctx, text, tool_calls, thinking).await
}

/// Callers record token usage themselves before calling, so that abort and
/// error paths that never reach here still count exactly once per API call.
async fn finish_completion(
    ctx: &mut RequestContext,
    text: String,
    tool_calls: Vec<ToolCall>,
    thinking: Vec<ThinkingBlock>,
) -> Result<(String, Vec<ToolResult>)> {
    let mut tool_results = eval_tool_calls(ctx, tool_calls).await?;
    if let Some(first) = tool_results.first_mut() {
        first.thinking = thinking;
    }
    for res in &tool_results {
        if !loop_guard_exempt(ctx, &res.call.name) {
            ctx.tool_scope.tool_tracker.record_call(res.call.clone());
        }
    }
    Ok((text, tool_results))
}

pub fn noop_prepare_rerank<T>(_client: &T, _data: &RerankData) -> Result<RequestData> {
    bail!("The client doesn't support rerank api")
}

pub async fn noop_rerank(_builder: RequestBuilder, _model: &Model) -> Result<RerankResponse> {
    bail!("The client doesn't support rerank api")
}

#[derive(Debug)]
pub struct ApiStatusError {
    pub status: u16,
    pub message: String,
    /// The response's `Retry-After`, when it sent a parseable one.
    pub retry_after: Option<Duration>,
}

impl std::fmt::Display for ApiStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApiStatusError {}

/// `Retry-After` as delta-seconds or an HTTP-date. A date already past
/// reads as zero.
pub(crate) fn retry_after_from(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let wait = at.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some(wait.to_std().unwrap_or(Duration::ZERO))
}

/// Attaches `retry_after` to the [`ApiStatusError`] at the root of `err`;
/// any other error comes back unchanged.
pub(crate) fn with_retry_after(
    mut err: anyhow::Error,
    retry_after: Option<Duration>,
) -> anyhow::Error {
    if let Some(api) = err.downcast_mut::<ApiStatusError>() {
        api.retry_after = retry_after;
    }
    err
}

/// The model's provider refused the request. Claude reports this
/// as `stop_reason: refusal`; Bedrock Converse as `stopReason:
/// content_filtered`, which carries no category; Gemini as a
/// `promptFeedback.blockReason` or a `finishReason: SAFETY`.
#[derive(Debug, Clone, Default)]
pub struct ProviderRefusal {
    pub category: Option<String>,
    pub explanation: Option<String>,
}

impl ProviderRefusal {
    pub fn from_stop_details(details: &Value) -> Self {
        Self {
            category: details["category"].as_str().map(str::to_string),
            explanation: details["explanation"].as_str().map(str::to_string),
        }
    }
}

impl std::fmt::Display for ProviderRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the model declined to answer (provider refusal: {})",
            refusal_category_label(self.category.as_deref())
        )
    }
}

impl std::error::Error for ProviderRefusal {}

/// The shared tail of the non-streaming extractors: a reply with neither text nor tool
/// calls is the provider's refusal when it carries one, else invalid `data`.
pub fn finish_extract(
    data: &Value,
    output: ChatCompletionsOutput,
) -> Result<ChatCompletionsOutput> {
    if output.text.is_empty() && output.tool_calls.is_empty() {
        if let Some(refusal) = output.refusal {
            return Err(refusal.into());
        }
        bail!("Invalid response data: {data}");
    }
    Ok(output)
}

/// An agent node's attempt outlived the node's `timeout`. A retry would
/// get the same budget for the same work, so it is not worth repeating.
#[derive(Debug, Clone)]
pub struct NodeWallClockTimeout {
    pub name: String,
    pub secs: u64,
}

impl std::fmt::Display for NodeWallClockTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Agent '{}' timed out after {}s", self.name, self.secs)
    }
}

impl std::error::Error for NodeWallClockTimeout {}

pub fn refusal_category_label(category: Option<&str>) -> &str {
    category.unwrap_or("no category given")
}

/// One plain sentence for an HTTP status, so a caller can report a provider
/// failure without echoing the response body.
pub fn api_status_sentence(status: u16) -> &'static str {
    match status {
        503 | 529 => "the model is overloaded",
        429 => "the provider is rate limiting requests",
        401 => "the provider rejected the credentials",
        403 => "the provider refused access to this model",
        500..=599 => "the provider had an error",
        400..=499 => "the provider rejected the request",
        _ => "the provider returned an unexpected status",
    }
}

/// True when the error chain bottoms out in an [`ApiStatusError`] with
/// status 401 EXACTLY. 403 (entitlement) and 429 (rate limit) are never
/// auth failures, and message text is never inspected.
fn is_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiStatusError>()
        .is_some_and(|api_err| api_err.status == 401)
}

/// Decides whether a 401 from `client_name` warrants a single retry after a
/// forced token refresh: the error must be a 401 [`ApiStatusError`], and the
/// client must have a cached access token to distrust (API-key clients have
/// none and never retry). Distrusting marks the exact rejected token so the
/// retry's prepare step force-refreshes it. There is deliberately no backoff:
/// the blast radius is bounded at one extra request per user-visible call.
///
/// Note: vertexai shares the ACCESS_TOKENS cache, so a 401 there also
/// triggers distrust+retry — deliberate.
fn should_retry_auth(err: &anyhow::Error, client_name: &str) -> bool {
    if !is_auth_error(err) {
        return false;
    }
    let Ok(token) = get_access_token(client_name) else {
        return false;
    };
    distrust_access_token(client_name, &token)
}

/// [`catch_error`] that also carries the response's `Retry-After` on the
/// resulting [`ApiStatusError`]. Take `headers` before reading the body.
pub(crate) fn catch_error_with_headers(
    data: &Value,
    status: u16,
    headers: &reqwest::header::HeaderMap,
) -> Result<()> {
    catch_error(data, status).map_err(|e| with_retry_after(e, retry_after_from(headers)))
}

pub fn catch_error(data: &Value, status: u16) -> Result<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    debug!("Invalid response, status: {status}, data: {data}");
    let api_error = |message: String| {
        anyhow::Error::new(ApiStatusError {
            status,
            message,
            retry_after: None,
        })
    };
    if let Some(error) = data["error"].as_object() {
        if let (Some(typ), Some(message)) = (
            json_str_from_map(error, "type"),
            json_str_from_map(error, "message"),
        ) {
            return Err(api_error(format!("{message} (type: {typ})")));
        } else if let (Some(typ), Some(message)) = (
            json_str_from_map(error, "code"),
            json_str_from_map(error, "message"),
        ) {
            return Err(api_error(format!("{message} (code: {typ})")));
        } else if let (Some(message), Some(status)) = (
            json_str_from_map(error, "message"),
            json_str_from_map(error, "status"),
        ) {
            return Err(api_error(format!("{message} (status: {status})")));
        }
    } else if let Some(error) = data["errors"][0].as_object() {
        if let (Some(code), Some(message)) = (
            error.get("code").and_then(|v| v.as_u64()),
            json_str_from_map(error, "message"),
        ) {
            return Err(api_error(format!("{message} (status: {code})")));
        }
    } else if let Some(error) = data[0]["error"].as_object() {
        if let (Some(status), Some(message)) = (
            json_str_from_map(error, "status"),
            json_str_from_map(error, "message"),
        ) {
            return Err(api_error(format!("{message} (status: {status})")));
        }
    } else if let (Some(detail), Some(status)) = (data["detail"].as_str(), data["status"].as_i64())
    {
        return Err(api_error(format!("{detail} (status: {status})")));
    } else if let Some(error) = data["error"].as_str() {
        return Err(api_error(error.to_string()));
    } else if let Some(message) = data["message"].as_str() {
        return Err(api_error(message.to_string()));
    }
    Err(api_error(format!(
        "Invalid response data: {data} (status: {status})"
    )))
}

#[cfg(test)]
mod catch_error_tests {
    use super::*;

    #[test]
    fn a_gemini_shaped_503_body_is_a_status_error_without_the_body() {
        let body = json!({"error": {
            "code": 503,
            "message": "The model is overloaded due to high demand. Please try again later.",
            "status": "UNAVAILABLE"
        }});

        let err = catch_error(&body, 503).unwrap_err();

        let api = err.downcast_ref::<ApiStatusError>().unwrap();
        assert_eq!(api.status, 503);
        assert!(!format!("{err:#}").contains('{'), "{err:#}");
        assert_eq!(
            format!("{err:#}"),
            "The model is overloaded due to high demand. Please try again later. (status: UNAVAILABLE)"
        );
        let line = format!("{} {}", api.status, api_status_sentence(api.status));
        assert_eq!(line, "503 the model is overloaded");
    }

    fn retry_after_headers(value: &str) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, value.parse().unwrap());
        headers
    }

    #[test]
    fn retry_after_reads_delta_seconds_and_http_dates() {
        assert_eq!(
            retry_after_from(&retry_after_headers("7")),
            Some(Duration::from_secs(7))
        );
        let in_a_minute = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc2822();
        let wait = retry_after_from(&retry_after_headers(&in_a_minute)).unwrap();
        assert!(
            (Duration::from_secs(55)..=Duration::from_secs(60)).contains(&wait),
            "{wait:?}"
        );
        assert_eq!(
            retry_after_from(&retry_after_headers("Wed, 21 Oct 2015 07:28:00 GMT")),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after_from(&retry_after_headers("soon")), None);
        assert_eq!(retry_after_from(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn with_retry_after_sets_it_on_a_status_error_only() {
        let err = with_retry_after(
            catch_error(&json!({"error": "slow down"}), 429).unwrap_err(),
            Some(Duration::from_secs(3)),
        );
        let api = err.downcast_ref::<ApiStatusError>().unwrap();
        assert_eq!(api.retry_after, Some(Duration::from_secs(3)));

        let plain = with_retry_after(anyhow::anyhow!("boom"), Some(Duration::from_secs(3)));
        assert_eq!(plain.to_string(), "boom");
    }

    #[test]
    fn credentials_and_access_get_their_own_sentences() {
        assert_eq!(
            api_status_sentence(401),
            "the provider rejected the credentials"
        );
        assert_eq!(
            api_status_sentence(403),
            "the provider refused access to this model"
        );
    }
}

pub fn json_str_from_map<'a>(
    map: &'a serde_json::Map<String, Value>,
    field_name: &str,
) -> Option<&'a str> {
    map.get(field_name).and_then(|v| v.as_str())
}

/// Picks the client's models and returns the default model id. The catalog
/// is looked up by `provider_key`, while ids are prefixed with `name`.
/// `api_key` is the real key for listing an OpenAI-compatible server's
/// models; the config only ever holds its vault placeholder.
pub async fn set_client_models_config(
    client_config: &mut Value,
    provider_key: &str,
    name: &str,
    api_key: Option<&str>,
    prompter: &dyn Prompter,
) -> Result<String> {
    set_client_models_config_with(
        client_config,
        provider_key,
        name,
        api_key,
        prompter,
        fetch_models,
    )
    .await
}

async fn set_client_models_config_with(
    client_config: &mut Value,
    provider_key: &str,
    name: &str,
    api_key: Option<&str>,
    prompter: &dyn Prompter,
    fetcher: impl AsyncFnOnce(&str, Option<&str>) -> Result<Vec<String>>,
) -> Result<String> {
    const MODELS_HELP: &str = "Separated by commas, e.g. llama3.3,qwen2.5";
    if let Some(provider) = ALL_PROVIDER_MODELS
        .iter()
        .find(|v| v.provider == provider_key)
    {
        let models: Vec<String> = provider
            .models
            .iter()
            .filter(|v| v.model_type == "chat")
            .map(|v| v.name.clone())
            .collect();
        let model_name = select_model(prompter, models)?;
        return Ok(format!("{name}:{model_name}"));
    }
    let mut model_names = vec![];
    // The fetch failure goes into the next question's help rather than to
    // stderr, so whichever prompter asks shows the reason beside it.
    let mut models_help = MODELS_HELP.to_string();
    if let (Some(true), Some(api_base), api_key) = (
        client_config["type"]
            .as_str()
            .map(|v| v == OpenAICompatibleClient::NAME),
        client_config["api_base"].as_str(),
        api_key.map(str::to_string).or_else(|| {
            // At runtime `config_get_fn` reads `{NAME}_API_KEY` with '-' kept.
            let runtime_name = format!("{name}_API_KEY").to_ascii_uppercase();
            [api_key_name(name), runtime_name]
                .into_iter()
                .find_map(|var| std::env::var(var).ok())
        }),
    ) {
        match abortable_run_with_spinner(
            fetcher(api_base, api_key.as_deref()),
            "Fetching models",
            create_abort_signal(),
            UserInterrupt::Owned,
        )
        .await
        {
            Ok(fetched_models) => {
                model_names =
                    prompt::checkbox(prompter, "LLMs to include (required):", fetched_models)?;
            }
            Err(err) => {
                models_help = format!("Fetch models failed: {err}. {MODELS_HELP}");
            }
        }
    }
    if model_names.is_empty() {
        model_names = prompt_input_string(prompter, "LLMs to add", true, Some(&models_help))?
            .split(',')
            .filter_map(|v| {
                let v = v.trim();
                if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                }
            })
            .collect::<Vec<_>>();
    }
    if model_names.is_empty() {
        bail!("No models");
    }
    let models: Vec<Value> = model_names
        .iter()
        .map(|v| {
            let l = v.to_lowercase();
            if l.contains("rank") {
                json!({
                    "name": v,
                    "type": "reranker",
                })
            } else if let Ok(true) = EMBEDDING_MODEL_RE.is_match(&l) {
                json!({
                    "name": v,
                    "type": "embedding",
                    "default_chunk_size": 1000,
                    "max_batch_size": 100
                })
            } else if v.contains("vision") {
                json!({
                    "name": v,
                    "supports_vision": true
                })
            } else {
                json!({
                    "name": v,
                })
            }
        })
        .collect();
    client_config["models"] = models.into();
    let model_name = select_model(prompter, model_names)?;
    Ok(format!("{name}:{model_name}"))
}

fn select_model(prompter: &dyn Prompter, model_names: Vec<String>) -> Result<String> {
    if model_names.is_empty() {
        bail!("No models");
    }
    let model = if model_names.len() == 1 {
        model_names[0].clone()
    } else {
        prompt::select_closed(prompter, "Default Model (required):", model_names)?
    };
    Ok(model)
}

fn prompt_input_string(
    prompter: &dyn Prompter,
    desc: &str,
    required: bool,
    help_message: Option<&str>,
) -> Result<String> {
    if required {
        prompt::required_input(prompter, &format!("{desc} (required):"), None, help_message)
    } else {
        prompt::input(prompter, &format!("{desc} (optional):"), None, help_message)
    }
}

#[cfg(test)]
pub(crate) mod test_fakes {
    use super::*;
    use futures_util::future::BoxFuture;

    /// A provider that answers every request with one fixed text and no
    /// tool calls, so a turn loop driven by it ends after a single round:
    /// the plain path returns the text whole, the streaming path emits it
    /// as a single delta.
    pub(crate) struct FixedReplyClient {
        config: AppConfig,
        model: Model,
        text: String,
    }

    impl FixedReplyClient {
        pub(crate) fn new(text: &str) -> Self {
            Self {
                config: AppConfig::default(),
                model: Model::default(),
                text: text.to_string(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Client for FixedReplyClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            None
        }

        fn name(&self) -> &str {
            "fixed-reply"
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            _data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            Ok(ChatCompletionsOutput {
                text: self.text.clone(),
                tool_calls: vec![],
                thinking: vec![],
                display_thinking: vec![],
                usage: None,
                refusal: None,
            })
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            handler: &mut SseHandler,
            _data: ChatCompletionsData,
        ) -> Result<()> {
            handler.text(&self.text)
        }
    }

    /// A provider that answers each request with the next scripted reply,
    /// then with plain text, and keeps every request as the OpenAI Chat
    /// client would put it on the wire.
    pub(crate) struct RecordingChatClient {
        config: AppConfig,
        model: Model,
        replies: parking_lot::Mutex<std::collections::VecDeque<ChatCompletionsOutput>>,
        bodies: parking_lot::Mutex<Vec<Value>>,
    }

    impl RecordingChatClient {
        pub(crate) fn new(model: Model, replies: Vec<ChatCompletionsOutput>) -> Self {
            Self {
                config: AppConfig::default(),
                model,
                replies: parking_lot::Mutex::new(replies.into()),
                bodies: parking_lot::Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn bodies(&self) -> Vec<Value> {
            self.bodies.lock().clone()
        }
    }

    #[async_trait::async_trait]
    impl Client for RecordingChatClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            None
        }

        fn name(&self) -> &str {
            "recording-chat"
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            let body = super::super::openai::openai_build_chat_completions_body(data, &self.model);
            self.bodies.lock().push(body);
            Ok(self
                .replies
                .lock()
                .pop_front()
                .unwrap_or_else(|| ChatCompletionsOutput::new("done")))
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            _handler: &mut SseHandler,
            _data: ChatCompletionsData,
        ) -> Result<()> {
            bail!("the recording client does not stream")
        }
    }

    pub(crate) type ProviderStreamFn =
        for<'a> fn(RequestBuilder, &'a mut SseHandler) -> BoxFuture<'a, Result<()>>;

    /// A provider whose streaming path runs one real provider's stream parser on
    /// the response to `request`, typically a mock server's canned body. It
    /// serves one streaming call.
    pub(crate) struct ProviderStreamClient {
        config: AppConfig,
        model: Model,
        request: Mutex<Option<RequestBuilder>>,
        stream: ProviderStreamFn,
    }

    impl ProviderStreamClient {
        pub(crate) fn new(request: RequestBuilder, stream: ProviderStreamFn) -> Self {
            Self {
                config: AppConfig::default(),
                model: Model::default(),
                request: Mutex::new(Some(request)),
                stream,
            }
        }
    }

    #[async_trait::async_trait]
    impl Client for ProviderStreamClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            None
        }

        fn name(&self) -> &str {
            "provider-stream"
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            _data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            bail!("the provider stream client only streams")
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            handler: &mut SseHandler,
            _data: ChatCompletionsData,
        ) -> Result<()> {
            let request = self
                .request
                .lock()
                .take()
                .context("the provider stream client serves one call")?;
            (self.stream)(request, handler).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::access_token::{is_rejected, set_access_token};
    use crate::config::{Agent, AgentConfig, AppState, WorkingMode};
    use crate::config::{RunStats, RunStatsSnapshot};
    use crate::events::RecordingSink;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::testing::TempLocalVault;
    use anyhow::Error;
    use serial_test::serial;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::time::Instant;

    fn catch_error_message(data: &Value, status: u16) -> String {
        catch_error(data, status).unwrap_err().to_string()
    }

    #[test]
    fn test_token_usage_is_empty_treats_some_zero_as_non_empty() {
        assert!(TokenUsage::default().is_empty());
        let usage = TokenUsage {
            input_tokens: Some(0),
            ..Default::default()
        };
        assert!(!usage.is_empty());
    }

    #[test]
    fn test_token_usage_accumulate_merges_per_field() {
        let mut total = TokenUsage::default();
        total.accumulate(&TokenUsage {
            input_tokens: Some(100),
            output_tokens: None,
            cache_creation_input_tokens: Some(50),
            cache_read_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        });
        total.accumulate(&TokenUsage {
            input_tokens: Some(20),
            output_tokens: Some(7),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(90),
            cache_creation_1h_input_tokens: None,
        });
        assert_eq!(total.input_tokens, Some(120));
        assert_eq!(total.output_tokens, Some(7));
        assert_eq!(total.cache_creation_input_tokens, Some(50));
        assert_eq!(total.cache_read_input_tokens, Some(90));
    }

    #[test]
    fn test_token_usage_accumulate_saturates() {
        let mut total = TokenUsage {
            input_tokens: Some(u64::MAX),
            ..Default::default()
        };
        total.accumulate(&TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        });
        assert_eq!(total.input_tokens, Some(u64::MAX));
    }

    #[test]
    fn test_run_usage_sums_tokens_and_priced_cost_and_counts_unpriced_calls() {
        let run = RunUsage::default();
        assert_eq!(run.snapshot(), RunUsageSnapshot::default());
        assert_eq!(run.snapshot().total_tokens(), 0);

        run.record(
            &TokenUsage {
                input_tokens: Some(100),
                output_tokens: Some(10),
                cache_creation_input_tokens: Some(20),
                cache_read_input_tokens: None,
                cache_creation_1h_input_tokens: None,
            },
            Some(0.5),
        );
        run.record(
            &TokenUsage {
                input_tokens: Some(1),
                output_tokens: Some(2),
                cache_creation_input_tokens: None,
                cache_read_input_tokens: Some(30),
                cache_creation_1h_input_tokens: None,
            },
            None,
        );
        run.record(&TokenUsage::default(), Some(0.25));

        let snapshot = run.snapshot();
        assert_eq!(snapshot.tokens.input_tokens, Some(101));
        assert_eq!(snapshot.tokens.output_tokens, Some(12));
        assert_eq!(snapshot.tokens.cache_creation_input_tokens, Some(20));
        assert_eq!(snapshot.tokens.cache_read_input_tokens, Some(30));
        assert_eq!(snapshot.cost_usd, Some(0.75));
        assert_eq!(snapshot.calls, 3);
        assert_eq!(snapshot.unpriced_calls, 1);
        assert_eq!(snapshot.total_tokens(), 163);
    }

    #[test]
    fn test_run_usage_cost_stays_none_while_every_call_is_unpriced() {
        let run = RunUsage::default();
        run.record(
            &TokenUsage {
                input_tokens: Some(u64::MAX),
                output_tokens: Some(1),
                ..Default::default()
            },
            None,
        );
        let snapshot = run.snapshot();
        assert_eq!(snapshot.cost_usd, None);
        assert_eq!((snapshot.calls, snapshot.unpriced_calls), (1, 1));
        assert_eq!(snapshot.total_tokens(), u64::MAX);
    }

    #[test]
    fn test_run_usage_total_saturates_across_two_full_prompt_buckets() {
        let run = RunUsage::default();
        run.record(
            &TokenUsage {
                input_tokens: Some(u64::MAX),
                cache_read_input_tokens: Some(u64::MAX),
                ..Default::default()
            },
            None,
        );
        let snapshot = run.snapshot();
        assert_eq!(snapshot.tokens.total_prompt_tokens(), u64::MAX);
        assert_eq!(snapshot.total_tokens(), u64::MAX);
    }

    #[test]
    fn test_run_usage_record_refusal_sets_the_flag_without_counting_a_call() {
        let run = RunUsage::default();
        assert!(!run.snapshot().refused_after_output);
        run.record_refusal();
        let snapshot = run.snapshot();
        assert!(snapshot.refused_after_output);
        assert_eq!(snapshot.calls, 0);
    }

    fn priced_model(
        input_price: Option<f64>,
        output_price: Option<f64>,
        cache_read_price: Option<f64>,
        cache_write_price: Option<f64>,
    ) -> Model {
        let mut data = ModelData::new("test");
        data.input_price = input_price;
        data.output_price = output_price;
        data.cache_read_price = cache_read_price;
        data.cache_write_price = cache_write_price;
        Model::from_config("provider", &[data]).remove(0)
    }

    #[test]
    fn test_token_usage_cost_usd_sums_all_four_components() {
        let usage = TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(500_000),
            cache_creation_input_tokens: Some(200_000),
            cache_read_input_tokens: Some(2_000_000),
            cache_creation_1h_input_tokens: None,
        };
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        // 3.0 + 7.5 + 0.6 + 0.75
        let cost = usage.cost_usd(&model).unwrap();
        assert!((cost - 11.85).abs() < 1e-9);
    }

    #[test]
    fn test_token_usage_cost_usd_is_none_when_a_billed_component_lacks_a_price() {
        let usage = TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(50),
            cache_creation_1h_input_tokens: None,
        };
        let model = priced_model(Some(3.0), Some(15.0), None, Some(3.75));
        assert_eq!(usage.cost_usd(&model), None);
    }

    #[test]
    fn test_token_usage_cost_usd_ignores_missing_prices_for_unbilled_components() {
        let usage = TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cache_creation_input_tokens: Some(0),
            cache_read_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        };
        let model = priced_model(Some(3.0), Some(15.0), None, None);
        let cost = usage.cost_usd(&model).unwrap();
        assert!((cost - 18.0).abs() < 1e-9);
    }

    #[test]
    fn test_token_usage_cost_usd_is_none_for_empty_or_all_zero_usage() {
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        assert_eq!(TokenUsage::default().cost_usd(&model), None);
        let zero = TokenUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
            cache_read_input_tokens: Some(0),
            cache_creation_1h_input_tokens: None,
        };
        assert_eq!(zero.cost_usd(&model), None);
    }

    #[test]
    fn test_catch_error_display_json_with_type() {
        let data = json!({"error": {"type": "invalid_request_error", "message": "Bad request"}});
        assert_eq!(
            catch_error_message(&data, 400),
            "Bad request (type: invalid_request_error)"
        );
    }

    #[test]
    fn test_catch_error_display_json_with_code() {
        let data = json!({"error": {"code": "rate_limited", "message": "Too many requests"}});
        assert_eq!(
            catch_error_message(&data, 429),
            "Too many requests (code: rate_limited)"
        );
    }

    #[test]
    fn test_catch_error_display_errors_array() {
        let data = json!({"errors": [{"code": 7000, "message": "No route"}]});
        assert_eq!(catch_error_message(&data, 404), "No route (status: 7000)");
    }

    #[test]
    fn test_catch_error_display_array_error_status() {
        let data = json!([{"error": {"status": "PERMISSION_DENIED", "message": "Denied"}}]);
        assert_eq!(
            catch_error_message(&data, 403),
            "Denied (status: PERMISSION_DENIED)"
        );
    }

    #[test]
    fn test_catch_error_display_detail_status() {
        let data = json!({"detail": "Not found", "status": 404});
        assert_eq!(catch_error_message(&data, 404), "Not found (status: 404)");
    }

    #[test]
    fn test_catch_error_display_error_string() {
        let data = json!({"error": "Something went wrong"});
        assert_eq!(catch_error_message(&data, 500), "Something went wrong");
    }

    #[test]
    fn test_catch_error_display_message_string() {
        let data = json!({"message": "Unauthorized"});
        assert_eq!(catch_error_message(&data, 401), "Unauthorized");
    }

    #[test]
    fn test_catch_error_display_fallback() {
        let data = json!({"unexpected": true});
        assert_eq!(
            catch_error_message(&data, 500),
            format!("Invalid response data: {data} (status: 500)")
        );
    }

    #[test]
    fn test_catch_error_ok_on_success_status() {
        let data = json!({"error": {"type": "x", "message": "y"}});
        assert!(catch_error(&data, 200).is_ok());
        assert!(catch_error(&data, 299).is_ok());
    }

    #[test]
    fn test_catch_error_downcast_through_context_chain() {
        let data = json!({"error": {"type": "authentication_error", "message": "Invalid key"}});
        let err = catch_error(&data, 401)
            .context("Failed to call chat-completions api")
            .unwrap_err();
        let api_err = err
            .downcast_ref::<ApiStatusError>()
            .expect("should downcast through context chain");
        assert_eq!(api_err.status, 401);
        assert_eq!(api_err.message, "Invalid key (type: authentication_error)");
    }

    #[test]
    fn test_catch_error_preserves_status() {
        let data = json!({"message": "Unauthorized"});
        let err = catch_error(&data, 401).unwrap_err();
        assert_eq!(err.downcast_ref::<ApiStatusError>().unwrap().status, 401);

        let data = json!({"detail": "Rate limited", "status": 429});
        let err = catch_error(&data, 429).unwrap_err();
        assert_eq!(err.downcast_ref::<ApiStatusError>().unwrap().status, 429);

        // The struct carries the outer HTTP status even when the body embeds another code
        let data = json!({"errors": [{"code": 7000, "message": "No route"}]});
        let err = catch_error(&data, 429).unwrap_err();
        assert_eq!(err.downcast_ref::<ApiStatusError>().unwrap().status, 429);
    }

    /// Wrapped in `.context(...)` so every test below proves the downcast
    /// works through an anyhow context chain, as in the trait methods.
    fn api_status_error(status: u16) -> Error {
        Error::new(ApiStatusError {
            status,
            message: format!("error (status: {status})"),
            retry_after: None,
        })
        .context("Failed to call chat-completions api")
    }

    fn cache_token(client: &str, token: &str) {
        set_access_token(
            client,
            token.into(),
            chrono::Utc::now().timestamp() + 3600,
            None,
        );
    }

    #[test]
    fn test_should_retry_auth_401_with_cached_token() {
        let client = "should-retry-auth-401";
        cache_token(client, "at-1");

        assert!(should_retry_auth(&api_status_error(401), client));
        assert!(is_rejected(client, "at-1"), "rejected marker not set");
    }

    #[test]
    fn test_should_retry_auth_non_401_statuses() {
        let client = "should-retry-auth-non-401";
        cache_token(client, "at-1");

        for status in [403, 429, 500] {
            assert!(
                !should_retry_auth(&api_status_error(status), client),
                "retried on {status}"
            );
        }
        assert_eq!(get_access_token(client).unwrap(), "at-1");
        assert!(!is_rejected(client, "at-1"), "marker set without a 401");
    }

    #[test]
    fn test_should_retry_auth_non_api_status_error() {
        let client = "should-retry-auth-non-api";
        cache_token(client, "at-1");

        let err = anyhow::anyhow!("connection reset").context("Failed to call embeddings api");
        assert!(!should_retry_auth(&err, client));
        assert_eq!(get_access_token(client).unwrap(), "at-1");
        assert!(!is_rejected(client, "at-1"));
    }

    #[test]
    fn test_should_retry_auth_401_without_cached_token() {
        let client = "should-retry-auth-no-token";

        assert!(!should_retry_auth(&api_status_error(401), client));
        assert!(!is_rejected(client, "at-1"));
    }

    /// Fake provider whose streaming path emits `PACED_DELTAS` text chunks
    /// 60s apart, then one thinking block and one tool call, and whose
    /// non-streaming path returns that same reply in one piece when
    /// `nonstream_replies` is set (and bails otherwise). While `reject_once`
    /// is set, the next request on either path fails with a 401 instead.
    /// Exercises the real trait defaults (build_client, completion_data,
    /// abort `select!`) with no network. It has no dialect, so every request
    /// asserts the spec was dropped.
    struct PacedStreamClient {
        config: AppConfig,
        model: Model,
        stall_forever: bool,
        nonstream_replies: bool,
        reject_once: AtomicBool,
        streaming_calls: AtomicUsize,
        usage: Option<TokenUsage>,
    }

    const PACED_DELTAS: usize = 10;
    const PACED_GAP: Duration = Duration::from_secs(60);

    fn paced_text() -> String {
        (0..PACED_DELTAS).map(|i| format!("chunk{i} ")).collect()
    }

    fn paced_tool_call() -> ToolCall {
        ToolCall::new(
            "lookup".to_string(),
            json!({"q": 1}),
            Some("call-1".to_string()),
        )
    }

    fn paced_thinking() -> ThinkingBlock {
        ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        }
    }

    fn paced_auth_error() -> Error {
        Error::new(ApiStatusError {
            status: 401,
            message: "error (status: 401)".to_string(),
            retry_after: None,
        })
    }

    #[async_trait::async_trait]
    impl Client for PacedStreamClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            None
        }

        fn name(&self) -> &str {
            "paced-stream"
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            assert!(!data.stream, "non-streaming path must not request a stream");
            assert!(
                data.structured_output.is_none(),
                "spec reached a dialect-less client"
            );
            if self.reject_once.swap(false, Ordering::SeqCst) {
                return Err(paced_auth_error());
            }
            if !self.nonstream_replies {
                bail!("the quiet transport must not take the non-streaming path");
            }
            if self.stall_forever {
                std::future::pending::<()>().await;
            }
            Ok(ChatCompletionsOutput {
                text: paced_text(),
                tool_calls: vec![paced_tool_call()],
                thinking: vec![paced_thinking()],
                display_thinking: vec![],
                usage: self.usage.clone(),
                refusal: None,
            })
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            handler: &mut SseHandler,
            data: ChatCompletionsData,
        ) -> Result<()> {
            self.streaming_calls.fetch_add(1, Ordering::SeqCst);
            assert!(data.stream, "trait default must request a stream");
            assert!(
                data.structured_output.is_none(),
                "spec reached a dialect-less client"
            );
            if self.reject_once.swap(false, Ordering::SeqCst) {
                return Err(paced_auth_error());
            }
            for i in 0..PACED_DELTAS {
                tokio::time::sleep(PACED_GAP).await;
                handler.text(&format!("chunk{i} "))?;
            }
            if self.stall_forever {
                std::future::pending::<()>().await;
            }
            if let Some(usage) = &self.usage {
                handler.usage(usage.clone());
            }
            handler.thinking_block(paced_thinking());
            handler.tool_call(paced_tool_call())
        }
    }

    fn paced_client(stall_forever: bool) -> PacedStreamClient {
        PacedStreamClient {
            config: AppConfig::default(),
            model: Model::default(),
            stall_forever,
            nonstream_replies: false,
            reject_once: AtomicBool::new(false),
            streaming_calls: AtomicUsize::new(0),
            usage: None,
        }
    }

    fn no_stream_model() -> Model {
        let mut data = ModelData::new("");
        data.no_stream = true;
        Model::from_config("", &[data]).remove(0)
    }

    fn assert_paced_reply(text: &str, results: &[ToolResult]) {
        assert_eq!(text, paced_text());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].call.name, "lookup");
        assert_eq!(results[0].call.id.as_deref(), Some("call-1"));
        assert!(
            matches!(&results[0].thinking[..], [ThinkingBlock::Thinking { thinking, .. }] if thinking == "hmm")
        );
    }

    fn quiet_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    /// 600s of virtual generation completes and yields the same shape the
    /// non-streaming transport would: full text, tool results with the
    /// thinking stapled onto the first, and the tracker fed each call. The
    /// fake ignores the reqwest client, so reqwest's `read_timeout` is not in
    /// the loop here; the real-socket tests in graph/mod.rs pin that it
    /// fires on a stall (`sse_read_timeout_stall_is_transient`) and not on a
    /// slow but continuous stream (`sse_slow_but_continuous_stream_outlives_read_timeout`).
    #[tokio::test(start_paused = true)]
    async fn quiet_streaming_accumulates_across_a_long_generation() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let started = Instant::now();

        let (text, results) =
            call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap();

        assert!(started.elapsed() >= PACED_GAP * PACED_DELTAS as u32);
        assert_paced_reply(&text, &results);
        assert!(
            results[0].output["tool_call_error"].is_string(),
            "an undeclared tool evaluates to a tool_call_error, not a panic: {}",
            results[0].output
        );
    }

    /// An abort mid-stream cancels the provider call promptly and fails the
    /// call outright; the ten chunks already buffered are never returned.
    #[tokio::test(start_paused = true)]
    async fn quiet_streaming_abort_discards_partial_output() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });
        let started = Instant::now();

        let err = call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .expect_err("an aborted stream must not succeed");

        assert_eq!(err.to_string(), "Aborted.");
        assert!(started.elapsed() < PACED_GAP * (PACED_DELTAS as u32 + 1));
    }

    /// The quiet transport and the non-streaming transport hand the node the
    /// same `(text, tool_results)` for the same provider reply.
    #[tokio::test(start_paused = true)]
    async fn quiet_streaming_matches_the_non_streaming_reply() {
        let mut ctx = quiet_ctx();
        ctx.render_mode = RenderMode::Silent;
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;

        let (streamed_text, streamed) =
            call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap();
        let (plain_text, plain) = call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert_eq!(streamed_text, plain_text);
        assert_paced_reply(&streamed_text, &streamed);
        assert_paced_reply(&plain_text, &plain);
        assert_eq!(streamed[0].output, plain[0].output);
    }

    /// A model the catalog marks `no_stream` never sees a streaming request;
    /// the quiet transport takes the non-streaming path and returns the same
    /// shape.
    #[tokio::test]
    async fn quiet_transport_honours_no_stream_models() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.model = no_stream_model();
        client.nonstream_replies = true;

        let (text, results) =
            call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap();

        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 0);
        assert_paced_reply(&text, &results);
    }

    /// The `no_stream` fallback is raced against the abort like the
    /// streaming path: a hung non-streaming request is cancelled promptly.
    #[tokio::test(start_paused = true)]
    async fn quiet_transport_no_stream_fallback_honours_abort() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(true);
        client.model = no_stream_model();
        client.nonstream_replies = true;
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            trigger.set_ctrlc();
        });
        let started = Instant::now();

        let err = call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .expect_err("an aborted non-streaming fallback must not succeed");

        assert_eq!(err.to_string(), "Aborted.");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// The user-level `stream` toggle is a rendering preference; the quiet
    /// transport still streams with it off.
    #[tokio::test(start_paused = true)]
    async fn quiet_transport_ignores_the_user_stream_toggle() {
        let app = AppState {
            config: Arc::new(AppConfig {
                stream: false,
                ..AppConfig::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        assert!(!input.stream(), "fixture must have streaming disabled");
        let client = paced_client(false);

        let (text, results) =
            call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap();

        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 1);
        assert_paced_reply(&text, &results);
    }

    /// Output tokens of the paced reply by chars/4: ten 7-char chunks (18),
    /// the `hmm` thinking (1), and the `lookup` call (2) with `{"q":1}` (2).
    const PACED_OUTPUT_ESTIMATE: u64 = 23;

    #[tokio::test(start_paused = true)]
    async fn a_stream_without_reported_usage_records_an_estimate() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        let usage = ctx.last_token_usage.clone().unwrap();
        assert!(
            usage.input_tokens.is_some_and(|input| input > 0),
            "{usage:?}"
        );
        assert_eq!(usage.output_tokens, Some(PACED_OUTPUT_ESTIMATE));
        assert_eq!(ctx.last_prompt_token_usage, None);
        assert_eq!(ctx.run_usage.snapshot().calls, 1);
    }

    #[tokio::test]
    async fn a_non_streamed_reply_without_reported_usage_records_an_estimate() {
        let mut ctx = quiet_ctx();
        ctx.render_mode = RenderMode::Silent;
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let usage = ctx.last_token_usage.clone().unwrap();
        assert!(
            usage.input_tokens.is_some_and(|input| input > 0),
            "{usage:?}"
        );
        assert_eq!(usage.output_tokens, Some(PACED_OUTPUT_ESTIMATE));
        assert_eq!(ctx.last_prompt_token_usage, None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_abort_after_streamed_text_records_an_estimate_of_that_text() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .unwrap_err();

        let usage = ctx.last_token_usage.clone().unwrap();
        assert!(
            usage.input_tokens.is_some_and(|input| input > 0),
            "{usage:?}"
        );
        assert_eq!(usage.output_tokens, Some(18));
    }

    /// No content and no usage is no evidence the provider billed anything,
    /// so an abort during prefill charges nothing.
    #[tokio::test(start_paused = true)]
    async fn an_abort_before_any_content_records_no_usage() {
        let mut ctx = quiet_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP / 2).await;
            trigger.set_ctrlc();
        });

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .unwrap_err();

        assert_eq!(ctx.last_token_usage, None);
        assert_eq!(ctx.run_usage.snapshot().calls, 0);
    }

    #[test]
    fn a_stream_cut_short_replaces_a_provisional_output_count() {
        let provisional = TokenUsage {
            input_tokens: Some(50),
            output_tokens: Some(1),
            ..Default::default()
        };
        let no_prompt = || unreachable!("the prompt was reported");

        let (usage, estimate) =
            streamed_usage(Some(provisional.clone()), true, false, 18, no_prompt);
        assert_eq!(usage.as_ref().unwrap().input_tokens, Some(50));
        assert_eq!(usage.as_ref().unwrap().output_tokens, Some(18));
        assert!(estimate.output && !estimate.prompt);

        let (usage, estimate) =
            streamed_usage(Some(provisional.clone()), true, true, 18, no_prompt);
        assert_eq!(usage, Some(provisional));
        assert!(!estimate.any());

        assert_eq!(
            streamed_usage(None, false, false, 0, no_prompt),
            (None, UsageEstimate::default())
        );
    }

    /// Fake provider whose every request fails with an [`ApiStatusError`],
    /// wrapped in the same context chain the real trait defaults produce.
    struct FailingStatusClient {
        config: AppConfig,
        model: Model,
        status: u16,
    }

    impl FailingStatusClient {
        fn new(status: u16) -> Self {
            Self {
                config: AppConfig::default(),
                model: Model::default(),
                status,
            }
        }

        fn error(&self) -> Error {
            Error::new(ApiStatusError {
                status: self.status,
                message: format!("error (status: {})", self.status),
                retry_after: None,
            })
        }
    }

    #[async_trait::async_trait]
    impl Client for FailingStatusClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            None
        }

        fn name(&self) -> &str {
            "failing-status"
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            _data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            Err(self.error())
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            _handler: &mut SseHandler,
            _data: ChatCompletionsData,
        ) -> Result<()> {
            Err(self.error())
        }
    }

    fn run_stats_ctx() -> (RequestContext, Arc<RunStats>) {
        let mut ctx = quiet_ctx();
        ctx.render_mode = RenderMode::Silent;
        let stats = ctx.begin_run_stats();
        (ctx, stats)
    }

    /// A paced client reporting `{in: 10, out: 5}` on a model priced at
    /// $1/$2 per 1M tokens, so one succeeded call costs 0.00002.
    fn reporting_client() -> PacedStreamClient {
        let mut client = paced_client(false);
        client.model = priced_model(Some(1.0), Some(2.0), None, None);
        client.nonstream_replies = true;
        client.usage = Some(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        });
        client
    }

    fn assert_one_succeeded_call(snapshot: &RunStatsSnapshot) {
        assert_eq!(snapshot.model_calls, 1, "{snapshot:?}");
        assert_eq!(snapshot.input_tokens, Some(10), "{snapshot:?}");
        assert_eq!(snapshot.output_tokens, Some(5), "{snapshot:?}");
        let cost = snapshot.total_cost_usd.expect("the call was priced");
        assert!((cost - 0.00002).abs() < 1e-12, "{snapshot:?}");
    }

    fn assert_one_failed_call(snapshot: &RunStatsSnapshot) {
        assert_eq!(
            snapshot,
            &RunStatsSnapshot {
                model_calls: 1,
                total_cost_usd: Some(0.0),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn finish_completion_keeps_agent_exempt_tools_off_the_loop_tracker() {
        let mut ctx = quiet_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "long-poll-agent".into(),
            loop_guard_exempt_tools: vec!["long-poll-probe-x7x".into()],
            ..Default::default()
        }));
        let exempt = ToolCall::new(
            "long-poll-probe-x7x".into(),
            json!({"a": 1}),
            Some("id1".into()),
        );
        let other = ToolCall::new(
            "long-poll-probe-x7y".into(),
            json!({"a": 1}),
            Some("id2".into()),
        );
        for _ in 0..2 {
            for call in [&exempt, &other] {
                finish_completion(&mut ctx, String::new(), vec![call.clone()], vec![])
                    .await
                    .unwrap();
            }
        }

        assert!(ctx.tool_scope.tool_tracker.check_loop(&exempt).is_none());
        assert!(ctx.tool_scope.tool_tracker.check_loop(&other).is_some());
    }

    #[tokio::test]
    async fn plain_transport_records_one_succeeded_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = reporting_client();

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert_one_succeeded_call(&stats.snapshot());
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_transport_records_one_succeeded_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = reporting_client();

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 1);
        assert_one_succeeded_call(&stats.snapshot());
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_streaming_transport_records_one_succeeded_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = reporting_client();

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 1);
        assert_one_succeeded_call(&stats.snapshot());
    }

    #[tokio::test]
    async fn quiet_no_stream_transport_records_one_succeeded_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = reporting_client();
        let mut data = ModelData::new("test");
        data.no_stream = true;
        data.input_price = Some(1.0);
        data.output_price = Some(2.0);
        client.model = Model::from_config("provider", &[data]).remove(0);

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 0);
        assert_one_succeeded_call(&stats.snapshot());
    }

    #[tokio::test]
    async fn a_succeeded_call_without_usage_is_priced_from_its_estimate() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = reporting_client();
        client.usage = None;

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 1);
        let input = snapshot.input_tokens.expect("the prompt was estimated");
        assert!(input > 0, "{snapshot:?}");
        assert_eq!(snapshot.output_tokens, Some(PACED_OUTPUT_ESTIMATE));
        let expected = (input as f64 + 2.0 * PACED_OUTPUT_ESTIMATE as f64) / 1_000_000.0;
        let cost = snapshot.total_cost_usd.expect("the estimate was priced");
        assert!((cost - expected).abs() < 1e-12, "{snapshot:?}");
    }

    /// The model has no prices at all; a zero bucket costs 0 without consulting one.
    #[tokio::test]
    async fn a_succeeded_call_with_all_zero_usage_keeps_the_run_cost_known() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = reporting_client();
        client.model = Model::default();
        client.usage = Some(TokenUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..Default::default()
        });

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 1);
        assert_eq!(snapshot.input_tokens, Some(0));
        assert_eq!(snapshot.total_cost_usd, Some(0.0));
    }

    #[tokio::test]
    async fn a_succeeded_call_with_unpriced_nonzero_usage_makes_the_run_cost_unknown() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = reporting_client();
        client.model = priced_model(Some(1.0), None, None, None);

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.model_calls, 1);
        assert_eq!(snapshot.input_tokens, Some(10));
        assert_eq!(snapshot.total_cost_usd, None);
    }

    #[test]
    fn billed_cost_usd_is_zero_for_all_zero_or_empty_usage_whatever_the_price() {
        let unpriced = priced_model(None, None, None, None);
        let zero = TokenUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
            cache_read_input_tokens: Some(0),
            cache_creation_1h_input_tokens: Some(0),
        };
        assert_eq!(zero.billed_cost_usd(&unpriced), Some(0.0));
        assert_eq!(TokenUsage::default().billed_cost_usd(&unpriced), Some(0.0));
    }

    #[test]
    fn billed_cost_usd_is_zero_for_a_free_model() {
        let free = priced_model(Some(0.0), Some(0.0), Some(0.0), Some(0.0));
        let usage = TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..Default::default()
        };
        assert_eq!(usage.billed_cost_usd(&free), Some(0.0));
    }

    #[test]
    fn billed_cost_usd_is_unknown_when_a_nonzero_bucket_lacks_a_price() {
        let usage = TokenUsage {
            input_tokens: Some(100),
            cache_read_input_tokens: Some(50),
            ..Default::default()
        };
        let model = priced_model(Some(3.0), Some(15.0), None, Some(3.75));
        assert_eq!(usage.billed_cost_usd(&model), None);
    }

    #[test]
    fn billed_cost_usd_matches_cost_usd_for_a_priced_nonzero_call() {
        let usage = TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(500_000),
            cache_creation_input_tokens: Some(200_000),
            cache_read_input_tokens: Some(2_000_000),
            cache_creation_1h_input_tokens: Some(100_000),
        };
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        assert_eq!(usage.billed_cost_usd(&model), usage.cost_usd(&model));
    }

    fn cache_writes(total: u64, one_hour: Option<u64>) -> TokenUsage {
        TokenUsage {
            cache_creation_input_tokens: Some(total),
            cache_creation_1h_input_tokens: one_hour,
            ..Default::default()
        }
    }

    #[test]
    fn billed_cost_usd_prices_1h_cache_writes_at_twice_the_input_price() {
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        let cost = cache_writes(1_000_000, Some(1_000_000))
            .billed_cost_usd(&model)
            .unwrap();
        assert!((cost - 6.0).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_splits_mixed_cache_writes_by_ttl() {
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        // 750k at 3.75 plus 250k at 6.0
        let cost = cache_writes(1_000_000, Some(250_000))
            .billed_cost_usd(&model)
            .unwrap();
        assert!((cost - 4.3125).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_prices_all_cache_writes_at_5m_without_a_1h_part() {
        let model = priced_model(Some(3.0), Some(15.0), Some(0.3), Some(3.75));
        for one_hour in [None, Some(0)] {
            let cost = cache_writes(1_000_000, one_hour)
                .billed_cost_usd(&model)
                .unwrap();
            assert!((cost - 3.75).abs() < 1e-9, "{one_hour:?}: {cost}");
        }
    }

    #[test]
    fn billed_cost_usd_is_unknown_for_1h_cache_writes_without_an_input_price() {
        let model = priced_model(None, Some(15.0), Some(0.3), Some(3.75));
        assert_eq!(
            cache_writes(1_000_000, Some(1)).billed_cost_usd(&model),
            None
        );
        assert!(
            cache_writes(1_000_000, None)
                .billed_cost_usd(&model)
                .is_some()
        );
    }

    fn tiered_model(tiers: Vec<PriceTier>) -> Model {
        let mut data = ModelData::new("test");
        data.input_price = Some(3.0);
        data.output_price = Some(15.0);
        data.cache_read_price = Some(0.3);
        data.cache_write_price = Some(3.75);
        data.price_tiers = tiers;
        Model::from_config("provider", &[data]).remove(0)
    }

    fn long_context_tier(above_input_tokens: u64, input_price: f64) -> PriceTier {
        PriceTier {
            above_input_tokens,
            input_price: Some(input_price),
            output_price: Some(22.5),
            cache_read_price: Some(0.6),
            cache_write_price: Some(7.5),
        }
    }

    fn input_only(tokens: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(tokens),
            ..Default::default()
        }
    }

    #[test]
    fn billed_cost_usd_moves_to_a_tier_only_above_its_threshold() {
        let model = tiered_model(vec![long_context_tier(200_000, 6.0)]);
        let at = input_only(200_000).billed_cost_usd(&model).unwrap();
        assert!((at - 0.6).abs() < 1e-9, "{at}");
        let above = input_only(200_001).billed_cost_usd(&model).unwrap();
        assert!((above - 1.200006).abs() < 1e-9, "{above}");
    }

    #[test]
    fn billed_cost_usd_uses_the_highest_tier_exceeded() {
        let model = tiered_model(vec![
            long_context_tier(500_000, 9.0),
            long_context_tier(200_000, 6.0),
        ]);
        let cost = input_only(600_000).billed_cost_usd(&model).unwrap();
        assert!((cost - 5.4).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_counts_cache_reads_toward_the_tier_threshold() {
        let model = tiered_model(vec![long_context_tier(200_000, 6.0)]);
        let usage = TokenUsage {
            input_tokens: Some(100_000),
            cache_read_input_tokens: Some(100_001),
            ..Default::default()
        };
        // 100k at 6.0 plus 100_001 at 0.6
        let cost = usage.billed_cost_usd(&model).unwrap();
        assert!((cost - 0.6600006).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_prices_1h_cache_writes_at_twice_the_tier_input_price() {
        let model = tiered_model(vec![long_context_tier(200_000, 6.0)]);
        let cost = cache_writes(1_000_000, Some(1_000_000))
            .billed_cost_usd(&model)
            .unwrap();
        assert!((cost - 12.0).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_tier_without_a_price_inherits_the_base_price() {
        let model = tiered_model(vec![PriceTier {
            above_input_tokens: 200_000,
            input_price: Some(6.0),
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
        }]);
        let usage = TokenUsage {
            input_tokens: Some(300_000),
            output_tokens: Some(1_000_000),
            ..Default::default()
        };
        // 300k at the tier's 6.0 plus 1M output at the base 15.0
        let cost = usage.billed_cost_usd(&model).unwrap();
        assert!((cost - 16.8).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn billed_cost_usd_prices_every_bucket_at_the_tier_once_the_prompt_crosses_it() {
        let model = tiered_model(vec![long_context_tier(200_000, 6.0)]);
        let usage = TokenUsage {
            input_tokens: Some(100_000),
            output_tokens: Some(1_000_000),
            cache_read_input_tokens: Some(1_000_000),
            cache_creation_input_tokens: Some(2_000_000),
            cache_creation_1h_input_tokens: Some(1_000_000),
        };
        // Input 0.6, output 22.5, cache read 0.6, 5m write 7.5 and 1h write
        // 12.0 (twice the tier input price).
        let cost = usage.billed_cost_usd(&model).unwrap();
        assert!((cost - 43.2).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn embeddings_estimated_usage_sums_the_texts() {
        let data = EmbeddingsData::new(vec!["abcd".into(), "abcdefgh".into()], false);
        assert_eq!(data.estimated_usage(), input_only(3));
    }

    #[test]
    fn rerank_estimated_usage_counts_the_query_once_per_document() {
        let data = RerankData::new(
            "abcdefgh".into(),
            vec!["abcd".into(), "abcdefghijkl".into()],
            1,
        );
        // query 2 tokens x 2 documents, plus documents of 1 and 3
        assert_eq!(data.estimated_usage(), input_only(8));
    }

    #[test]
    fn token_usage_1h_cache_writes_accumulate_and_count_as_usage() {
        assert!(!cache_writes(0, Some(0)).is_empty());
        let mut total = cache_writes(100, Some(40));
        total.accumulate(&cache_writes(10, None));
        total.accumulate(&cache_writes(5, Some(5)));
        assert_eq!(total.cache_creation_input_tokens, Some(115));
        assert_eq!(total.cache_creation_1h_input_tokens, Some(45));
        assert_eq!(total.cache_creation_5m_input_tokens(), 70);
        assert_eq!(total.total_prompt_tokens(), 115);
    }

    #[test]
    fn token_usage_omits_an_absent_1h_part_when_serialized_and_reads_old_yaml() {
        let old: TokenUsage = serde_yaml::from_str("input_tokens: 3\n").unwrap();
        assert_eq!(old.cache_creation_1h_input_tokens, None);
        let yaml = serde_yaml::to_string(&cache_writes(10, None)).unwrap();
        assert!(!yaml.contains("cache_creation_1h_input_tokens"), "{yaml}");
        let yaml = serde_yaml::to_string(&cache_writes(10, Some(4))).unwrap();
        assert!(yaml.contains("cache_creation_1h_input_tokens: 4"), "{yaml}");
    }

    #[tokio::test]
    async fn plain_transport_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = FailingStatusClient::new(400);

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert_one_failed_call(&stats.snapshot());
    }

    #[tokio::test]
    async fn streaming_transport_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = FailingStatusClient::new(400);

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap_err();

        assert_one_failed_call(&stats.snapshot());
    }

    #[tokio::test]
    async fn quiet_streaming_transport_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = FailingStatusClient::new(400);

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap_err();

        assert_one_failed_call(&stats.snapshot());
    }

    #[tokio::test]
    async fn quiet_no_stream_transport_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = FailingStatusClient::new(400);
        client.model = no_stream_model();

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap_err();

        assert_one_failed_call(&stats.snapshot());
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_streaming_abort_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .unwrap_err();

        assert_one_failed_call(&stats.snapshot());
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_abort_records_one_failed_run_call() {
        let (mut ctx, stats) = run_stats_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });

        let err = call_chat_completions_streaming(&input, &client, &mut ctx, abort)
            .await
            .expect_err("an aborted stream must not succeed");

        assert_eq!(err.to_string(), "Aborted.");
        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 1);
        assert_one_failed_call(&stats.snapshot());
    }

    fn llm_hooks_map(marker: &str) -> hooks::HooksMap {
        [
            "llm.request.started",
            "llm.request.completed",
            "llm.request.failed",
        ]
        .into_iter()
        .map(|event| {
            (
                event.to_string(),
                vec![crate::hooks::HookDef {
                    name: marker.to_string(),
                    command: "true".to_string(),
                }],
            )
        })
        .collect()
    }

    fn llm_hooked_ctx(marker: &str) -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            hooks: llm_hooks_map(marker),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.render_mode = RenderMode::Silent;
        ctx
    }

    fn llm_captures(marker: &str) -> Vec<hooks::test_sink::Capture> {
        hooks::test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name == marker)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn plain_transport_fires_llm_request_started_and_completed() {
        let marker = "llm-hooks-plain-ok-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;
        let _guard = hooks::test_sink::install();

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::LlmRequestStarted);
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_LLM_PROVIDER")
                .map(String::as_str),
            Some("paced-stream")
        );
        assert!(captures[0].envs.contains_key("COYOTE_LLM_MODEL"));
        assert_eq!(captures[1].event, HookEvent::LlmRequestCompleted);
        assert!(captures[1].envs.contains_key("COYOTE_LLM_DURATION_MS"));
        assert!(!captures[1].envs.contains_key("COYOTE_LLM_ERROR_KIND"));
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn silent_streaming_transport_publishes_no_text_delta() {
        let mut ctx = bus_probe_ctx();
        ctx.render_mode = RenderMode::Silent;
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let sink = RecordingSink::install();

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        let deltas: Vec<String> = sink
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::TextDelta { text, .. } if text.starts_with("chunk") => Some(text),
                _ => None,
            })
            .collect();
        assert!(deltas.is_empty(), "{deltas:?}");
    }

    #[tokio::test]
    #[serial]
    async fn plain_transport_fires_llm_request_failed_with_api_error_kind() {
        let marker = "llm-hooks-plain-api-err-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = FailingStatusClient::new(429);
        let _guard = hooks::test_sink::install();

        let err = call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert!(
            err.downcast_ref::<ApiStatusError>().is_some(),
            "hooks must not change the error: {err:?}"
        );
        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::LlmRequestStarted);
        let failed = &captures[1];
        assert_eq!(failed.event, HookEvent::LlmRequestFailed);
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR_KIND").map(String::as_str),
            Some("api_error")
        );
        assert_eq!(
            failed.envs.get("COYOTE_LLM_STATUS").map(String::as_str),
            Some("429")
        );
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR").map(String::as_str),
            Some("Failed to call chat-completions api"),
            "the env must carry the immediate error only, not the context chain"
        );
        assert!(!failed.envs.contains_key("COYOTE_LLM_DURATION_MS"));
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn streaming_transport_fires_llm_request_started_and_completed() {
        let marker = "llm-hooks-stream-ok-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let _guard = hooks::test_sink::install();

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::LlmRequestStarted);
        assert_eq!(captures[1].event, HookEvent::LlmRequestCompleted);
        assert!(captures[1].envs.contains_key("COYOTE_LLM_DURATION_MS"));
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn streaming_transport_abort_fires_llm_request_failed_aborted() {
        let marker = "llm-hooks-stream-abort-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });
        let _guard = hooks::test_sink::install();

        let err = call_chat_completions_streaming(&input, &client, &mut ctx, abort)
            .await
            .expect_err("an aborted stream must not succeed");

        assert_eq!(err.to_string(), "Aborted.");
        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        let failed = &captures[1];
        assert_eq!(failed.event, HookEvent::LlmRequestFailed);
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR_KIND").map(String::as_str),
            Some("aborted")
        );
        assert!(!failed.envs.contains_key("COYOTE_LLM_STATUS"));
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn quiet_transport_fires_llm_request_started_and_completed() {
        let marker = "llm-hooks-quiet-ok-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let _guard = hooks::test_sink::install();

        call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::LlmRequestStarted);
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_LLM_PROVIDER")
                .map(String::as_str),
            Some("paced-stream")
        );
        assert_eq!(captures[1].event, HookEvent::LlmRequestCompleted);
        assert!(captures[1].envs.contains_key("COYOTE_LLM_DURATION_MS"));
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn quiet_transport_abort_fires_llm_request_failed_aborted() {
        let marker = "llm-hooks-quiet-abort-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(true);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PACED_GAP * PACED_DELTAS as u32 + Duration::from_secs(30)).await;
            trigger.set_ctrlc();
        });
        let _guard = hooks::test_sink::install();

        let err = call_chat_completions_streaming_quiet(&input, &client, &mut ctx, abort)
            .await
            .expect_err("an aborted stream must not succeed");

        assert_eq!(err.to_string(), "Aborted.");
        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        let failed = &captures[1];
        assert_eq!(failed.event, HookEvent::LlmRequestFailed);
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR_KIND").map(String::as_str),
            Some("aborted")
        );
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR").map(String::as_str),
            Some("Aborted.")
        );
    }

    #[tokio::test]
    #[serial]
    async fn quiet_transport_fires_llm_request_failed_with_api_error_kind() {
        let marker = "llm-hooks-quiet-api-err-x7x";
        let mut ctx = llm_hooked_ctx(marker);
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = FailingStatusClient::new(500);
        let _guard = hooks::test_sink::install();

        let err =
            call_chat_completions_streaming_quiet(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap_err();

        assert!(err.downcast_ref::<ApiStatusError>().is_some());
        let captures = llm_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        let failed = &captures[1];
        assert_eq!(failed.event, HookEvent::LlmRequestFailed);
        assert_eq!(
            failed.envs.get("COYOTE_LLM_ERROR_KIND").map(String::as_str),
            Some("api_error")
        );
        assert_eq!(
            failed.envs.get("COYOTE_LLM_STATUS").map(String::as_str),
            Some("500")
        );
    }

    fn bus_probe_ctx() -> RequestContext {
        let mut ctx = quiet_ctx();
        ctx.ui = Arc::new(crate::turn::SilentSink);
        ctx
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn streaming_transport_publishes_each_text_delta() {
        let mut ctx = bus_probe_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let sink = RecordingSink::install();

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        let deltas: Vec<String> = sink
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::TextDelta { text, .. } if text.starts_with("chunk") => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), PACED_DELTAS, "{deltas:?}");
        assert_eq!(deltas.concat(), paced_text());
    }

    /// The shared bus sees every test's thinking pairs, so each case stamps
    /// a unique agent id on its context and keeps only the pair carrying it.
    fn thinking_pair_for(sink: &RecordingSink, agent_id: &str) -> Vec<Event> {
        sink.drain()
            .into_iter()
            .filter(|event| match event {
                Event::ThinkingStarted { origin } | Event::ThinkingStopped { origin } => {
                    origin.agent_id.as_deref() == Some(agent_id)
                }
                _ => false,
            })
            .collect()
    }

    fn thinking_pair(agent_id: &str) -> Vec<Event> {
        let origin = Origin {
            agent_id: Some(agent_id.to_string()),
            depth: 0,
            node: None,
        };
        vec![
            Event::ThinkingStarted {
                origin: origin.clone(),
            },
            Event::ThinkingStopped { origin },
        ]
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn streaming_transport_stamps_the_turns_origin_on_the_thinking_pair() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-origin-streamed".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = paced_client(false);
        let sink = RecordingSink::install();

        call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(
            thinking_pair_for(&sink, "thinking-origin-streamed"),
            thinking_pair("thinking-origin-streamed")
        );
    }

    #[tokio::test]
    #[serial]
    async fn plain_transport_publishes_a_thinking_pair_for_a_reply_that_carried_thinking() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-origin-plain".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert_eq!(
            thinking_pair_for(&sink, "thinking-origin-plain"),
            thinking_pair("thinking-origin-plain")
        );
    }

    #[tokio::test]
    #[serial]
    async fn plain_transport_publishes_the_thinking_text_inside_the_pair() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-text-plain".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let origin = Origin {
            agent_id: Some("thinking-text-plain".to_string()),
            depth: 0,
            node: None,
        };
        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| match event {
                Event::ThinkingStarted { origin }
                | Event::ThinkingText { origin, .. }
                | Event::ThinkingStopped { origin } => {
                    origin.agent_id.as_deref() == Some("thinking-text-plain")
                }
                _ => false,
            })
            .collect();
        assert_eq!(
            recorded,
            vec![
                Event::ThinkingStarted {
                    origin: origin.clone()
                },
                Event::ThinkingText {
                    text: "hmm".to_string(),
                    origin: origin.clone()
                },
                Event::ThinkingStopped { origin },
            ]
        );
    }

    /// Reasoning with no block to replay is shown inside the pair and goes
    /// no further: the reply text and the results carry none of it.
    #[tokio::test]
    #[serial]
    async fn plain_transport_shows_display_only_thinking_and_keeps_it_out_of_the_reply() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-text-display".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = test_fakes::RecordingChatClient::new(
            Model::default(),
            vec![ChatCompletionsOutput {
                display_thinking: vec!["pondering p4d".to_string()],
                ..ChatCompletionsOutput::new("answer!")
            }],
        );
        let sink = RecordingSink::install();

        let (text, results) = call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert_eq!(text, "answer!");
        assert!(results.is_empty());
        let origin = Origin {
            agent_id: Some("thinking-text-display".to_string()),
            depth: 0,
            node: None,
        };
        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| match event {
                Event::ThinkingStarted { origin }
                | Event::ThinkingText { origin, .. }
                | Event::ThinkingStopped { origin } => {
                    origin.agent_id.as_deref() == Some("thinking-text-display")
                }
                _ => false,
            })
            .collect();
        assert_eq!(
            recorded,
            vec![
                Event::ThinkingStarted {
                    origin: origin.clone()
                },
                Event::ThinkingText {
                    text: "pondering p4d".to_string(),
                    origin: origin.clone()
                },
                Event::ThinkingStopped { origin },
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_silent_plain_transport_publishes_no_thinking_pair() {
        let mut ctx = bus_probe_ctx();
        ctx.render_mode = RenderMode::Silent;
        ctx.self_agent_id = Some("thinking-origin-silent".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            false,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert!(thinking_pair_for(&sink, "thinking-origin-silent").is_empty());
    }

    /// An OpenAI-compatible reply through the real extractor: its
    /// `reasoning_content` ends up as a `<think>` span in the text while
    /// the `thinking` blocks stay empty.
    fn openai_reasoning_reply() -> test_fakes::FixedReplyClient {
        let output = crate::client::openai::openai_extract_chat_completions(&json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "answer!",
                    "reasoning_content": "hmm",
                }
            }]
        }))
        .unwrap();
        assert!(output.thinking.is_empty());
        test_fakes::FixedReplyClient::new(&output.text)
    }

    /// The `<think>` span already draws the fold, so no thinking text is
    /// published beside it and the fold is not shown twice.
    #[tokio::test]
    #[serial]
    async fn plain_transport_publishes_one_thinking_pair_ahead_of_an_openai_think_span() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-origin-think-span".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = openai_reasoning_reply();
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            true,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(|event| match event {
                Event::ThinkingStarted { origin }
                | Event::ThinkingText { origin, .. }
                | Event::ThinkingStopped { origin } => {
                    origin.agent_id.as_deref() == Some("thinking-origin-think-span")
                }
                Event::AssistantText { text, .. } => text.contains("answer!"),
                _ => false,
            })
            .collect();
        let mut expected = thinking_pair("thinking-origin-think-span");
        expected.push(Event::AssistantText {
            text: "<think>\nhmm\n</think>\n\nanswer!".to_string(),
            markdown: true,
            origin: Origin::from(&ctx),
        });
        assert_eq!(recorded, expected);
    }

    #[tokio::test]
    #[serial]
    async fn plain_transport_publishes_no_thinking_pair_for_a_reply_without_thinking() {
        let mut ctx = bus_probe_ctx();
        ctx.self_agent_id = Some("thinking-origin-none".into());
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let client = test_fakes::FixedReplyClient::new("answer!");
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            true,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        assert!(thinking_pair_for(&sink, "thinking-origin-none").is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn plain_transport_publishes_the_printed_reply_as_assistant_text() {
        let mut ctx = bus_probe_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut client = paced_client(false);
        client.nonstream_replies = true;
        let sink = RecordingSink::install();

        call_chat_completions(
            &input,
            true,
            false,
            &client,
            &mut ctx,
            create_abort_signal(),
        )
        .await
        .unwrap();

        let recorded: Vec<Event> = sink
            .drain()
            .into_iter()
            .filter(
                |event| matches!(event, Event::AssistantText { text, .. } if text == &paced_text()),
            )
            .collect();
        assert_eq!(
            recorded,
            vec![Event::AssistantText {
                text: paced_text(),
                markdown: true,
                origin: Origin::from(&ctx),
            }]
        );
    }

    /// Minimal client for exercising `patch_request_data`: only the model
    /// and the client-level patch config matter.
    struct PatchProbeClient {
        config: AppConfig,
        model: Model,
        patch: Option<RequestPatch>,
    }

    #[async_trait::async_trait]
    impl Client for PatchProbeClient {
        fn app_config(&self) -> &AppConfig {
            &self.config
        }

        fn extra_config(&self) -> Option<&ExtraConfig> {
            None
        }

        fn patch_config(&self) -> Option<&RequestPatch> {
            self.patch.as_ref()
        }

        fn name(&self) -> &str {
            self.model.client_name()
        }

        fn model(&self) -> &Model {
            &self.model
        }

        async fn chat_completions_inner(
            &self,
            _client: &ReqwestClient,
            _data: ChatCompletionsData,
        ) -> Result<ChatCompletionsOutput> {
            bail!("the patch probe makes no requests")
        }

        async fn chat_completions_streaming_inner(
            &self,
            _client: &ReqwestClient,
            _handler: &mut SseHandler,
            _data: ChatCompletionsData,
        ) -> Result<()> {
            bail!("the patch probe makes no requests")
        }
    }

    fn patch_probe(
        client_name: &str,
        model_patch: Option<Value>,
        patch: Option<RequestPatch>,
    ) -> PatchProbeClient {
        let mut data = ModelData::new("gpt-test");
        data.patch = model_patch;
        PatchProbeClient {
            config: AppConfig::default(),
            model: Model::from_config(client_name, &[data]).remove(0),
            patch,
        }
    }

    fn client_patch(json: Value) -> RequestPatch {
        serde_json::from_value(json).unwrap()
    }

    fn wire_request(wire: WireApi) -> RequestData {
        RequestData::new("https://example.test/v1", json!({"model": "gpt-test"})).wire(wire)
    }

    #[test]
    fn request_patch_accepts_a_responses_section() {
        let patch = client_patch(json!({
            "responses": {".*": {"body": {"store": true}}},
            "chat_completions": {".*": {"body": {"temperature": 0.5}}},
        }));

        assert!(patch.responses.is_some());
        assert!(patch.chat_completions.is_some());
    }

    #[test]
    fn non_map_request_patch_responses_section_is_rejected() {
        let err = serde_json::from_value::<RequestPatch>(json!({"responses": "bogus"}))
            .unwrap_err()
            .to_string();

        assert!(err.contains("expected a map"), "unexpected error: {err}");
    }

    #[test]
    fn chat_client_patch_never_touches_the_responses_wire() {
        let client = patch_probe(
            "patchprobechatiso",
            None,
            Some(client_patch(json!({
                "chat_completions": {".*": {"body": {"temperature": 0.5}}}
            }))),
        );
        let mut request_data = wire_request(WireApi::Responses);
        let before = request_data.body.clone();

        client.patch_request_data(&mut request_data);

        assert_eq!(request_data.body, before);
    }

    #[test]
    fn responses_client_patch_never_touches_the_chat_wire() {
        let patch = Some(client_patch(json!({
            "responses": {".*": {"body": {"store": true}}}
        })));
        let client = patch_probe("patchproberespiso", None, patch);

        let mut chat_request = wire_request(WireApi::Chat);
        let before = chat_request.body.clone();
        client.patch_request_data(&mut chat_request);
        assert_eq!(chat_request.body, before);

        let mut responses_request = wire_request(WireApi::Responses);
        client.patch_request_data(&mut responses_request);
        assert_eq!(responses_request.body["store"], json!(true));
    }

    #[test]
    fn chat_shaped_model_patch_never_touches_the_responses_wire() {
        let client = patch_probe(
            "patchprobemodeliso",
            Some(json!({"body": {"reasoning_effort": "high"}})),
            None,
        );
        let mut request_data = wire_request(WireApi::Responses);
        let before = request_data.body.clone();

        client.patch_request_data(&mut request_data);

        assert_eq!(request_data.body, before);
    }

    #[test]
    fn model_patch_responses_subkey_is_selected_per_wire() {
        let model_patch = json!({
            "body": {"temperature": 0.2},
            "responses": {"body": {"store": true}},
        });
        let client = patch_probe("patchprobesubkey", Some(model_patch), None);

        let mut responses_request = wire_request(WireApi::Responses);
        client.patch_request_data(&mut responses_request);
        assert_eq!(responses_request.body["store"], json!(true));
        assert!(responses_request.body.get("temperature").is_none());

        let mut chat_request = wire_request(WireApi::Chat);
        client.patch_request_data(&mut chat_request);
        assert_eq!(chat_request.body["temperature"], json!(0.2));
        assert!(chat_request.body.get("store").is_none());
    }

    /// Pins the silent-ignore contract for a malformed `responses` sub-key:
    /// model patches are untyped JSON maps and the whole patch layer is
    /// deliberately lenient — `apply_patch` only reads object-shaped
    /// `url`/`body`/`headers` keys — so a non-object `responses` sub-key
    /// degrades to a no-op on the Responses wire (never a request-time
    /// error, never a partial merge) and stays inert on the Chat wire,
    /// where the patch's top-level keys still apply normally.
    #[test]
    fn malformed_model_patch_responses_subkey_is_silently_ignored() {
        for malformed in [json!("oops"), json!([{"body": {"store": true}}])] {
            let model_patch = json!({
                "body": {"temperature": 0.2},
                "responses": malformed,
            });
            let client = patch_probe("patchprobemalformed", Some(model_patch), None);

            let mut responses_request = wire_request(WireApi::Responses);
            let before_url = responses_request.url.clone();
            let before_body = responses_request.body.clone();
            let before_headers = responses_request.headers.clone();
            client.patch_request_data(&mut responses_request);
            assert_eq!(responses_request.url, before_url);
            assert_eq!(responses_request.body, before_body);
            assert_eq!(responses_request.headers, before_headers);

            let mut chat_request = wire_request(WireApi::Chat);
            client.patch_request_data(&mut chat_request);
            assert_eq!(chat_request.body["temperature"], json!(0.2));
            assert!(chat_request.body.get("store").is_none());
        }
    }

    #[test]
    fn env_patch_override_is_selected_per_wire() {
        // Unique client name so the env vars cannot race parallel tests.
        let client_name = "patchprobeenvwire";
        let responses_env = get_env_name(&format!("patch_{client_name}_responses"));
        let chat_env = get_env_name(&format!("patch_{client_name}_chat_completions"));
        unsafe {
            std::env::set_var(&responses_env, r#"{".*": {"body": {"store": true}}}"#);
            std::env::set_var(&chat_env, r#"{".*": {"body": {"temperature": 0.7}}}"#);
        }

        let client = patch_probe(client_name, None, None);
        let mut responses_request = wire_request(WireApi::Responses);
        client.patch_request_data(&mut responses_request);
        let mut chat_request = wire_request(WireApi::Chat);
        client.patch_request_data(&mut chat_request);

        unsafe {
            std::env::remove_var(&responses_env);
            std::env::remove_var(&chat_env);
        }

        assert_eq!(responses_request.body["store"], json!(true));
        assert!(responses_request.body.get("temperature").is_none());
        assert_eq!(chat_request.body["temperature"], json!(0.7));
        assert!(chat_request.body.get("store").is_none());
    }

    #[test]
    fn chat_wire_patching_is_unchanged_by_wire_awareness() {
        let client = patch_probe(
            "patchproberegress",
            Some(json!({"body": {"max_tokens": null}, "headers": {"x-model": "m"}})),
            Some(client_patch(json!({
                "chat_completions": {".*": {
                    "url": "https://patched.example/v1/chat/completions",
                    "body": {"temperature": 0.9},
                }}
            }))),
        );
        let mut request_data = RequestData::new(
            "https://example.test/v1/chat/completions",
            json!({"model": "gpt-test", "max_tokens": 100}),
        );
        request_data.bearer_auth("sk-test");

        client.patch_request_data(&mut request_data);

        assert_eq!(
            request_data.url,
            "https://patched.example/v1/chat/completions"
        );
        assert_eq!(
            request_data.body,
            json!({"model": "gpt-test", "temperature": 0.9})
        );
        assert_eq!(
            request_data.headers.get("x-model").map(String::as_str),
            Some("m")
        );
        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer sk-test")
        );
    }

    const NATIVE_FORMAT_POINTERS: [&str; 5] = [
        "/response_format",
        "/text/format",
        "/output_config/format",
        "/generationConfig/responseJsonSchema",
        "/outputConfig/textFormat",
    ];

    fn structured_model(client_name: &str, name: &str) -> Model {
        let mut data = ModelData::new(name);
        data.supports_structured_output = true;
        Model::from_config(client_name, &[data]).remove(0)
    }

    fn structured_input() -> Input {
        let mut role = crate::config::Role::default();
        role.set_structured_output(structured_output_data().structured_output);
        Input::from_str(&quiet_ctx(), "hello", Some(role)).unwrap()
    }

    /// Each path's first request is rejected with a 401, so the paced
    /// client's no-spec assertion checks both the first attempt and the
    /// auth retry of the non-streaming and the streaming path.
    #[tokio::test(start_paused = true)]
    async fn a_dialect_less_client_gets_no_spec_on_the_first_attempt_or_the_auth_retry() {
        let mut ctx = quiet_ctx();
        let input = structured_input();
        let mut client = paced_client(false);
        client.model = structured_model("paced-stream", "structured-test");
        client.nonstream_replies = true;
        assert!(
            input
                .prepare_completion_data(client.model(), false)
                .unwrap()
                .structured_output
                .is_some()
        );

        cache_token("paced-stream", "paced-at");
        client.reject_once.store(true, Ordering::SeqCst);
        let output = client.chat_completions(input.clone()).await.unwrap();
        assert_eq!(output.text, paced_text());
        assert!(!client.reject_once.load(Ordering::SeqCst));

        cache_token("paced-stream", "paced-at-2");
        client.reject_once.store(true, Ordering::SeqCst);
        let (text, _) =
            call_chat_completions_streaming(&input, &client, &mut ctx, create_abort_signal())
                .await
                .unwrap();
        assert_eq!(text, paced_text());
        assert_eq!(client.streaming_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn completion_data_keeps_the_spec_only_for_a_client_with_a_dialect() {
        use super::super::{cohere, openai, vertexai};

        let input = structured_input();
        let http = ReqwestClient::new();
        let prepared_has_spec = |client: &dyn Client| {
            input
                .prepare_completion_data(client.model(), false)
                .unwrap()
                .structured_output
                .is_some()
        };
        // Label, spec present before the client step, spec present after it,
        // and the request body built from the client's data.
        let mut rows: Vec<(&str, bool, bool, Value)> = vec![];

        let config = openai::OpenAIConfig {
            name: Some("spec-openai".into()),
            api_key: Some("sk-test".into()),
            ..Default::default()
        };
        let client = OpenAIClient {
            app_config: Arc::new(AppConfig {
                clients: vec![ClientConfig::OpenAIConfig(config.clone())],
                ..AppConfig::default()
            }),
            config,
            model: structured_model("spec-openai", "gpt-test"),
        };
        let data = client.completion_data(&input, false).unwrap();
        let kept = data.structured_output.is_some();
        let (request_data, _) = openai::prepare_chat_completions(&client, &http, data)
            .await
            .unwrap();
        rows.push((
            "openai",
            prepared_has_spec(&client),
            kept,
            request_data.body,
        ));

        let client = CohereClient {
            app_config: Arc::new(AppConfig::default()),
            config: cohere::CohereConfig {
                name: Some("spec-cohere".into()),
                api_key: Some("co-key".into()),
                ..Default::default()
            },
            model: structured_model("spec-cohere", "command-test"),
        };
        let data = client.completion_data(&input, false).unwrap();
        let kept = data.structured_output.is_some();
        let request_data = cohere::prepare_chat_completions(&client, data).unwrap();
        rows.push((
            "cohere",
            prepared_has_spec(&client),
            kept,
            request_data.body,
        ));

        set_access_token(
            "spec-vertex",
            "vertex-at".into(),
            chrono::Utc::now().timestamp() + 3600,
            None,
        );
        let client = VertexAIClient {
            app_config: Arc::new(AppConfig::default()),
            config: vertexai::VertexAIConfig {
                name: Some("spec-vertex".into()),
                project_id: Some("project".into()),
                location: Some("us-central1".into()),
                ..Default::default()
            },
            model: structured_model("spec-vertex", "mistral-large"),
        };
        let data = client.completion_data(&input, false).unwrap();
        let kept = data.structured_output.is_some();
        let request_data =
            vertexai::prepare_chat_completions(&client, data, &vertexai::ModelCategory::Mistral)
                .unwrap();
        rows.push((
            "vertex mistral",
            prepared_has_spec(&client),
            kept,
            request_data.body,
        ));

        let expected = [
            ("openai", true, true, true),
            ("cohere", true, false, false),
            ("vertex mistral", true, false, false),
        ];
        let actual: Vec<_> = rows
            .iter()
            .map(|(label, prepared, kept, body)| {
                let has_format = NATIVE_FORMAT_POINTERS
                    .into_iter()
                    .any(|pointer| body.pointer(pointer).is_some());
                (*label, *prepared, *kept, has_format)
            })
            .collect();
        assert_eq!(actual, expected, "bodies: {rows:?}");
    }

    /// Label, expected dialect, expected format pointer, the client's
    /// reported dialect, and the request body it built.
    type NativeFormatRow = (
        &'static str,
        Option<SchemaDialect>,
        Option<&'static str>,
        Option<SchemaDialect>,
        Value,
    );

    #[test]
    fn native_structured_output_is_sent_only_when_the_client_has_a_dialect() {
        use super::super::{
            azure_openai, bedrock, claude, cohere, gemini, openai, openai_compatible, vertexai,
        };
        use std::str::FromStr;

        fn written_data(client: &dyn Client) -> ChatCompletionsData {
            client.completion_data(&structured_input(), false).unwrap()
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let http = ReqwestClient::new();
        let app_config = |clients| {
            Arc::new(AppConfig {
                clients,
                ..AppConfig::default()
            })
        };
        let mut rows: Vec<NativeFormatRow> = vec![];

        for (label, wire_api, pointer) in [
            ("openai chat", WireApi::Chat, "/response_format"),
            ("openai responses", WireApi::Responses, "/text/format"),
        ] {
            let config = openai::OpenAIConfig {
                name: Some("so-openai".into()),
                api_key: Some("sk-test".into()),
                wire_api: Some(wire_api),
                ..Default::default()
            };
            let client = OpenAIClient {
                app_config: app_config(vec![ClientConfig::OpenAIConfig(config.clone())]),
                config,
                model: structured_model("so-openai", "gpt-test"),
            };
            let (request_data, _) = runtime
                .block_on(openai::prepare_chat_completions(
                    &client,
                    &http,
                    written_data(&client),
                ))
                .unwrap();
            rows.push((
                label,
                Some(SchemaDialect::OpenAiStrict),
                Some(pointer),
                client.native_structured_output_dialect(),
                request_data.body,
            ));
        }

        let client = AzureOpenAIClient {
            app_config: app_config(vec![]),
            config: azure_openai::AzureOpenAIConfig {
                name: Some("so-azure".into()),
                api_base: Some("https://resource.openai.azure.com".into()),
                api_key: Some("azure-key".into()),
                ..Default::default()
            },
            model: structured_model("so-azure", "gpt-test"),
        };
        let request_data =
            azure_openai::prepare_chat_completions(&client, written_data(&client)).unwrap();
        rows.push((
            "azure",
            Some(SchemaDialect::OpenAiStrict),
            Some("/response_format"),
            client.native_structured_output_dialect(),
            request_data.body,
        ));

        for (label, wire_api, pointer) in [
            ("openai-compatible", None, "/response_format"),
            (
                "openai-compatible responses",
                Some(WireApi::Responses),
                "/text/format",
            ),
        ] {
            let client = OpenAICompatibleClient {
                app_config: app_config(vec![]),
                config: openai_compatible::OpenAICompatibleConfig {
                    name: Some("so-compat".into()),
                    api_base: Some("https://compat.example/v1".into()),
                    api_key: Some("sk-test".into()),
                    wire_api,
                    ..Default::default()
                },
                model: structured_model("so-compat", "gpt-test"),
            };
            let (request_data, _) = runtime
                .block_on(openai_compatible::prepare_chat_completions(
                    &client,
                    &http,
                    written_data(&client),
                ))
                .unwrap();
            rows.push((
                label,
                Some(SchemaDialect::OpenAiStrict),
                Some(pointer),
                client.native_structured_output_dialect(),
                request_data.body,
            ));
        }

        let config = claude::ClaudeConfig {
            name: Some("so-claude".into()),
            api_key: Some("sk-test".into()),
            ..Default::default()
        };
        let client = ClaudeClient {
            app_config: app_config(vec![ClientConfig::ClaudeConfig(config.clone())]),
            config,
            model: structured_model("so-claude", "claude-test"),
        };
        let request_data = runtime
            .block_on(claude::prepare_chat_completions(
                &client,
                &http,
                written_data(&client),
            ))
            .unwrap();
        rows.push((
            "claude",
            Some(SchemaDialect::Anthropic),
            Some("/output_config/format"),
            client.native_structured_output_dialect(),
            request_data.body,
        ));

        let config = gemini::GeminiConfig {
            name: Some("so-gemini".into()),
            api_key: Some("sk-test".into()),
            ..Default::default()
        };
        let client = GeminiClient {
            app_config: app_config(vec![ClientConfig::GeminiConfig(config.clone())]),
            config,
            model: structured_model("so-gemini", "gemini-test"),
        };
        let request_data = runtime
            .block_on(gemini::prepare_chat_completions(
                &client,
                &http,
                written_data(&client),
            ))
            .unwrap();
        rows.push((
            "gemini",
            Some(SchemaDialect::Gemini),
            Some("/generationConfig/responseJsonSchema"),
            client.native_structured_output_dialect(),
            request_data.body,
        ));

        set_access_token(
            "so-vertex",
            "vertex-at".into(),
            chrono::Utc::now().timestamp() + 3600,
            None,
        );
        for (label, real_name, expected_dialect, expected_pointer) in [
            (
                "vertex gemini",
                "gemini-2.5-pro",
                Some(SchemaDialect::Gemini),
                Some("/generationConfig/responseJsonSchema"),
            ),
            (
                "vertex claude",
                "claude-sonnet-4",
                Some(SchemaDialect::Anthropic),
                Some("/output_config/format"),
            ),
            ("vertex mistral", "mistral-large", None, None),
        ] {
            let client = VertexAIClient {
                app_config: app_config(vec![]),
                config: vertexai::VertexAIConfig {
                    name: Some("so-vertex".into()),
                    project_id: Some("project".into()),
                    location: Some("us-central1".into()),
                    ..Default::default()
                },
                model: structured_model("so-vertex", real_name),
            };
            let category = vertexai::ModelCategory::from_str(real_name).unwrap();
            let request_data =
                vertexai::prepare_chat_completions(&client, written_data(&client), &category)
                    .unwrap();
            rows.push((
                label,
                expected_dialect,
                expected_pointer,
                client.native_structured_output_dialect(),
                request_data.body,
            ));
        }

        let client = BedrockClient {
            app_config: app_config(vec![]),
            config: bedrock::BedrockConfig {
                name: Some("so-bedrock".into()),
                access_key_id: Some("AKIDEXAMPLE".into()),
                secret_access_key: Some("secret".into()),
                region: Some("us-east-1".into()),
                ..Default::default()
            },
            model: structured_model("so-bedrock", "anthropic.claude-sonnet-4"),
        };
        let request = client
            .chat_completions_builder(&http, written_data(&client))
            .unwrap()
            .build()
            .unwrap();
        let body = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        rows.push((
            "bedrock",
            Some(SchemaDialect::Anthropic),
            Some("/outputConfig/textFormat"),
            client.native_structured_output_dialect(),
            body,
        ));

        let client = CohereClient {
            app_config: app_config(vec![]),
            config: cohere::CohereConfig {
                name: Some("so-cohere".into()),
                api_key: Some("co-key".into()),
                ..Default::default()
            },
            model: structured_model("so-cohere", "command-test"),
        };
        let request_data =
            cohere::prepare_chat_completions(&client, written_data(&client)).unwrap();
        rows.push((
            "cohere",
            None,
            None,
            client.native_structured_output_dialect(),
            request_data.body,
        ));

        for (label, expected_dialect, expected_pointer, dialect, body) in rows {
            assert_eq!(dialect, expected_dialect, "{label}: dialect");
            let present: Vec<&str> = NATIVE_FORMAT_POINTERS
                .into_iter()
                .filter(|pointer| body.pointer(pointer).is_some())
                .collect();
            assert_eq!(
                present,
                Vec::from_iter(expected_pointer),
                "{label}: format pointers, body {body}"
            );
        }
    }

    fn questions(prompter: &ScriptedPrompter) -> Vec<(&'static str, String)> {
        prompter
            .requests()
            .into_iter()
            .map(|req| (req.action.name(), req.question))
            .collect()
    }

    fn first_chat_model(provider: &str) -> String {
        ALL_PROVIDER_MODELS
            .iter()
            .find(|v| v.provider == provider)
            .and_then(|v| v.models.iter().find(|m| m.model_type == "chat"))
            .map(|m| m.name.clone())
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn cohere_wizard_asks_the_key_then_the_default_model() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-cohere");
        let model = first_chat_model("cohere");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("co-secret".to_string()),
            PromptAnswer::Selected(model.clone()),
        ]);

        let (model_id, clients) =
            create_client_config("cohere", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("password", "Enter the secret value:".to_string()),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        assert_eq!(model_id, format!("cohere:{model}"));
        assert_eq!(
            clients,
            json!([{ "type": "cohere", "api_key": "{{COHERE-API-KEY}}" }])
        );
        assert_eq!(
            store.vault.get_secret("COHERE-API-KEY", false).unwrap(),
            "co-secret"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn claude_wizard_with_an_api_key_asks_auth_key_then_the_default_model() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-claude");
        let model = first_chat_model("claude");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("API Key".to_string()),
            PromptAnswer::Text("sk-ant-secret".to_string()),
            PromptAnswer::Selected(model.clone()),
        ]);

        let (model_id, clients) =
            create_client_config("claude", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("select", "Authentication method:".to_string()),
                ("password", "Enter the secret value:".to_string()),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        let auth = &prompter.requests()[0];
        assert!(auth.closed);
        assert_eq!(auth.options, ["API Key", "OAuth"]);
        assert_eq!(model_id, format!("claude:{model}"));
        assert_eq!(
            clients,
            json!([{ "type": "claude", "api_key": "{{CLAUDE_API_KEY}}" }])
        );
        assert_eq!(
            store.vault.get_secret("CLAUDE_API_KEY", false).unwrap(),
            "sk-ant-secret"
        );
    }

    /// Nothing listens on port 1, so fetching the model list fails and the
    /// wizard falls back to asking for the model names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn generic_openai_compatible_wizard_falls_back_to_typed_models_offline() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-openai-compatible");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("my local".to_string()),
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("llama3.3, qwen2.5-vision".to_string()),
            PromptAnswer::Selected("qwen2.5-vision".to_string()),
        ]);

        let (model_id, clients) =
            create_client_config("openai-compatible", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("input", "Provider Name (required):".to_string()),
                ("input", "API Base (required):".to_string()),
                ("password", "API Key (optional):".to_string()),
                ("input", "LLMs to add (required):".to_string()),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        let requests = prompter.requests();
        assert_eq!(
            requests[1].help.as_deref(),
            Some("e.g. http(s)://{API_ADDR}/v1")
        );
        let models_help = requests[3].help.as_deref().unwrap();
        assert!(
            models_help.starts_with("Fetch models failed: ")
                && models_help.ends_with(". Separated by commas, e.g. llama3.3,qwen2.5"),
            "{models_help}"
        );
        assert_eq!(requests[4].options, ["llama3.3", "qwen2.5-vision"]);
        assert_eq!(model_id, "my-local:qwen2.5-vision");
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "my-local",
                "api_base": "http://127.0.0.1:1/v1",
                "models": [
                    { "name": "llama3.3" },
                    { "name": "qwen2.5-vision", "supports_vision": true },
                ],
            }])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn named_native_clients_derive_vault_keys_and_model_ids_from_the_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-named-native");
        let cohere_model = first_chat_model("cohere");
        let claude_model = first_chat_model("claude");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("co-secret".to_string()),
            PromptAnswer::Selected(cohere_model.clone()),
            PromptAnswer::Selected("API Key".to_string()),
            PromptAnswer::Text("sk-ant-secret".to_string()),
            PromptAnswer::Selected(claude_model.clone()),
        ]);

        let (cohere_id, cohere_clients) =
            create_client_config("cohere", Some("cohere_work"), None, &store.vault, &prompter)
                .await
                .unwrap();
        let (claude_id, claude_clients) =
            create_client_config("claude", Some("claude-work"), None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(cohere_id, format!("cohere_work:{cohere_model}"));
        assert_eq!(
            cohere_clients,
            json!([{
                "type": "cohere",
                "name": "cohere_work",
                "api_key": "{{COHERE-WORK-API-KEY}}",
            }])
        );
        assert_eq!(claude_id, format!("claude-work:{claude_model}"));
        assert_eq!(
            claude_clients,
            json!([{
                "type": "claude",
                "name": "claude-work",
                "api_key": "{{CLAUDE_WORK_API_KEY}}",
            }])
        );
        assert_eq!(
            store
                .vault
                .get_secret("COHERE-WORK-API-KEY", false)
                .unwrap(),
            "co-secret"
        );
        assert_eq!(
            store
                .vault
                .get_secret("CLAUDE_WORK_API_KEY", false)
                .unwrap(),
            "sk-ant-secret"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_existing_key_is_reused_without_asking_for_its_value() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-reuse");
        store
            .vault
            .set_secret_value("COHERE-WORK-API-KEY", "old-cohere")
            .unwrap();
        store
            .vault
            .set_secret_value("CLAUDE_API_KEY", "old-claude")
            .unwrap();
        let cohere_model = first_chat_model("cohere");
        let claude_model = first_chat_model("claude");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("Reuse the existing secret COHERE-WORK-API-KEY".to_string()),
            PromptAnswer::Selected(cohere_model.clone()),
            PromptAnswer::Selected("API Key".to_string()),
            PromptAnswer::Selected("Reuse the existing secret CLAUDE_API_KEY".to_string()),
            PromptAnswer::Selected(claude_model.clone()),
        ]);

        let (_, cohere_clients) =
            create_client_config("cohere", Some("cohere-work"), None, &store.vault, &prompter)
                .await
                .unwrap();
        let (_, claude_clients) =
            create_client_config("claude", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        let reuse_question = |key: &str| {
            (
                "select",
                format!("The vault already holds a secret named {key}:"),
            )
        };
        assert_eq!(
            questions(&prompter),
            [
                reuse_question("COHERE-WORK-API-KEY"),
                ("select", "Default Model (required):".to_string()),
                ("select", "Authentication method:".to_string()),
                reuse_question("CLAUDE_API_KEY"),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        let requests = prompter.requests();
        assert_eq!(
            requests[0].options,
            [
                "Reuse the existing secret COHERE-WORK-API-KEY",
                "Choose a different client name",
            ]
        );
        assert_eq!(
            requests[3].options,
            ["Reuse the existing secret CLAUDE_API_KEY"]
        );
        assert_eq!(
            cohere_clients[0]["api_key"],
            json!("{{COHERE-WORK-API-KEY}}")
        );
        assert_eq!(claude_clients[0]["api_key"], json!("{{CLAUDE_API_KEY}}"));
        assert_eq!(
            store
                .vault
                .get_secret("COHERE-WORK-API-KEY", false)
                .unwrap(),
            "old-cohere"
        );
        assert_eq!(
            store.vault.get_secret("CLAUDE_API_KEY", false).unwrap(),
            "old-claude"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn choosing_another_name_returns_the_signal_before_any_write() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-choose-another");
        store
            .vault
            .set_secret_value("BEDROCK-WORK-SECRET-ACCESS-KEY", "old-secret")
            .unwrap();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected(
            "Choose a different client name".to_string(),
        )]);

        let err = create_client_config(
            "bedrock",
            Some("bedrock-work"),
            None,
            &store.vault,
            &prompter,
        )
        .await
        .unwrap_err();

        assert!(err.downcast_ref::<ChooseAnotherName>().is_some(), "{err:#}");
        assert_eq!(prompter.requests().len(), 1);
        assert_eq!(
            store.vault.list_secrets(false).unwrap(),
            ["BEDROCK-WORK-SECRET-ACCESS-KEY"]
        );
        assert_eq!(
            store
                .vault
                .get_secret("BEDROCK-WORK-SECRET-ACCESS-KEY", false)
                .unwrap(),
            "old-secret"
        );
    }

    /// The fetch fails like an unreachable server would, after recording
    /// the key it was handed.
    fn offline_fetcher(
        seen: &std::sync::Mutex<Option<Option<String>>>,
    ) -> impl AsyncFnOnce(&str, Option<&str>) -> Result<Vec<String>> {
        async move |_api_base: &str, api_key: Option<&str>| -> Result<Vec<String>> {
            *seen.lock().unwrap() = Some(api_key.map(str::to_string));
            bail!("offline")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_invalid_client_name_is_refused_before_any_question() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-invalid-name");
        let prompter = ScriptedPrompter::refusing();

        let err = create_client_config("cohere", Some("my/box"), None, &store.vault, &prompter)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Invalid client name 'my/box': only letters, digits, '-', and '_' are allowed"
        );
        assert!(prompter.requests().is_empty());
        assert!(!store.has_secrets_file());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn openai_compatible_key_goes_to_the_vault_and_the_real_key_to_the_fetch() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-openai-compatible-key");
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("my local".to_string()),
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text("sk-local".to_string()),
            PromptAnswer::Text("llama3.3".to_string()),
        ]);

        let (model_id, clients) = openai_compatible_client_config_with(
            "openai-compatible",
            None,
            None,
            &store.vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), Some(Some("sk-local".to_string())));
        assert_eq!(
            prompter.requests()[3].help.as_deref(),
            Some("Fetch models failed: offline. Separated by commas, e.g. llama3.3,qwen2.5")
        );
        assert_eq!(model_id, "my-local:llama3.3");
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "my-local",
                "api_base": "http://127.0.0.1:1/v1",
                "api_key": "{{MY_LOCAL_API_KEY}}",
                "models": [{ "name": "llama3.3" }],
            }])
        );
        assert!(!clients.to_string().contains("sk-local"));
        assert_eq!(
            store.vault.get_secret("MY_LOCAL_API_KEY", false).unwrap(),
            "sk-local"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn openai_compatible_reuse_fetches_with_the_stored_key_and_asks_no_key() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-openai-compatible-reuse");
        store
            .vault
            .set_secret_value("LAB_BOX_API_KEY", "sk-stored")
            .unwrap();
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Selected("Reuse the existing secret LAB_BOX_API_KEY".to_string()),
            PromptAnswer::Text("llama3.3".to_string()),
        ]);

        let (model_id, clients) = openai_compatible_client_config_with(
            "openai-compatible",
            Some("lab-box"),
            None,
            &store.vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("input", "API Base (required):".to_string()),
                (
                    "select",
                    "The vault already holds a secret named LAB_BOX_API_KEY:".to_string()
                ),
                ("input", "LLMs to add (required):".to_string()),
            ]
        );
        assert_eq!(*seen.lock().unwrap(), Some(Some("sk-stored".to_string())));
        assert_eq!(model_id, "lab-box:llama3.3");
        assert_eq!(clients[0]["api_key"], json!("{{LAB_BOX_API_KEY}}"));
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "sk-stored"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn openai_compatible_choose_another_name_returns_the_signal_before_any_write() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-openai-compatible-choose-another");
        store
            .vault
            .set_secret_value("LAB_BOX_API_KEY", "sk-stored")
            .unwrap();
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Selected("Choose a different client name".to_string()),
        ]);

        let err = openai_compatible_client_config_with(
            "openai-compatible",
            Some("lab-box"),
            None,
            &store.vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap_err();

        assert!(err.downcast_ref::<ChooseAnotherName>().is_some(), "{err:#}");
        assert_eq!(
            questions(&prompter),
            [
                ("input", "API Base (required):".to_string()),
                (
                    "select",
                    "The vault already holds a secret named LAB_BOX_API_KEY:".to_string()
                ),
            ]
        );
        assert_eq!(*seen.lock().unwrap(), None);
        assert_eq!(
            store.vault.list_secrets(false).unwrap(),
            ["LAB_BOX_API_KEY"]
        );
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "sk-stored"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_keyless_openai_compatible_client_needs_no_working_vault() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let vault = {
            let _sandbox = crate::testing::EnvVarGuard::set(crate::sandbox::SANDBOX_ENV_FLAG, "1");
            Vault::init_lenient(&crate::config::AppConfig::default())
        };
        assert!(vault.list_secrets(false).is_err());
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("llama3.3".to_string()),
        ]);

        let (model_id, clients) = openai_compatible_client_config_with(
            "openai-compatible",
            Some("lab-box"),
            None,
            &vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(questions(&prompter)[1].1, "API Key (optional):");
        assert_eq!(*seen.lock().unwrap(), Some(None));
        assert_eq!(model_id, "lab-box:llama3.3");
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "lab-box",
                "api_base": "http://127.0.0.1:1/v1",
                "models": [{ "name": "llama3.3" }],
            }])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_typed_key_is_refused_when_the_vault_cannot_list() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let vault = {
            let _sandbox = crate::testing::EnvVarGuard::set(crate::sandbox::SANDBOX_ENV_FLAG, "1");
            Vault::init_lenient(&crate::config::AppConfig::default())
        };
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text("sk-typed".to_string()),
        ]);

        let err = openai_compatible_client_config_with(
            "openai-compatible",
            Some("lab-box"),
            None,
            &vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "LAB_BOX_API_KEY was not stored: the vault could not be checked for an existing secret"
        );
        assert_eq!(questions(&prompter).len(), 2);
        assert_eq!(*seen.lock().unwrap(), None);
        assert!(vault.get_secret("LAB_BOX_API_KEY", false).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_named_catalog_openai_compatible_client_keeps_its_catalog_models() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-deepseek-work");
        let model = first_chat_model("deepseek");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text(String::new()),
            PromptAnswer::Selected(model.clone()),
        ]);

        let (model_id, clients) = create_client_config(
            "deepseek",
            Some("deepseek-work"),
            None,
            &store.vault,
            &prompter,
        )
        .await
        .unwrap();

        assert_eq!(model_id, format!("deepseek-work:{model}"));
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "deepseek-work",
                "api_base": "https://api.deepseek.com",
            }])
        );
        let config: openai_compatible::OpenAICompatibleConfig =
            serde_json::from_value(clients[0].clone()).unwrap();
        let ids: Vec<String> = OpenAICompatibleClient::list_models(&config)
            .iter()
            .map(Model::id)
            .collect();
        assert!(ids.contains(&model_id), "{ids:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_unnamed_catalog_openai_compatible_client_keeps_its_legacy_key_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-deepseek");
        let model = first_chat_model("deepseek");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("sk-deepseek".to_string()),
            PromptAnswer::Selected(model.clone()),
        ]);

        let (model_id, clients) =
            create_client_config("deepseek", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("password", "API Key (optional):".to_string()),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        assert_eq!(model_id, format!("deepseek:{model}"));
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "deepseek",
                "api_base": "https://api.deepseek.com",
                "api_key": "{{DEEPSEEK_API_KEY}}",
            }])
        );
        assert_eq!(
            store.vault.list_secrets(false).unwrap(),
            ["DEEPSEEK_API_KEY"]
        );
        assert_eq!(
            store.vault.get_secret("DEEPSEEK_API_KEY", false).unwrap(),
            "sk-deepseek"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_unnamed_catalog_client_with_bundled_oauth_keeps_its_legacy_key_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-xai");
        let model = first_chat_model("xai");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("API Key".to_string()),
            PromptAnswer::Text("sk-xai".to_string()),
            PromptAnswer::Selected(model.clone()),
        ]);

        let (model_id, clients) = create_client_config("xai", None, None, &store.vault, &prompter)
            .await
            .unwrap();

        assert_eq!(
            questions(&prompter),
            [
                ("select", "Authentication method:".to_string()),
                ("password", "API Key (optional):".to_string()),
                ("select", "Default Model (required):".to_string()),
            ]
        );
        assert_eq!(prompter.requests()[0].options, ["API Key", "OAuth"]);
        assert_eq!(model_id, format!("xai:{model}"));
        assert_eq!(
            clients,
            json!([{
                "type": "openai-compatible",
                "name": "xai",
                "api_base": "https://api.x.ai/v1",
                "api_key": "{{XAI_API_KEY}}",
            }])
        );
        assert_eq!(store.vault.list_secrets(false).unwrap(), ["XAI_API_KEY"]);
        assert_eq!(
            store.vault.get_secret("XAI_API_KEY", false).unwrap(),
            "sk-xai"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_generic_provider_name_is_asked_again_until_it_is_valid() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-provider-name");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("my/box".to_string()),
            PromptAnswer::Text("my box".to_string()),
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("llama3.3".to_string()),
        ]);

        let (model_id, _) =
            create_client_config("openai-compatible", None, None, &store.vault, &prompter)
                .await
                .unwrap();

        assert_eq!(
            questions(&prompter)[..2],
            [
                ("input", "Provider Name (required):".to_string()),
                (
                    "input",
                    "Invalid client name 'my/box': only letters, digits, '-', and '_' are \
                     allowed. Provider Name (required):"
                        .to_string()
                ),
            ]
        );
        assert_eq!(model_id, "my-box:llama3.3");
    }

    #[test]
    fn the_generic_provider_name_is_trimmed_before_spaces_become_dashes() {
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("  my lab ".to_string())]);

        assert_eq!(prompt_provider_name(&prompter, None).unwrap(), "my-lab");
    }

    async fn key_fetched_with_for_lab_box() -> Option<Option<String>> {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("wizard-env-key");
        let seen = std::sync::Mutex::new(None);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("http://127.0.0.1:1/v1".to_string()),
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("llama3.3".to_string()),
        ]);

        openai_compatible_client_config_with(
            "openai-compatible",
            Some("lab-box"),
            None,
            &store.vault,
            &prompter,
            offline_fetcher(&seen),
        )
        .await
        .unwrap()
        .unwrap();

        seen.into_inner().unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_untyped_key_falls_back_to_the_env_var_named_like_the_vault_key() {
        let _key = crate::testing::EnvVarGuard::set("LAB_BOX_API_KEY", "sk-env");
        let _runtime = crate::testing::EnvVarGuard::set("LAB-BOX_API_KEY", "sk-runtime");

        assert_eq!(
            key_fetched_with_for_lab_box().await,
            Some(Some("sk-env".to_string()))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_untyped_key_then_falls_back_to_the_env_var_the_client_reads() {
        let _key = crate::testing::EnvVarGuard::unset("LAB_BOX_API_KEY");
        let _runtime = crate::testing::EnvVarGuard::set("LAB-BOX_API_KEY", "sk-runtime");

        assert_eq!(
            key_fetched_with_for_lab_box().await,
            Some(Some("sk-runtime".to_string()))
        );
    }
}
