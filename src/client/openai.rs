use super::access_token::{get_access_token, get_access_token_account_id};
use super::oauth::{self, OAuthConfig, OAuthProvider};
use super::openai_oauth::OpenAIOAuthProvider;
use super::structured_output::{SchemaDialect, StructuredOutputSpec, convert_schema};
use super::*;

use crate::function::ToolResult;
use crate::utils::strip_think_tag;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client as ReqwestClient, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.openai.com/v1";
const CODEX_API_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OpenAIConfig {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    pub organization_id: Option<String>,
    pub auth: Option<String>,
    pub oauth: Option<Box<OAuthConfig>>,
    pub wire_api: Option<WireApi>,
    #[serde(default)]
    pub models: Vec<ModelData>,
    #[serde(default)]
    pub extend_models: bool,
    pub patch: Option<RequestPatch>,
    pub extra: Option<ExtraConfig>,
}

impl OpenAIClient {
    config_get_fn!(api_key, get_api_key);
    config_get_fn!(api_base, get_api_base);

    create_oauth_supported_client_config!();
}

#[async_trait::async_trait]
impl Client for OpenAIClient {
    client_common_fns!();

    fn supports_oauth(&self) -> bool {
        self.config.auth.as_deref() == Some("oauth")
    }

    fn native_structured_output_dialect(&self) -> Option<SchemaDialect> {
        Some(SchemaDialect::OpenAiStrict)
    }

    async fn chat_completions_inner(
        &self,
        client: &ReqwestClient,
        data: ChatCompletionsData,
    ) -> Result<ChatCompletionsOutput> {
        let (request_data, wire) = prepare_chat_completions(self, client, data).await?;
        let builder = self.request_builder(client, request_data);
        match wire {
            WireApi::Responses => openai_responses_chat_completions(builder, self.model()).await,
            WireApi::Chat => openai_chat_completions(builder, self.model()).await,
        }
    }

    async fn chat_completions_streaming_inner(
        &self,
        client: &ReqwestClient,
        handler: &mut SseHandler,
        data: ChatCompletionsData,
    ) -> Result<()> {
        let (request_data, wire) = prepare_chat_completions(self, client, data).await?;
        let builder = self.request_builder(client, request_data);

        match wire {
            WireApi::Responses => openai_responses_streaming(builder, handler).await,
            WireApi::Chat => {
                openai_chat_completions_streaming(builder, handler, self.model()).await
            }
        }
    }

    async fn embeddings_inner(
        &self,
        client: &ReqwestClient,
        data: &EmbeddingsData,
    ) -> Result<EmbeddingsResponse> {
        let request_data = prepare_embeddings(self, client, data).await?;
        let builder = self.request_builder(client, request_data);
        openai_embeddings(builder, self.model()).await
    }

    async fn rerank_inner(
        &self,
        client: &ReqwestClient,
        data: &RerankData,
    ) -> Result<RerankResponse> {
        let request_data = noop_prepare_rerank(self, data)?;
        let builder = self.request_builder(client, request_data);
        noop_rerank(builder, self.model()).await
    }
}

/// Codex only speaks the Responses API, so it forces the responses wire and
/// rejects an explicit `wire_api: chat`. Anywhere else an explicit `wire_api`
/// wins; without one, stock openai (api.openai.com, no custom `api_base`)
/// defaults to responses and everything else defaults to chat.
pub fn resolve_wire_api(
    explicit: Option<WireApi>,
    uses_codex: bool,
    stock_openai_without_api_base: bool,
) -> Result<WireApi> {
    match (uses_codex, explicit) {
        (true, Some(WireApi::Chat)) => bail!(
            "the Codex backend only speaks the Responses API; remove `wire_api: chat` or configure an `api_base`"
        ),
        (true, _) => Ok(WireApi::Responses),
        (false, Some(wire)) => Ok(wire),
        (false, None) if stock_openai_without_api_base => Ok(WireApi::Responses),
        (false, None) => Ok(WireApi::Chat),
    }
}

pub(super) async fn prepare_chat_completions(
    self_: &OpenAIClient,
    client: &ReqwestClient,
    data: ChatCompletionsData,
) -> Result<(RequestData, WireApi)> {
    let uses_oauth = self_.config.auth.as_deref() == Some("oauth");

    if !uses_oauth && self_.config.oauth.is_some() {
        bail!(
            "'{}' has an `oauth:` block configured but `auth: oauth` is not set; the oauth block would be ignored. Set `auth: oauth` (and run 'coyote --authenticate {}') or remove the oauth block.",
            self_.name(),
            self_.name()
        );
    }

    let oauth_provider = if uses_oauth {
        Some(resolve_oauth_provider(self_)?)
    } else {
        None
    };
    let uses_stock_provider = matches!(oauth_provider, Some((_, true)));
    // Stock oauth with no `api_base` routes to the ChatGPT codex backend (Responses API).
    let uses_codex = uses_stock_provider && self_.get_api_base().is_err();
    // Stock-openai traffic means api.openai.com: an api-key client (no oauth
    // at all) or stock oauth, either way without a custom `api_base`. A
    // config-oauth gateway missing its required `api_base` must not qualify.
    let stock_openai_without_api_base =
        (oauth_provider.is_none() || uses_stock_provider) && self_.get_api_base().is_err();
    let wire = resolve_wire_api(
        self_.config.wire_api,
        uses_codex,
        stock_openai_without_api_base,
    )?;

    let url = if uses_codex {
        CODEX_API_ENDPOINT.to_string()
    } else {
        let api_base = resolve_api_base(self_)?;
        match wire {
            WireApi::Responses => format!("{}/responses", api_base.trim_end_matches('/')),
            WireApi::Chat => format!("{}/chat/completions", api_base.trim_end_matches('/')),
        }
    };

    let stream = data.stream;
    let mut body = match wire {
        WireApi::Responses => openai_build_responses_body(data, &self_.model),
        WireApi::Chat => openai_build_chat_completions_body(data, &self_.model),
    };
    // Only api.openai.com is known to accept `stream_options`; a custom
    // `api_base` may be a gateway that rejects unknown keys.
    if wire == WireApi::Chat && stock_openai_without_api_base {
        openai_request_stream_usage(&mut body, stream);
    }

    let mut request_data = RequestData::new(url, body).wire(wire);

    if let Some((provider, _)) = oauth_provider {
        let ready = oauth::prepare_oauth_access_token(client, &*provider, self_.name()).await?;

        if !ready {
            bail!(
                "OAuth configured but no tokens found for '{}'. Run: 'coyote --authenticate {}' or '.authenticate' in the REPL",
                self_.name(),
                self_.name()
            );
        }

        let token = get_access_token(self_.name())?;
        request_data.bearer_auth(token);

        if uses_stock_provider && let Some(account_id) = get_access_token_account_id(self_.name()) {
            request_data.header("ChatGPT-Account-Id", account_id);
        }

        for (key, value) in provider.extra_request_headers() {
            request_data.header(key, value);
        }
    } else if let Ok(api_key) = self_.get_api_key() {
        request_data.bearer_auth(api_key);
    } else {
        bail!(
            "No authentication configured for '{}'. Set `api_key` or use `auth: oauth` with `coyote --authenticate {}`.",
            self_.name(),
            self_.name()
        );
    }

    if let Some(organization_id) = &self_.config.organization_id {
        request_data.header("OpenAI-Organization", organization_id);
    }

    Ok((request_data, wire))
}

async fn prepare_embeddings(
    self_: &OpenAIClient,
    client: &ReqwestClient,
    data: &EmbeddingsData,
) -> Result<RequestData> {
    let uses_oauth = self_.config.auth.as_deref() == Some("oauth");

    if !uses_oauth && self_.config.oauth.is_some() {
        bail!(
            "'{}' has an `oauth:` block configured but `auth: oauth` is not set; the oauth block would be ignored. Set `auth: oauth` (and run 'coyote --authenticate {}') or remove the oauth block.",
            self_.name(),
            self_.name()
        );
    }

    let api_base = resolve_api_base(self_)?;

    let url = format!("{}/embeddings", api_base.trim_end_matches('/'));

    let body = openai_build_embeddings_body(data, &self_.model);

    let mut request_data = RequestData::new(url, body);

    if uses_oauth {
        let (provider, _) = resolve_oauth_provider(self_)?;
        let ready = oauth::prepare_oauth_access_token(client, &*provider, self_.name()).await?;

        if !ready {
            bail!(
                "OAuth configured but no tokens found for '{}'. Run: 'coyote --authenticate {}' or '.authenticate' in the REPL",
                self_.name(),
                self_.name()
            );
        }

        let token = get_access_token(self_.name())?;
        request_data.bearer_auth(token);

        for (key, value) in provider.extra_request_headers() {
            request_data.header(key, value);
        }
    } else if let Ok(api_key) = self_.get_api_key() {
        request_data.bearer_auth(api_key);
    } else {
        bail!(
            "No authentication configured for '{}'. Set `api_key` or use `auth: oauth` with `coyote --authenticate {}`.",
            self_.name(),
            self_.name()
        );
    }

    if let Some(organization_id) = &self_.config.organization_id {
        request_data.header("OpenAI-Organization", organization_id);
    }

    Ok(request_data)
}

fn resolve_api_base(self_: &OpenAIClient) -> Result<String> {
    resolve_api_base_against(self_, &ALL_PROVIDER_MODELS)
}

fn resolve_api_base_against(
    self_: &OpenAIClient,
    all_provider_models: &[ProviderModels],
) -> Result<String> {
    if let Ok(api_base) = self_.get_api_base() {
        return Ok(api_base);
    }
    let uses_config_oauth = self_.config.auth.as_deref() == Some("oauth")
        && match locate_client_config(self_) {
            Ok(cc) => oauth::config_oauth_for_client(cc, all_provider_models).is_some(),
            // Safe: on locate failure, provider resolution bails when an inline oauth block exists; otherwise the stock provider is used and issuer-stamped gateway tokens are rejected before attach.
            Err(_) => self_.config.oauth.is_some(),
        };
    if uses_config_oauth {
        bail!(
            "'{}' has a config-driven OAuth configuration (an `oauth:` block in the client entry or models catalog) but no `api_base`; refusing to fall back to {} (the oauth token would be sent to the wrong host). Set `api_base` on the '{}' client entry.",
            self_.name(),
            API_BASE,
            self_.name()
        );
    }
    Ok(API_BASE.to_string())
}

fn locate_client_config(self_: &OpenAIClient) -> Result<&ClientConfig> {
    let client_name = self_.name();
    self_
        .app_config()
        .clients
        .iter()
        .find(|cc| {
            matches!(
                cc,
                ClientConfig::OpenAIConfig(c)
                if c.name.as_deref().unwrap_or(OpenAIClient::NAME) == client_name
            )
        })
        .ok_or_else(|| anyhow!("Could not locate ClientConfig entry for '{}'", client_name))
}

fn resolve_oauth_provider(self_: &OpenAIClient) -> Result<(Box<dyn OAuthProvider>, bool)> {
    match locate_client_config(self_) {
        Ok(cc) => Ok(oauth::openai_oauth_provider_for_client(
            cc,
            &ALL_PROVIDER_MODELS,
        )),
        Err(_) if self_.config.oauth.is_none() => Ok((Box::new(OpenAIOAuthProvider), true)),
        Err(err) => Err(err),
    }
}

pub async fn openai_chat_completions(
    builder: RequestBuilder,
    _model: &Model,
) -> Result<ChatCompletionsOutput> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;
    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }

    debug!("non-stream-data: {data}");
    openai_extract_chat_completions(&data)
}

pub async fn openai_chat_completions_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
    _model: &Model,
) -> Result<()> {
    let mut state = OpenAiChatStreamState::default();
    let handle = |message: SseMessage| -> Result<bool> {
        openai_chat_handle_chunk(&message.data, &mut state, handler)
    };

    sse_stream(builder, handle).await
}

/// What a chat-completions stream carries between chunks: the tool calls
/// being assembled from their deltas and whether a `<think>` span is open.
#[derive(Default)]
struct OpenAiChatStreamState {
    tool_calls: Vec<PartialToolCall>,
    reasoning_open: bool,
}

#[derive(Default)]
struct PartialToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn append(&mut self, delta: &Value) {
        if let Some(id) = delta["id"].as_str().filter(|v| !v.is_empty()) {
            self.id = id.to_string();
        }
        // Some providers repeat the full name on every fragment instead of
        // sending it once.
        if let Some(name) = delta["function"]["name"].as_str() {
            if name.starts_with(&self.name) {
                self.name = name.to_string();
            } else {
                self.name.push_str(name);
            }
        }
        if let Some(arguments) = delta["function"]["arguments"].as_str() {
            self.arguments.push_str(arguments);
        }
    }

    fn emit(mut self, handler: &mut SseHandler) -> Result<()> {
        if self.name.is_empty() {
            return Ok(());
        }
        if self.arguments.is_empty() {
            self.arguments = String::from("{}");
        }
        let arguments: Value = self.arguments.parse().with_context(|| {
            format!(
                "Tool call '{}' has non-JSON arguments '{}'",
                self.name, self.arguments
            )
        })?;
        handler.tool_call(ToolCall::new(
            self.name,
            arguments,
            normalize_function_id(&self.id),
        ))
    }
}

impl OpenAiChatStreamState {
    /// Picks the call a `delta.tool_calls` entry belongs to. Calls are keyed
    /// by `index`, or continue the last call when there is none; either way a
    /// new non-empty id that differs from the selected call's id starts a new
    /// call.
    fn tool_call_for(&mut self, delta: &Value) -> &mut PartialToolCall {
        let index = delta["index"].as_u64();
        let id = delta["id"].as_str().filter(|v| !v.is_empty());
        let candidate = match index {
            Some(_) => self.tool_calls.iter().rposition(|call| call.index == index),
            None => self.tool_calls.len().checked_sub(1),
        };
        let position = candidate.filter(|&position| {
            let current = &self.tool_calls[position].id;
            id.is_none_or(|id| current.is_empty() || id == current)
        });
        let position = position.unwrap_or_else(|| {
            self.tool_calls.push(PartialToolCall {
                index,
                ..Default::default()
            });
            self.tool_calls.len() - 1
        });
        &mut self.tool_calls[position]
    }

    fn flush_tool_calls(&mut self, handler: &mut SseHandler) -> Result<()> {
        let mut calls = std::mem::take(&mut self.tool_calls);
        calls.sort_by_key(|call| call.index);
        for call in calls {
            call.emit(handler)?;
        }
        Ok(())
    }

    fn close_reasoning(&mut self, handler: &mut SseHandler) -> Result<()> {
        if self.reasoning_open {
            handler.text("\n</think>\n\n")?;
            self.reasoning_open = false;
            handler.thinking_stopped();
        }
        Ok(())
    }
}

/// Handles one SSE data payload, `[DONE]` included; returns whether the
/// stream is finished.
fn openai_chat_handle_chunk(
    payload: &str,
    state: &mut OpenAiChatStreamState,
    handler: &mut SseHandler,
) -> Result<bool> {
    if payload == "[DONE]" {
        state.close_reasoning(handler)?;
        state.flush_tool_calls(handler)?;
        return Ok(true);
    }
    let data: Value = serde_json::from_str(payload)?;
    debug!("stream-data: {data}");
    // Usage may arrive on any chunk (OpenAI/Azure send a trailing
    // `choices: []` chunk; some compatible providers attach it to the
    // finish chunk), so any usage object is consumed and `null` is skipped.
    if let Some(usage) = openai_parse_chat_usage(&data["usage"]) {
        debug!("token-usage: {usage:?}");
        handler.usage(usage);
    }
    if let Some(text) = data["choices"][0]["delta"]["content"]
        .as_str()
        .filter(|v| !v.is_empty())
    {
        state.close_reasoning(handler)?;
        handler.text(text)?;
    } else if let Some(text) = data["choices"][0]["delta"]["reasoning_content"]
        .as_str()
        .or_else(|| data["choices"][0]["delta"]["reasoning"].as_str())
        .filter(|v| !v.is_empty())
    {
        if !state.reasoning_open {
            handler.thinking_started();
            handler.text("<think>\n")?;
            state.reasoning_open = true;
        }
        handler.text(text)?;
    }
    if let Some(deltas) = data["choices"][0]["delta"]["tool_calls"].as_array()
        && !deltas.is_empty()
    {
        state.close_reasoning(handler)?;
        for delta in deltas {
            state.tool_call_for(delta).append(delta);
        }
    }
    if data["choices"][0]["finish_reason"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty())
    {
        state.flush_tool_calls(handler)?;
    }
    Ok(false)
}

pub async fn openai_embeddings(
    builder: RequestBuilder,
    _model: &Model,
) -> Result<EmbeddingsResponse> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;
    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }
    parse_openai_embeddings(data)
}

fn parse_openai_embeddings(data: Value) -> Result<EmbeddingsResponse> {
    let usage = &data["usage"];
    let usage = usage["prompt_tokens"]
        .as_u64()
        .or_else(|| usage["total_tokens"].as_u64())
        .map(|input| TokenUsage {
            input_tokens: Some(input),
            ..Default::default()
        });
    let res_body: EmbeddingsResBody =
        serde_json::from_value(data).context("Invalid embeddings data")?;
    let vectors = res_body.data.into_iter().map(|v| v.embedding).collect();
    Ok(EmbeddingsResponse { vectors, usage })
}

#[derive(Deserialize)]
struct EmbeddingsResBody {
    data: Vec<EmbeddingsResBodyEmbedding>,
}

#[derive(Deserialize)]
struct EmbeddingsResBodyEmbedding {
    embedding: Vec<f32>,
}

pub fn openai_build_chat_completions_body(data: ChatCompletionsData, model: &Model) -> Value {
    let ChatCompletionsData {
        messages,
        temperature,
        top_p,
        reasoning_effort,
        functions,
        stream,
        prompt_cache_ttl: _,
        structured_output,
        cache_leading_user_block: _,
        history_uses_default_ttl: _,
        forbid_tool_calls,
    } = data;

    let messages_len = messages.len();
    // A model that refuses any user message after tool messages gets no
    // trailing user message at all: it loses the round's images and sees the
    // mid-turn text only in the tool output's notification copy.
    let user_after_tool = model.accepts_user_after_tool();
    let messages: Vec<Value> =
        messages
            .into_iter()
            .enumerate()
            .flat_map(|(i, message)| {
                let Message { role, content } = message;
                match content {
                    MessageContent::ToolCalls(MessageContentToolCalls {
                        tool_results,
                        text,
                        sequence,
                        ..
                    }) => {
                        // Empty tool_results (reachable via deserialized sessions) must not emit empty tool_calls.
                        if tool_results.is_empty() {
                            vec![]
                        } else if !sequence {
                            let tool_calls: Vec<_> = tool_results
                                .iter()
                                .map(|tool_result| {
                                    json!({
                                        "id": tool_result.call.id,
                                        "type": "function",
                                        "function": {
                                            "name": tool_result.call.name,
                                            "arguments": tool_result.call.arguments.to_string(),
                                        },
                                    })
                                })
                                .collect();
                            let mut assistant_message =
                                json!({ "role": MessageRole::Assistant, "tool_calls": tool_calls });
                            if !text.is_empty() {
                                assistant_message["content"] = strip_think_tag(&text).into();
                            }
                            let mut messages = vec![assistant_message];
                            let images_message = if user_after_tool {
                                let user_text = tool_results
                                    .iter()
                                    .filter_map(ToolResult::user_turn_text)
                                    .collect::<Vec<_>>()
                                    .join("\n\n");
                                openai_chat_tool_images_message(
                                    &tool_results,
                                    Some(user_text).filter(|text| !text.is_empty()),
                                )
                            } else {
                                log_dropped_user_turn(model, &tool_results);
                                None
                            };
                            for tool_result in tool_results {
                                messages.push(json!({
                                    "role": "tool",
                                    "content": openai_chat_tool_content(&tool_result, user_after_tool),
                                    "tool_call_id": tool_result.call.id,
                                }));
                            }
                            messages.extend(images_message);
                            messages
                        } else {
                            tool_results.into_iter().enumerate().flat_map(|(index, tool_result)| {
                            let round_text = if index == 0 && !text.is_empty() {
                                Some(text.clone())
                            } else {
                                tool_result.text.clone()
                            };
                            let mut assistant_message = json!({
                                "role": MessageRole::Assistant,
                                "tool_calls": [
                                    {
                                        "id": tool_result.call.id,
                                        "type": "function",
                                        "function": {
                                            "name": tool_result.call.name,
                                            "arguments": tool_result.call.arguments.to_string(),
                                        },
                                    }
                                ]
                            });
                            if let Some(round_text) = round_text {
                                assistant_message["content"] = strip_think_tag(&round_text).into();
                            }
                            let images_message = if user_after_tool {
                                openai_chat_tool_images_message(
                                    std::slice::from_ref(&tool_result),
                                    tool_result.user_turn_text(),
                                )
                            } else {
                                log_dropped_user_turn(model, std::slice::from_ref(&tool_result));
                                None
                            };
                            let mut messages = vec![
                                assistant_message,
                                json!({
                                    "role": "tool",
                                    "content": openai_chat_tool_content(&tool_result, user_after_tool),
                                    "tool_call_id": tool_result.call.id,
                                })
                            ];
                            messages.extend(images_message);
                            messages
                        }).collect()
                        }
                    }
                    MessageContent::Text(text) if role.is_assistant() && i != messages_len - 1 => {
                        vec![json!({ "role": role, "content": strip_think_tag(&text) }
                        )]
                    }
                    _ => vec![json!({ "role": role, "content": content })],
                }
            })
            .collect();

    let mut body = json!({
        "model": &model.real_name(),
        "messages": messages,
    });

    if let Some(v) = model.max_tokens_param() {
        if model
            .patch()
            .and_then(|v| v.get("body").and_then(|v| v.get("max_tokens")))
            == Some(&Value::Null)
        {
            body["max_completion_tokens"] = v.into();
        } else {
            body["max_tokens"] = v.into();
        }
    }
    if let Some(v) = temperature {
        body["temperature"] = v.into();
    }
    if let Some(v) = top_p {
        body["top_p"] = v.into();
    }
    if let Some(v) = reasoning_effort {
        body["reasoning_effort"] = v.into();
    }
    if stream {
        body["stream"] = true.into();
    }
    if let Some(functions) = functions {
        body["tools"] = functions
            .iter()
            .map(|v| {
                json!({
                    "type": "function",
                    "function": v,
                })
            })
            .collect();
    }
    if forbid_tool_calls {
        body["tool_choice"] = "none".into();
    }
    if let Some(StructuredOutputSpec { name, schema }) = structured_output {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {
                "name": name,
                "schema": convert_schema(&schema, SchemaDialect::OpenAiStrict),
                "strict": true,
            },
        });
    }
    body
}

/// Asks a streaming Chat Completions request for the trailing usage chunk.
/// Callers apply this after the shared builder and only for endpoints that
/// accept `stream_options`.
pub fn openai_request_stream_usage(body: &mut Value, stream: bool) {
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
}

// With no trailing user message to carry them, a result's images are
// replaced by a note in its text-only tool content.
fn openai_chat_tool_content(tool_result: &ToolResult, user_after_tool: bool) -> String {
    let output = tool_result.output.to_string();
    match dropped_images_note(tool_result).filter(|_| !user_after_tool) {
        Some(note) => format!("{output}\n\n{note}"),
        None => output,
    }
}

// Chat `role: tool` content is text-only, so a round's images travel in one
// user message placed after its tool messages. The user's mid-turn text is
// that message's last part, so the round never gets two user messages.
fn openai_chat_tool_images_message(
    tool_results: &[ToolResult],
    user_text: Option<String>,
) -> Option<Value> {
    let mut parts: Vec<Value> = tool_results
        .iter()
        .flat_map(|tool_result| {
            let call = format!(
                "{} ({})",
                tool_result.call.id.as_deref().unwrap_or_default(),
                tool_result.call.name,
            );
            tool_result
                .labeled_attachments(&call)
                .flat_map(|(label, attachment)| {
                    [
                        json!({ "type": "text", "text": label }),
                        json!({
                            "type": "image_url",
                            "image_url": { "url": attachment.to_data_url() },
                        }),
                    ]
                })
                .collect::<Vec<_>>()
        })
        .collect();
    parts.extend(user_text.map(|text| json!({ "type": "text", "text": text })));
    if parts.is_empty() {
        None
    } else {
        Some(json!({ "role": MessageRole::User, "content": parts }))
    }
}

fn openai_responses_tool_output(tool_result: &ToolResult) -> Value {
    let text = tool_result.output.to_string();
    if tool_result.attachments.is_empty() {
        return text.into();
    }
    let mut parts = vec![json!({ "type": "input_text", "text": text })];
    for (label, attachment) in tool_result.user_labeled_attachments() {
        if let Some(label) = label {
            parts.push(json!({ "type": "input_text", "text": label }));
        }
        parts.push(json!({ "type": "input_image", "image_url": attachment.to_data_url() }));
    }
    Value::Array(parts)
}

pub fn openai_build_embeddings_body(data: &EmbeddingsData, model: &Model) -> Value {
    json!({
        "input": data.texts,
        "model": model.real_name()
    })
}

pub fn openai_extract_chat_completions(data: &Value) -> Result<ChatCompletionsOutput> {
    let text = data["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();

    let reasoning = data["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .or_else(|| data["choices"][0]["message"]["reasoning"].as_str())
        .unwrap_or_default()
        .trim();

    let mut tool_calls = vec![];
    if let Some(calls) = data["choices"][0]["message"]["tool_calls"].as_array() {
        for call in calls {
            if let (Some(name), Some(arguments), Some(id)) = (
                call["function"]["name"].as_str(),
                call["function"]["arguments"].as_str(),
                call["id"].as_str(),
            ) {
                let arguments: Value = arguments.parse().with_context(|| {
                    format!("Tool call '{name}' has non-JSON arguments '{arguments}'")
                })?;
                tool_calls.push(ToolCall::new(
                    name.to_string(),
                    arguments,
                    Some(id.to_string()),
                ));
            }
        }
    };

    if text.is_empty() && tool_calls.is_empty() {
        bail!("Invalid response data: {data}");
    }
    let text = if !reasoning.is_empty() {
        format!("<think>\n{reasoning}\n</think>\n\n{text}")
    } else {
        text.to_string()
    };
    let output = ChatCompletionsOutput {
        text,
        tool_calls,
        usage: openai_parse_chat_usage(&data["usage"]),
        ..Default::default()
    };
    Ok(output)
}

/// A chat-completions `usage` object: a server sends it on a non-streamed
/// reply and, when it reports usage on a stream at all, on a late chunk.
/// `prompt_tokens` covers the whole prompt, including cached reads and cache
/// writes, so both are subtracted to keep the buckets disjoint. An empty
/// object is no usage.
fn openai_parse_chat_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"].as_u64();
    let cache_write_tokens = usage["prompt_tokens_details"]["cache_write_tokens"].as_u64();
    let usage = TokenUsage {
        input_tokens: usage["prompt_tokens"].as_u64().map(|v| {
            v.saturating_sub(cached_tokens.unwrap_or(0))
                .saturating_sub(cache_write_tokens.unwrap_or(0))
        }),
        output_tokens: usage["completion_tokens"].as_u64(),
        cache_creation_input_tokens: cache_write_tokens.filter(|&n| n > 0),
        cache_read_input_tokens: cached_tokens.filter(|&n| n > 0),
        cache_creation_1h_input_tokens: None,
    };
    (!usage.is_empty()).then_some(usage)
}

fn normalize_function_id(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn openai_build_responses_body(data: ChatCompletionsData, model: &Model) -> Value {
    let ChatCompletionsData {
        messages,
        temperature,
        top_p,
        reasoning_effort,
        functions,
        stream,
        prompt_cache_ttl: _,
        structured_output,
        cache_leading_user_block: _,
        history_uses_default_ttl: _,
        forbid_tool_calls,
    } = data;

    let messages_len = messages.len();
    let user_after_tool = model.accepts_user_after_tool();
    let input: Vec<Value> = messages
        .into_iter()
        .enumerate()
        .flat_map(|(i, message)| {
            let Message { role, content } = message;
            match content {
                MessageContent::ToolCalls(MessageContentToolCalls {
                    tool_results,
                    text,
                    ..
                }) => tool_results
                    .into_iter()
                    .enumerate()
                    .flat_map(|(index, tool_result)| {
                        let round_text = if index == 0 && !text.is_empty() {
                            Some(text.clone())
                        } else {
                            tool_result.text.clone()
                        };
                        let mut items = vec![];
                        for block in &tool_result.thinking {
                            if let ThinkingBlock::Reasoning {
                                id,
                                summary,
                                encrypted_content,
                            } = block
                            {
                                // Under `store: false` the API 400s on an
                                // id-only reasoning item, which would wedge a
                                // persisted session; it also rejects a null
                                // summary, so normalize it to an empty array.
                                if encrypted_content.is_none() {
                                    debug!("dropping reasoning item '{id}': no encrypted_content");
                                    continue;
                                }
                                let mut item = json!(block);
                                if summary.is_null() {
                                    item["summary"] = json!([]);
                                }
                                items.push(item);
                            }
                        }
                        if let Some(round_text) = round_text {
                            items.push(json!({
                                "role": MessageRole::Assistant,
                                "content": strip_think_tag(&round_text),
                            }));
                        }
                        items.push(json!({
                            "type": "function_call",
                            "call_id": tool_result.call.id,
                            "name": tool_result.call.name,
                            "arguments": tool_result.call.arguments.to_string(),
                        }));
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": tool_result.call.id,
                            "output": openai_responses_tool_output(&tool_result),
                        }));
                        if user_after_tool && let Some(text) = tool_result.user_turn_text() {
                            items.push(json!({
                                "role": MessageRole::User,
                                "content": [{ "type": "input_text", "text": text }],
                            }));
                        }
                        items
                    })
                    .collect(),
                MessageContent::Text(text) if role.is_assistant() && i != messages_len - 1 => {
                    vec![json!({ "role": role, "content": strip_think_tag(&text) })]
                }
                MessageContent::Array(list) => {
                    let content: Vec<Value> = list
                        .into_iter()
                        .map(|part| match part {
                            MessageContentPart::Text { text } => {
                                json!({ "type": "input_text", "text": text })
                            }
                            MessageContentPart::ImageUrl {
                                image_url: ImageUrl { url },
                            } => json!({ "type": "input_image", "image_url": url }),
                        })
                        .collect();
                    vec![json!({ "role": role, "content": content })]
                }
                _ => vec![json!({ "role": role, "content": content })],
            }
        })
        .collect();

    let mut body = json!({
        "model": &model.real_name(),
        "input": input,
        "store": false,
        "include": ["reasoning.encrypted_content"],
    });

    if let Some(v) = model.max_tokens_param() {
        body["max_output_tokens"] = v.into();
    }
    if let Some(v) = temperature {
        body["temperature"] = v.into();
    }
    if let Some(v) = top_p {
        body["top_p"] = v.into();
    }
    if let Some(v) = reasoning_effort {
        body["reasoning"] = json!({ "effort": v });
    }
    if stream {
        body["stream"] = true.into();
    }
    if let Some(functions) = functions {
        body["tools"] = functions
            .iter()
            .map(|v| {
                let mut tool = serde_json::to_value(v).unwrap_or_default();
                tool["type"] = "function".into();
                tool["strict"] = false.into();
                tool
            })
            .collect();
    }
    if forbid_tool_calls {
        body["tool_choice"] = "none".into();
    }
    if let Some(StructuredOutputSpec { name, schema }) = structured_output {
        body["text"]["format"] = json!({
            "type": "json_schema",
            "name": name,
            "schema": convert_schema(&schema, SchemaDialect::OpenAiStrict),
            "strict": true,
        });
    }
    body
}

pub async fn openai_responses_chat_completions(
    builder: RequestBuilder,
    _model: &Model,
) -> Result<ChatCompletionsOutput> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;

    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }

    debug!("non-stream-data: {data}");
    openai_extract_responses(&data)
}

pub fn openai_extract_responses(data: &Value) -> Result<ChatCompletionsOutput> {
    let mut text = String::new();
    let mut tool_calls = vec![];
    let mut thinking = vec![];

    if let Some(output) = data["output"].as_array() {
        for item in output {
            match item["type"].as_str() {
                Some("message") => {
                    if let Some(content) = item["content"].as_array() {
                        for part in content {
                            if part["type"].as_str() == Some("output_text")
                                && let Some(t) = part["text"].as_str()
                            {
                                text.push_str(t);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    if let (Some(name), Some(arguments_str), Some(call_id)) = (
                        item["name"].as_str(),
                        item["arguments"].as_str(),
                        item["call_id"].as_str(),
                    ) {
                        let arguments: Value = arguments_str.parse().with_context(|| {
                            format!("Tool call '{name}' has non-JSON arguments '{arguments_str}'")
                        })?;
                        tool_calls.push(ToolCall::new(
                            name.to_string(),
                            arguments,
                            Some(call_id.to_string()),
                        ));
                    }
                }
                Some("reasoning") => {
                    if let Some(block) = reasoning_thinking_block(item) {
                        thinking.push(block);
                    }
                }
                _ => {}
            }
        }
    }

    if text.is_empty() && tool_calls.is_empty() {
        if data["status"].as_str() == Some("incomplete") {
            match data["incomplete_details"]["reason"].as_str() {
                Some(reason) => bail!("The response was cut off: {reason}"),
                None => bail!("The response was cut off: {data}"),
            }
        }
        bail!("Invalid response data: {data}");
    }
    Ok(ChatCompletionsOutput {
        text,
        tool_calls,
        thinking,
        usage: openai_parse_responses_usage(&data["usage"]),
        refusal: None,
        ..Default::default()
    })
}

/// Captures a Responses reasoning item verbatim (summary included) so it can
/// be replayed in later tool-loop rounds; `store: false` makes the replayed
/// `encrypted_content` the model's only access to its prior reasoning.
fn reasoning_thinking_block(item: &Value) -> Option<ThinkingBlock> {
    Some(ThinkingBlock::Reasoning {
        id: item["id"].as_str()?.to_string(),
        summary: item["summary"].clone(),
        encrypted_content: item["encrypted_content"].as_str().map(|v| v.to_string()),
    })
}

/// OpenAI reports cached input under `input_tokens_details` and has no
/// cache-creation concept, so that field stays `None`. The reported
/// `input_tokens` total already includes cached reads, so cached tokens are
/// subtracted here to keep the buckets disjoint like other providers.
fn openai_parse_responses_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }

    let cached_tokens = usage["input_tokens_details"]["cached_tokens"].as_u64();
    let usage = TokenUsage {
        input_tokens: usage["input_tokens"]
            .as_u64()
            .map(|v| v.saturating_sub(cached_tokens.unwrap_or(0))),
        output_tokens: usage["output_tokens"].as_u64(),
        cache_creation_input_tokens: None,
        cache_read_input_tokens: cached_tokens.filter(|&n| n > 0),
        cache_creation_1h_input_tokens: None,
    };
    (!usage.is_empty()).then_some(usage)
}

pub async fn openai_responses_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
) -> Result<()> {
    let handle = |message: SseMessage| -> Result<bool> {
        if message.data == "[DONE]" {
            return Ok(true);
        }
        let data: Value = serde_json::from_str(&message.data)?;
        debug!("stream-data: {data}");
        openai_responses_handle_event(&data, handler)
    };

    sse_stream(builder, handle).await
}

fn openai_responses_handle_event(data: &Value, handler: &mut SseHandler) -> Result<bool> {
    match data["type"].as_str() {
        // The phase opened here closes when the reasoning item is done,
        // and again at the first text delta or finished function call,
        // so a reasoning item the server never finished still closes
        // before whatever follows it.
        Some("response.output_item.added") => {
            if data["item"]["type"].as_str() == Some("reasoning") {
                handler.thinking_started();
            }
        }
        Some("response.output_text.delta") => {
            handler.thinking_stopped();
            if let Some(delta) = data["delta"].as_str().filter(|v| !v.is_empty()) {
                handler.text(delta)?;
            }
        }
        Some("response.output_item.done") => {
            let item = &data["item"];
            match item["type"].as_str() {
                Some("function_call") => {
                    handler.thinking_stopped();
                    if let (Some(name), Some(arguments_str), Some(call_id)) = (
                        item["name"].as_str(),
                        item["arguments"].as_str(),
                        item["call_id"].as_str(),
                    ) {
                        let arguments: Value = arguments_str.parse().with_context(|| {
                            format!("Tool call '{name}' has non-JSON arguments '{arguments_str}'")
                        })?;
                        handler.tool_call(ToolCall::new(
                            name.to_string(),
                            arguments,
                            Some(call_id.to_string()),
                        ))?;
                    }
                }
                Some("reasoning") => {
                    if let Some(block) = reasoning_thinking_block(item) {
                        handler.thinking_block(block);
                    }
                    handler.thinking_stopped();
                }
                _ => {}
            }
        }
        Some("response.completed") => {
            if let Some(usage) = openai_parse_responses_usage(&data["response"]["usage"]) {
                debug!("token-usage: {usage:?}");
                handler.usage(usage);
            }
            return Ok(true);
        }
        Some("response.failed") => match data["response"]["error"]["message"].as_str() {
            Some(message) => bail!("Response failed: {message}"),
            None => bail!("Response failed: {data}"),
        },
        Some("response.incomplete") => {
            // Truncated turns are the most expensive ones; record their
            // billed usage before deciding how to surface the truncation.
            if let Some(usage) = openai_parse_responses_usage(&data["response"]["usage"]) {
                debug!("token-usage: {usage:?}");
                handler.usage(usage);
            }
            // Parity with the non-streaming path (`openai_extract_responses`):
            // partial text or tool calls are returned rather than discarded
            // by a hard error; only an empty truncated response bails.
            if handler.has_received_visible_output() {
                debug!(
                    "response truncated ({}); keeping partial output",
                    data["response"]["incomplete_details"]["reason"]
                );
                return Ok(true);
            }
            match data["response"]["incomplete_details"]["reason"].as_str() {
                Some(reason) => bail!("The response was cut off: {reason}"),
                None => bail!("The response was cut off: {data}"),
            }
        }
        Some("error") => match data["message"].as_str() {
            Some(message) => bail!("Stream error: {message}"),
            None => bail!("Stream error: {data}"),
        },
        _ => {}
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::access_token::set_access_token;
    use crate::config::AppConfig;
    use crate::function::{FunctionDeclaration, ImageAttachment, ToolResult};
    use chrono::Utc;
    use std::sync::Arc;

    #[test]
    fn embeddings_parse_reported_usage() {
        let resp = parse_openai_embeddings(json!({
            "data": [{ "embedding": [0.5, 1.0] }],
            "usage": { "prompt_tokens": 7, "total_tokens": 9 },
        }))
        .unwrap();
        assert_eq!(resp.vectors, vec![vec![0.5, 1.0]]);
        assert_eq!(resp.usage.unwrap().input_tokens, Some(7));

        let total_only = parse_openai_embeddings(json!({
            "data": [{ "embedding": [0.5] }],
            "usage": { "total_tokens": 9 },
        }))
        .unwrap();
        assert_eq!(total_only.usage.unwrap().input_tokens, Some(9));

        let unreported = parse_openai_embeddings(json!({ "data": [{ "embedding": [0.5] }] }))
            .unwrap();
        assert_eq!(unreported.usage, None);
    }

    #[test]
    fn chat_interleaved_user_parts_keep_their_order() {
        let body = openai_build_chat_completions_body(
            interleaved_user_data(),
            &Model::new("openai", "gpt-test"),
        );

        assert_eq!(
            body["messages"][0]["content"],
            json!([
                { "type": "text", "text": "before" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,QQ==" } },
                { "type": "text", "text": "after" },
                { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,Qg==" } },
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn responses_interleaved_user_parts_keep_their_order() {
        let body =
            openai_build_responses_body(interleaved_user_data(), &Model::new("openai", "gpt-test"));

        assert_eq!(
            body["input"][0]["content"],
            json!([
                { "type": "input_text", "text": "before" },
                { "type": "input_image", "image_url": "data:image/png;base64,QQ==" },
                { "type": "input_text", "text": "after" },
                { "type": "input_image", "image_url": "data:image/jpeg;base64,Qg==" },
            ]),
            "body: {body}"
        );
    }

    fn build_body(sequence: bool) -> Value {
        let data = ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::User, MessageContent::Text("hello".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::ToolCalls(MessageContentToolCalls {
                        tool_results: vec![],
                        text: "leftover text".to_string(),
                        sequence,
                        round_starts: vec![],
                    }),
                ),
            ],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: None,
            stream: false,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        };
        openai_build_chat_completions_body(data, &Model::new("openai", "gpt-test"))
    }

    #[test]
    fn non_sequence_empty_tool_results_emits_no_messages() {
        let body = build_body(false);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    #[test]
    fn sequence_empty_tool_results_emits_no_messages() {
        let body = build_body(true);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    fn png(source: &str) -> ImageAttachment {
        ImageAttachment {
            source: source.into(),
            mime_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }
    }

    fn chat_tool_result(id: &str, attachments: Vec<ImageAttachment>) -> ToolResult {
        ToolResult::new(
            ToolCall::new("fs_read".into(), json!({"path": "x"}), Some(id.into())),
            json!("ok"),
        )
        .with_attachments(attachments)
    }

    fn build_chat_body(tool_results: Vec<ToolResult>, sequence: bool) -> Value {
        build_chat_body_for(&Model::new("openai", "gpt-test"), tool_results, sequence)
    }

    fn build_chat_body_for(model: &Model, tool_results: Vec<ToolResult>, sequence: bool) -> Value {
        let data = ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::User, MessageContent::Text("hello".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::ToolCalls(MessageContentToolCalls {
                        tool_results,
                        text: String::new(),
                        sequence,
                        round_starts: vec![],
                    }),
                ),
            ],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: None,
            stream: false,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        };
        openai_build_chat_completions_body(data, model)
    }

    fn tool_call_json(id: &str) -> Value {
        json!({
            "id": id,
            "type": "function",
            "function": { "name": "fs_read", "arguments": "{\"path\":\"x\"}" },
        })
    }

    fn tool_message_json(id: &str) -> Value {
        json!({ "role": "tool", "content": "\"ok\"", "tool_call_id": id })
    }

    fn image_message_json(parts: &[(&str, &str)]) -> Value {
        let content: Vec<Value> = parts
            .iter()
            .flat_map(|(id, source)| {
                [
                    json!({
                        "type": "text",
                        "text": format!("Image output from tool call {id} (fs_read): {source}"),
                    }),
                    json!({
                        "type": "image_url",
                        "image_url": { "url": "data:image/png;base64,aGVsbG8=" },
                    }),
                ]
            })
            .collect();
        json!({ "role": "user", "content": content })
    }

    #[test]
    fn chat_non_sequence_without_attachments_keeps_exact_shape() {
        let body = build_chat_body(
            vec![chat_tool_result("call_A", vec![]), chat_tool_result("call_B", vec![])],
            false,
        );

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                {
                    "role": "assistant",
                    "tool_calls": [tool_call_json("call_A"), tool_call_json("call_B")],
                },
                tool_message_json("call_A"),
                tool_message_json("call_B"),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_sequence_without_attachments_keeps_exact_shape() {
        let body = build_chat_body(
            vec![chat_tool_result("call_A", vec![]), chat_tool_result("call_B", vec![])],
            true,
        );

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                tool_message_json("call_A"),
                { "role": "assistant", "tool_calls": [tool_call_json("call_B")] },
                tool_message_json("call_B"),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_non_sequence_puts_images_in_one_user_message_after_tool_messages() {
        let body = build_chat_body(
            vec![
                chat_tool_result("call_A", vec![]),
                chat_tool_result("call_B", vec![png("/tmp/b.png")]),
            ],
            false,
        );

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                {
                    "role": "assistant",
                    "tool_calls": [tool_call_json("call_A"), tool_call_json("call_B")],
                },
                tool_message_json("call_A"),
                tool_message_json("call_B"),
                image_message_json(&[("call_B", "/tmp/b.png")]),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_sequence_puts_images_after_their_tool_message() {
        let body = build_chat_body(
            vec![
                chat_tool_result("call_A", vec![]),
                chat_tool_result("call_B", vec![png("/tmp/b.png")]),
            ],
            true,
        );

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                tool_message_json("call_A"),
                { "role": "assistant", "tool_calls": [tool_call_json("call_B")] },
                tool_message_json("call_B"),
                image_message_json(&[("call_B", "/tmp/b.png")]),
            ]),
            "body: {body}"
        );
    }

    /// Chat carries a mid-turn line's images, which ride on the tool
    /// result that handed the line over, in the user message after the
    /// round's tool messages, after the tool's own and labeled as the
    /// user's.
    #[test]
    fn chat_puts_a_mid_turn_lines_images_after_the_rounds_tool_messages() {
        let mut result =
            chat_tool_result("call_A", vec![png("/tmp/tool.png"), png("/tmp/shot.png")]);
        result.user_messages = vec!["see [Image #1]".into()];
        result.user_images = vec!["/tmp/shot.png".into()];
        result.user_message_images = vec![vec!["/tmp/shot.png".into()]];
        let user_text = result.user_turn_text().unwrap();
        let body = build_chat_body(vec![result], false);

        let mut images =
            image_message_json(&[("call_A", "/tmp/tool.png"), ("call_A", "/tmp/shot.png")]);
        images["content"][2]["text"] = json!("Image #1 from the user's message sent mid-turn");
        images["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "type": "text", "text": user_text }));
        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                tool_message_json("call_A"),
                images,
            ]),
            "body: {body}"
        );
    }

    fn chat_user_message_result(id: &str, message: &str) -> ToolResult {
        let mut result = chat_tool_result(id, vec![]);
        result.user_messages = vec![message.into()];
        result
    }

    #[test]
    fn chat_non_sequence_sends_user_turn_text_after_the_tool_messages() {
        let result = chat_user_message_result("call_A", "hi");
        let user_text = result.user_turn_text().unwrap();
        let body = build_chat_body(vec![result], false);

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                tool_message_json("call_A"),
                { "role": "user", "content": [{ "type": "text", "text": user_text }] },
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_sequence_sends_user_turn_text_after_its_tool_message() {
        let first = chat_user_message_result("call_A", "hi");
        let user_text = first.user_turn_text().unwrap();
        let body = build_chat_body(vec![first, chat_tool_result("call_B", vec![])], true);

        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                tool_message_json("call_A"),
                { "role": "user", "content": [{ "type": "text", "text": user_text }] },
                { "role": "assistant", "tool_calls": [tool_call_json("call_B")] },
                tool_message_json("call_B"),
            ]),
            "body: {body}"
        );
    }

    /// Matches the instruction `merge_system_channel` gives such a model:
    /// its images may not have been sent. The tool message notes how many.
    #[test]
    fn chat_mistral_model_gets_no_trailing_user_message() {
        for model in [
            Model::new("openrouter", "mistralai/mistral-large"),
            Model::new("mistral", "deepseek-v3"),
            Model::refusing_user_after_tool("openai", "gpt-test"),
        ] {
            let mut result = chat_tool_result("call_A", vec![png("/tmp/shot.png")]);
            result.user_messages = vec!["see [Image #1]".into()];
            result.user_images = vec!["/tmp/shot.png".into()];
            result.user_message_images = vec![vec!["/tmp/shot.png".into()]];
            let body = build_chat_body_for(&model, vec![result], false);

            let mut tool_message = tool_message_json("call_A");
            tool_message["content"] = json!(
                "\"ok\"\n\n[1 image(s) from this tool result could not be sent to this model.]"
            );
            assert_eq!(
                body["messages"],
                json!([
                    { "role": "user", "content": "hello" },
                    { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                    tool_message,
                ]),
                "{}: {body}",
                model.id()
            );
        }
    }

    #[test]
    fn chat_sequence_mistral_model_gets_no_trailing_user_message() {
        let first = chat_tool_result("call_A", vec![png("/tmp/a.png"), png("/tmp/a2.png")]);
        let second = chat_user_message_result("call_B", "hi").with_attachments(vec![png("/tmp/b.png")]);
        let third = chat_tool_result("call_C", vec![]);
        let body = build_chat_body_for(
            &Model::new("mistral", "codestral-2501"),
            vec![first, second, third],
            true,
        );

        let noted = |id: &str, images: usize| {
            let mut message = tool_message_json(id);
            message["content"] = json!(format!(
                "\"ok\"\n\n[{images} image(s) from this tool result could not be sent to this model.]"
            ));
            message
        };
        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": "hello" },
                { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                noted("call_A", 2),
                { "role": "assistant", "tool_calls": [tool_call_json("call_B")] },
                noted("call_B", 1),
                { "role": "assistant", "tool_calls": [tool_call_json("call_C")] },
                tool_message_json("call_C"),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_notes_no_dropped_images_for_a_model_that_accepts_the_trailing_message() {
        for sequence in [false, true] {
            let result = chat_tool_result("call_A", vec![png("/tmp/a.png")]);
            let body = build_chat_body_for(
                &Model::new("openai-compatible", "pixtral-12b"),
                vec![result],
                sequence,
            );

            assert_eq!(
                body["messages"],
                json!([
                    { "role": "user", "content": "hello" },
                    { "role": "assistant", "tool_calls": [tool_call_json("call_A")] },
                    tool_message_json("call_A"),
                    image_message_json(&[("call_A", "/tmp/a.png")]),
                ]),
                "sequence {sequence}: {body}"
            );
        }
    }

    #[test]
    fn chat_images_keep_result_and_attachment_order() {
        let body = build_chat_body(
            vec![
                chat_tool_result("call_A", vec![png("/tmp/a1.png"), png("/tmp/a2.png")]),
                chat_tool_result("call_B", vec![png("/tmp/b.png")]),
            ],
            false,
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5, "body: {body}");
        assert_eq!(
            messages[4],
            image_message_json(&[
                ("call_A", "/tmp/a1.png"),
                ("call_A", "/tmp/a2.png"),
                ("call_B", "/tmp/b.png"),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn chat_images_omitted_result_serializes_as_plain_text() {
        let mut result = chat_tool_result("call_A", vec![]);
        result.output = json!({ "result": "ok", "images_omitted": "model has no vision" });

        let body = build_chat_body(vec![result], false);

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "body: {body}");
        assert_eq!(messages[2]["role"], "tool", "body: {body}");
        assert!(messages[2]["content"].is_string(), "body: {body}");
    }

    fn reasoning_block(id: &str) -> ThinkingBlock {
        ThinkingBlock::Reasoning {
            id: id.to_string(),
            summary: json!([{ "type": "summary_text", "text": "thinking" }]),
            encrypted_content: Some("enc123".to_string()),
        }
    }

    fn responses_tool_result(
        id: &str,
        text: Option<&str>,
        thinking: Vec<ThinkingBlock>,
    ) -> ToolResult {
        ToolResult {
            call: ToolCall::new("fs_read".into(), json!({"path": "x"}), Some(id.into())),
            output: json!("ok"),
            text: text.map(|t| t.to_string()),
            thinking,
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        }
    }

    fn build_responses_body(
        tool_results: Vec<ToolResult>,
        functions: Option<Vec<FunctionDeclaration>>,
    ) -> Value {
        build_responses_body_for(&Model::new("openai", "gpt-test"), tool_results, functions)
    }

    #[test]
    fn a_text_only_request_sends_tool_choice_none_with_the_tools() {
        let model = Model::new("openai", "gpt-test");

        let chat = openai_build_chat_completions_body(tools_data(true), &model);
        assert_eq!(chat["tool_choice"], "none", "body: {chat}");
        assert!(chat["tools"].is_array(), "body: {chat}");
        let responses = openai_build_responses_body(tools_data(true), &model);
        assert_eq!(responses["tool_choice"], "none", "body: {responses}");
        assert!(responses["tools"].is_array(), "body: {responses}");

        let chat = openai_build_chat_completions_body(tools_data(false), &model);
        assert!(chat.get("tool_choice").is_none(), "body: {chat}");
        let responses = openai_build_responses_body(tools_data(false), &model);
        assert!(responses.get("tool_choice").is_none(), "body: {responses}");
    }

    #[test]
    fn an_expanded_forced_reply_follows_its_tool_messages_in_chat() {
        let mut asked = responses_tool_result("call_A", None, vec![]);
        asked.user_messages = vec!["status?".into()];
        asked.forced_reply = Some("Working on it.".into());
        let mut messages = vec![
            Message::new(MessageRole::User, MessageContent::Text("hello".into())),
            Message::new(
                MessageRole::Assistant,
                MessageContent::ToolCalls(MessageContentToolCalls {
                    tool_results: vec![asked, responses_tool_result("call_B", None, vec![])],
                    text: String::new(),
                    sequence: true,
                    round_starts: vec![1],
                }),
            ),
        ];
        crate::client::expand_forced_replies(&mut messages);
        let data = ChatCompletionsData {
            messages,
            ..tools_data(false)
        };

        let body = openai_build_chat_completions_body(data, &Model::new("openai", "gpt-test"));

        let shape: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let role = m["role"].as_str().unwrap().to_string();
                let tag = match role.as_str() {
                    "tool" => m["tool_call_id"].as_str().unwrap().to_string(),
                    "assistant" if m.get("tool_calls").is_some() => {
                        m["tool_calls"][0]["id"].as_str().unwrap().to_string()
                    }
                    _ => m["content"].to_string(),
                };
                (role, tag)
            })
            .collect();
        let roles: Vec<_> = shape.iter().map(|(role, _)| role.as_str()).collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "tool", "user", "assistant", "user", "assistant", "tool"],
            "body: {body}"
        );
        assert_eq!(shape[2].1, "call_A");
        assert!(shape[3].1.contains("status?"), "body: {body}");
        assert!(shape[4].1.contains("Working on it."), "body: {body}");
        assert!(shape[5].1.contains("Continue the task"), "body: {body}");
        assert_eq!(shape[7].1, "call_B");
    }

    fn build_responses_body_for(
        model: &Model,
        tool_results: Vec<ToolResult>,
        functions: Option<Vec<FunctionDeclaration>>,
    ) -> Value {
        let data = ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::User, MessageContent::Text("hello".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::ToolCalls(MessageContentToolCalls {
                        tool_results,
                        text: "first round".to_string(),
                        sequence: false,
                        round_starts: vec![],
                    }),
                ),
            ],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions,
            stream: false,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        };
        openai_build_responses_body(data, model)
    }

    #[test]
    fn responses_body_sets_include_and_strict_false() {
        let functions = vec![
            FunctionDeclaration {
                name: "a".to_string(),
                description: "a description".to_string(),
                parameters: Default::default(),
                agent: false,
            },
            FunctionDeclaration {
                name: "b".to_string(),
                description: "b description".to_string(),
                parameters: Default::default(),
                agent: false,
            },
        ];
        let body = build_responses_body(vec![], Some(functions));

        assert_eq!(
            body["include"],
            json!(["reasoning.encrypted_content"]),
            "body: {body}"
        );
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2, "body: {body}");
        for tool in tools {
            assert_eq!(tool["strict"], json!(false), "body: {body}");
        }
    }

    #[test]
    fn responses_replay_orders_reasoning_first_per_round() {
        let body = build_responses_body(
            vec![
                responses_tool_result("call_A", None, vec![reasoning_block("rs_1")]),
                responses_tool_result("call_B", Some("round two"), vec![reasoning_block("rs_2")]),
            ],
            None,
        );

        let input = body["input"].as_array().unwrap();
        let types: Vec<_> = input
            .iter()
            .map(|item| item["type"].as_str().unwrap_or("text"))
            .collect();
        assert_eq!(
            types,
            [
                "text",
                "reasoning",
                "text",
                "function_call",
                "function_call_output",
                "reasoning",
                "text",
                "function_call",
                "function_call_output",
            ],
            "body: {body}"
        );
        assert_eq!(input[1]["id"], "rs_1", "body: {body}");
        assert_eq!(input[1]["encrypted_content"], "enc123", "body: {body}");
        assert_eq!(input[2]["content"], "first round", "body: {body}");
        assert_eq!(input[3]["call_id"], "call_A", "body: {body}");
        assert_eq!(input[5]["id"], "rs_2", "body: {body}");
        assert_eq!(input[6]["content"], "round two", "body: {body}");
        assert_eq!(input[7]["call_id"], "call_B", "body: {body}");
    }

    #[test]
    fn responses_tool_output_with_image_is_input_array() {
        let result = responses_tool_result("call_A", None, vec![])
            .with_attachments(vec![png("/tmp/a.png")]);

        let body = build_responses_body(vec![result], None);

        let input = body["input"].as_array().unwrap();
        let output = &input[3]["output"];
        assert_eq!(input[3]["type"], "function_call_output", "body: {body}");
        assert_eq!(
            *output,
            json!([
                { "type": "input_text", "text": "\"ok\"" },
                { "type": "input_image", "image_url": "data:image/png;base64,aGVsbG8=" },
            ]),
            "body: {body}"
        );
        assert!(output[1]["image_url"].is_string(), "body: {body}");
    }

    /// Responses carries a mid-turn line's image inline in the output of
    /// the tool call that handed the line over, after the tool's own and
    /// after a text part naming it as the user's. The tool's own image
    /// keeps its unlabeled shape.
    #[test]
    fn responses_carries_a_mid_turn_lines_image_in_its_tool_output() {
        let user_image = ImageAttachment {
            data: "dXNlcg==".into(),
            ..png("/tmp/a.png")
        };
        let mut result = responses_tool_result("call_A", None, vec![])
            .with_attachments(vec![png("/tmp/tool.png"), user_image]);
        result.user_messages = vec!["see [Image #1]".into()];
        result.user_images = vec!["/tmp/a.png".into()];
        result.user_message_images = vec![vec!["/tmp/a.png".into()]];

        let body = build_responses_body(vec![result], None);

        let input = body["input"].as_array().unwrap();
        assert_eq!(input[3]["type"], "function_call_output", "body: {body}");
        assert_eq!(
            input[3]["output"],
            json!([
                { "type": "input_text", "text": "\"ok\"" },
                { "type": "input_image", "image_url": "data:image/png;base64,aGVsbG8=" },
                { "type": "input_text", "text": "Image #1 from the user's message sent mid-turn" },
                { "type": "input_image", "image_url": "data:image/png;base64,dXNlcg==" },
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn responses_tool_output_without_image_is_string() {
        let body = build_responses_body(vec![responses_tool_result("call_A", None, vec![])], None);

        let input = body["input"].as_array().unwrap();
        assert_eq!(input[3]["type"], "function_call_output", "body: {body}");
        assert_eq!(input[3]["output"], json!("\"ok\""), "body: {body}");
    }

    #[test]
    fn responses_sends_user_turn_text_after_its_function_call_output() {
        let mut result = responses_tool_result("call_A", None, vec![]);
        result.user_messages = vec!["hi".into()];
        let user_text = result.user_turn_text().unwrap();
        let body = build_responses_body(vec![result], None);

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 5, "body: {body}");
        assert_eq!(input[3]["type"], "function_call_output", "body: {body}");
        assert_eq!(
            input[4],
            json!({ "role": "user", "content": [{ "type": "input_text", "text": user_text }] }),
            "body: {body}"
        );
    }

    #[test]
    fn responses_sends_no_user_turn_text_to_a_model_that_refuses_it() {
        for model in [
            Model::new("openrouter", "mistralai/mistral-large"),
            Model::refusing_user_after_tool("openai", "gpt-test"),
        ] {
            let mut result = responses_tool_result("call_A", None, vec![]);
            result.user_messages = vec!["hi".into()];
            let body = build_responses_body_for(&model, vec![result], None);

            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 4, "body: {body}");
            assert_eq!(input[3]["type"], "function_call_output", "body: {body}");
        }
    }

    #[test]
    fn responses_images_omitted_output_is_string() {
        let mut result = responses_tool_result("call_A", None, vec![]);
        result.output = json!({ "result": "ok", "images_omitted": "model has no vision" });

        let body = build_responses_body(vec![result], None);

        let input = body["input"].as_array().unwrap();
        assert!(input[3]["output"].is_string(), "body: {body}");
    }

    #[test]
    fn responses_user_array_content_uses_input_parts() {
        let data = ChatCompletionsData {
            messages: vec![Message::new(
                MessageRole::User,
                MessageContent::Array(vec![
                    MessageContentPart::Text {
                        text: "hi".to_string(),
                    },
                    MessageContentPart::ImageUrl {
                        image_url: ImageUrl {
                            url: "data:image/png;base64,aGVsbG8=".to_string(),
                        },
                    },
                ]),
            )],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: None,
            stream: false,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        };

        let body = openai_build_responses_body(data, &Model::new("openai", "gpt-test"));

        assert_eq!(
            body["input"],
            json!([{
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "hi" },
                    { "type": "input_image", "image_url": "data:image/png;base64,aGVsbG8=" },
                ],
            }]),
            "body: {body}"
        );
    }

    #[test]
    fn responses_body_skips_anthropic_thinking_blocks() {
        let body = build_responses_body(
            vec![responses_tool_result(
                "call_A",
                None,
                vec![
                    ThinkingBlock::Thinking {
                        thinking: "hmm".to_string(),
                        signature: "sig123".to_string(),
                    },
                    ThinkingBlock::RedactedThinking {
                        data: "b64data".to_string(),
                    },
                ],
            )],
            None,
        );

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4, "body: {body}");
        assert!(
            input.iter().all(|item| !matches!(
                item["type"].as_str(),
                Some("thinking" | "redacted_thinking" | "reasoning")
            )),
            "body: {body}"
        );
    }

    #[test]
    fn responses_replay_skips_reasoning_without_encrypted_content() {
        let body = build_responses_body(
            vec![responses_tool_result(
                "call_A",
                None,
                vec![ThinkingBlock::Reasoning {
                    id: "rs_1".to_string(),
                    summary: json!([]),
                    encrypted_content: None,
                }],
            )],
            None,
        );

        let input = body["input"].as_array().unwrap();
        assert!(
            input.iter().all(|item| item["type"] != "reasoning"),
            "body: {body}"
        );
    }

    #[test]
    fn responses_replay_normalizes_null_summary_to_empty_array() {
        let body = build_responses_body(
            vec![responses_tool_result(
                "call_A",
                None,
                vec![ThinkingBlock::Reasoning {
                    id: "rs_1".to_string(),
                    summary: Value::Null,
                    encrypted_content: Some("enc123".to_string()),
                }],
            )],
            None,
        );

        let input = body["input"].as_array().unwrap();
        let item = input
            .iter()
            .find(|item| item["type"] == "reasoning")
            .unwrap();
        assert_eq!(item["summary"], json!([]), "body: {body}");
    }

    #[test]
    fn extract_responses_captures_reasoning_items() {
        let data = json!({
            "output": [
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{ "type": "summary_text", "text": "thinking" }],
                    "encrypted_content": "enc123",
                },
                { "type": "message", "content": [{ "type": "output_text", "text": "answer" }] },
            ]
        });

        let output = openai_extract_responses(&data).unwrap();

        assert_eq!(output.text, "answer");
        assert_eq!(output.thinking.len(), 1);
        assert_eq!(
            output.thinking[0].readable_text().as_deref(),
            Some("thinking")
        );
        match &output.thinking[0] {
            ThinkingBlock::Reasoning {
                id,
                summary,
                encrypted_content,
            } => {
                assert_eq!(id, "rs_1");
                assert_eq!(
                    summary,
                    &json!([{ "type": "summary_text", "text": "thinking" }])
                );
                assert_eq!(encrypted_content.as_deref(), Some("enc123"));
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn extract_chat_completions_parses_usage() {
        let chat = json!({
            "choices": [{ "message": { "content": "answer" } }],
            "usage": { "prompt_tokens": 50, "completion_tokens": 7 },
        });
        let usage = openai_extract_chat_completions(&chat).unwrap().usage.unwrap();
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.cache_read_input_tokens, None);
        let bare = json!({ "choices": [{ "message": { "content": "answer" } }] });
        assert!(openai_extract_chat_completions(&bare).unwrap().usage.is_none());
        let empty = json!({ "choices": [{ "message": { "content": "answer" } }], "usage": {} });
        assert!(openai_extract_chat_completions(&empty).unwrap().usage.is_none());
    }

    #[test]
    fn extract_responses_parses_usage() {
        let data = json!({
            "output": [
                { "type": "message", "content": [{ "type": "output_text", "text": "answer" }] },
            ],
            "usage": {
                "input_tokens": 100,
                "output_tokens": 20,
                "input_tokens_details": { "cached_tokens": 60 },
            }
        });

        let output = openai_extract_responses(&data).unwrap();

        let usage = output.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(40));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(usage.cache_read_input_tokens, Some(60));

        assert!(openai_parse_responses_usage(&json!({})).is_none());
        let uncached = openai_parse_responses_usage(&json!({
            "input_tokens": 5,
            "output_tokens": 2,
            "input_tokens_details": { "cached_tokens": 0 },
        }))
        .unwrap();
        assert_eq!(uncached.cache_read_input_tokens, None);
    }

    #[test]
    fn extract_responses_usage_without_cached_details_keeps_input_intact() {
        let data = json!({
            "output": [
                { "type": "message", "content": [{ "type": "output_text", "text": "answer" }] },
            ],
            "usage": {
                "input_tokens": 100,
                "output_tokens": 20,
            }
        });

        let output = openai_extract_responses(&data).unwrap();

        let usage = output.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.cache_read_input_tokens, None);
    }

    #[test]
    fn extract_responses_without_usage_leaves_it_none() {
        let data = json!({
            "output": [
                { "type": "message", "content": [{ "type": "output_text", "text": "answer" }] },
            ]
        });

        assert!(openai_extract_responses(&data).unwrap().usage.is_none());
    }

    #[test]
    fn extract_responses_incomplete_status_surfaces_reason() {
        let data = json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" },
            "output": []
        });

        let err = openai_extract_responses(&data).unwrap_err().to_string();

        assert!(
            err.contains("cut off") && err.contains("max_output_tokens"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_responses_incomplete_without_reason_still_bails() {
        let data = json!({ "status": "incomplete", "output": [] });

        let err = openai_extract_responses(&data).unwrap_err().to_string();

        assert!(err.contains("cut off"), "unexpected error: {err}");
    }

    #[test]
    fn responses_stream_delivers_reasoning_block() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "response.output_item.done",
            "item": {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{ "type": "summary_text", "text": "thinking" }],
                "encrypted_content": "enc123",
            }
        });

        let done = openai_responses_handle_event(&event, &mut handler).unwrap();

        assert!(!done);
        let (_, _, thinking, _) = handler.take();
        assert_eq!(thinking.len(), 1);
        assert!(matches!(
            &thinking[0],
            ThinkingBlock::Reasoning { id, encrypted_content, .. }
                if id == "rs_1" && encrypted_content.as_deref() == Some("enc123")
        ));
    }

    #[test]
    fn responses_stream_completed_delivers_usage() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "input_tokens_details": { "cached_tokens": 60 },
                }
            }
        });

        let done = openai_responses_handle_event(&event, &mut handler).unwrap();

        assert!(done);
        let (_, _, _, usage) = handler.take();
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(40));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(usage.cache_read_input_tokens, Some(60));
    }

    #[test]
    fn responses_stream_failed_event_bails_with_message() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "response.failed",
            "response": {
                "error": { "code": "server_error", "message": "The model had an issue" }
            }
        });

        let err = openai_responses_handle_event(&event, &mut handler)
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("The model had an issue"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn responses_stream_error_event_bails_with_message() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "error",
            "code": "rate_limit_exceeded",
            "message": "Rate limit reached",
        });

        let err = openai_responses_handle_event(&event, &mut handler)
            .unwrap_err()
            .to_string();

        assert!(err.contains("Rate limit reached"), "unexpected error: {err}");
    }

    #[test]
    fn responses_stream_incomplete_event_bails_with_reason() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "response.incomplete",
            "response": {
                "incomplete_details": { "reason": "max_output_tokens" }
            }
        });

        let err = openai_responses_handle_event(&event, &mut handler)
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("The response was cut off: max_output_tokens"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn responses_stream_incomplete_without_reason_still_bails() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        let event = json!({
            "type": "response.incomplete",
            "response": {}
        });

        let err = openai_responses_handle_event(&event, &mut handler)
            .unwrap_err()
            .to_string();

        assert!(err.contains("The response was cut off"), "unexpected error: {err}");
    }

    #[test]
    fn responses_stream_incomplete_with_partial_output_ends_stream_and_records_usage() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);
        handler.set_silent(true);
        handler.text("partial answer").unwrap();
        let event = json!({
            "type": "response.incomplete",
            "response": {
                "incomplete_details": { "reason": "max_output_tokens" },
                "usage": {
                    "input_tokens": 50,
                    "output_tokens": 10,
                    "input_tokens_details": { "cached_tokens": 25 }
                }
            }
        });

        let done = openai_responses_handle_event(&event, &mut handler).unwrap();

        assert!(done, "partial output should end the stream, not bail");
        let (text, _, _, usage) = handler.take();
        assert_eq!(text, "partial answer");
        let usage = usage.expect("usage should be recorded for truncated turns");
        assert_eq!(usage.input_tokens, Some(25));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.cache_read_input_tokens, Some(25));
    }

    fn openai_config(name: &str, auth: Option<&str>, oauth: Option<OAuthConfig>) -> OpenAIConfig {
        OpenAIConfig {
            name: Some(name.into()),
            api_base: oauth
                .as_ref()
                .map(|_| "https://gateway.example/v1".to_string()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        }
    }

    fn make_client(config: OpenAIConfig, clients: Vec<ClientConfig>) -> OpenAIClient {
        OpenAIClient {
            app_config: Arc::new(AppConfig {
                clients,
                ..AppConfig::default()
            }),
            config,
            model: Model::new("openai", "gpt-test"),
        }
    }

    fn minimal_oauth_config() -> OAuthConfig {
        serde_yaml::from_str("client_id: gateway\ntoken_url: https://gateway.example/token")
            .unwrap()
    }

    fn prepare(client: &OpenAIClient) -> Result<(RequestData, WireApi)> {
        prepare_with_stream(client, false)
    }

    fn prepare_with_stream(client: &OpenAIClient, stream: bool) -> Result<(RequestData, WireApi)> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(prepare_chat_completions(
                client,
                &ReqwestClient::new(),
                plain_data(stream),
            ))
    }

    fn prepare_embed(client: &OpenAIClient) -> Result<RequestData> {
        let data = EmbeddingsData::new(vec!["hello".to_string()], false);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(prepare_embeddings(client, &ReqwestClient::new(), &data))
    }

    #[test]
    fn oauth_block_without_api_base_is_rejected() {
        let name = "openai-gate-apibase-missing-test";
        let mut config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let err = resolve_api_base(&client).unwrap_err().to_string();

        assert!(
            err.contains(name) && err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn catalog_only_oauth_block_without_api_base_is_rejected() {
        let name = "openai-gate-catalog-oauth-test";
        let config = openai_config(name, Some("oauth"), None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        let catalog = vec![ProviderModels {
            provider: name.into(),
            oauth: Some(minimal_oauth_config()),
            models: vec![],
        }];

        let err = resolve_api_base_against(&client, &catalog)
            .unwrap_err()
            .to_string();

        assert!(
            err.contains(name) && err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn oauth_block_with_api_base_resolves_it() {
        let name = "openai-gate-apibase-set-test";
        let config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let api_base = resolve_api_base(&client).unwrap();

        assert_eq!(api_base, "https://gateway.example/v1");
    }

    #[test]
    fn no_oauth_block_falls_back_to_stock_api_base() {
        let name = "openai-gate-apibase-fallback-test";
        let config = openai_config(name, None, None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let api_base = resolve_api_base(&client).unwrap();

        assert_eq!(api_base, API_BASE);
    }

    #[test]
    fn stock_oauth_without_api_base_routes_to_codex() {
        let name = "openai-gate-codex-test";
        let config = openai_config(name, Some("oauth"), None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(name, "codex-at".into(), Utc::now().timestamp() + 3600, None);

        let (request_data, wire) = prepare(&client).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, CODEX_API_ENDPOINT);
    }

    #[test]
    fn config_oauth_block_skips_codex_routing() {
        let name = "openai-gate-gateway-codex-test";
        let config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(
            name,
            "gateway-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let (request_data, wire) = prepare(&client).unwrap();

        assert_eq!(wire, WireApi::Chat);
        assert_eq!(
            request_data.url,
            "https://gateway.example/v1/chat/completions"
        );
    }

    /// A config-oauth gateway missing its required `api_base` must never
    /// count as stock-openai traffic: its provider resolves as non-stock, so
    /// the wire resolver sees `stock=false`, and the request dies on the
    /// missing-api_base config error instead of adopting codex routing.
    #[test]
    fn config_oauth_without_api_base_is_not_stock_openai_traffic() {
        let name = "openai-gate-no-apibase-wire-test";
        let mut config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (_, is_stock) = resolve_oauth_provider(&client).unwrap();
        assert!(!is_stock, "an inline oauth block is a config provider");

        let err = prepare(&client).unwrap_err().to_string();
        assert!(
            err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn oauth_block_without_auth_oauth_is_rejected() {
        let name = "openai-gate-contradiction-test";
        let mut config = openai_config(name, None, Some(minimal_oauth_config()));
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let err = match prepare(&client) {
            Ok(_) => panic!("expected the contradictory config to be rejected"),
            Err(err) => err.to_string(),
        };

        assert!(
            err.contains("has an `oauth:` block configured but `auth: oauth` is not set"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn config_oauth_extra_request_headers_reach_request() {
        let name = "openai-gate-extra-headers-test";
        let oauth: OAuthConfig = serde_yaml::from_str(
            "client_id: gateway\ntoken_url: https://gateway.example/token\nextra_request_headers:\n  x-gateway-tenant: acme",
        )
        .unwrap();
        let config = openai_config(name, Some("oauth"), Some(oauth));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(
            name,
            "gateway-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let (request_data, _) = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("x-gateway-tenant")
                .map(String::as_str),
            Some("acme")
        );
    }

    #[test]
    fn config_oauth_embeddings_url_trims_trailing_slash() {
        let name = "openai-gate-embed-oauth-test";
        let mut config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        config.api_base = Some("https://gateway.example/v1/".into());
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(
            name,
            "gateway-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let request_data = prepare_embed(&client).unwrap();

        assert_eq!(request_data.url, "https://gateway.example/v1/embeddings");
        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer gateway-at")
        );
    }

    #[test]
    fn oauth_block_without_api_base_is_rejected_in_embeddings() {
        let name = "openai-gate-embed-apibase-missing-test";
        let mut config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let err = match prepare_embed(&client) {
            Ok(_) => panic!("expected the missing api_base to be rejected"),
            Err(err) => err.to_string(),
        };

        assert!(
            err.contains(name) && err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn catalog_oauth_block_with_api_key_auth_falls_back_to_stock_api_base() {
        let name = "openai-gate-catalog-apikey-test";
        let mut config = openai_config(name, None, None);
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        let catalog = vec![ProviderModels {
            provider: name.into(),
            oauth: Some(minimal_oauth_config()),
            models: vec![],
        }];

        let api_base = resolve_api_base_against(&client, &catalog).unwrap();

        assert_eq!(api_base, API_BASE);
    }

    #[test]
    fn missing_config_entry_without_inline_oauth_resolves_stock_provider() {
        let config = openai_config("openai-gate-missing-entry-test", Some("oauth"), None);
        let client = make_client(config, vec![]);

        let (_, is_stock) = resolve_oauth_provider(&client).unwrap();

        assert!(is_stock);
    }

    #[test]
    fn missing_config_entry_with_inline_oauth_is_a_hard_error() {
        let config = openai_config(
            "openai-gate-missing-entry-inline-test",
            Some("oauth"),
            Some(minimal_oauth_config()),
        );
        let client = make_client(config, vec![]);

        let err = match resolve_oauth_provider(&client) {
            Ok(_) => panic!("expected the missing ClientConfig entry to be a hard error"),
            Err(err) => err.to_string(),
        };

        assert!(
            err.contains("Could not locate ClientConfig entry"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn stock_oauth_attaches_chatgpt_account_id_header() {
        let name = "openai-gate-account-id-stock-test";
        let config = openai_config(name, Some("oauth"), None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(
            name,
            "codex-at".into(),
            Utc::now().timestamp() + 3600,
            Some("acct-123".into()),
        );

        let (request_data, _) = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("ChatGPT-Account-Id")
                .map(String::as_str),
            Some("acct-123")
        );
    }

    #[test]
    fn config_oauth_block_omits_chatgpt_account_id_header() {
        let name = "openai-gate-account-id-gateway-test";
        let config = openai_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        set_access_token(
            name,
            "gateway-at".into(),
            Utc::now().timestamp() + 3600,
            Some("acct-123".into()),
        );

        let (request_data, _) = prepare(&client).unwrap();

        assert!(
            !request_data.headers.contains_key("ChatGPT-Account-Id"),
            "headers: {:?}",
            request_data.headers
        );
    }

    #[test]
    fn auth_mismatch_bails_before_missing_api_base_guard() {
        let name = "openai-gate-bail-order-test";
        let mut config = openai_config(name, None, Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let err = match prepare(&client) {
            Ok(_) => panic!("expected the contradictory config to be rejected"),
            Err(err) => err.to_string(),
        };

        assert!(
            err.contains("has an `oauth:` block configured but `auth: oauth` is not set")
                && !err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn shipped_catalog_resolves_stock_openai_provider() {
        let cc = ClientConfig::OpenAIConfig(openai_config("openai", Some("oauth"), None));
        let bundled: Vec<ProviderModels> = serde_yaml::from_str(MODELS_YAML).unwrap();

        let (_, is_stock) = oauth::openai_oauth_provider_for_client(&cc, &bundled);

        assert!(
            is_stock,
            "bundled models.yaml must not carry an openai oauth block: it would silently disable codex routing for stock ChatGPT oauth users"
        );
    }

    #[test]
    fn shipped_quirks_o_series_select_responses_sub_patches() {
        let quirks = crate::client::catalog::quirks_for(&crate::client::catalog::ALL_QUIRKS, "openai")
            .expect("quirks.yaml must carry an openai provider");

        let is_o_series = |name: &str| {
            let mut chars = name.chars();
            chars.next() == Some('o') && chars.next().is_some_and(|c| c.is_ascii_digit())
        };
        // Base o-series models come from models.dev at generation time, so the
        // generated catalog may not list them; build them from the rules instead.
        let from_rules = quirks
            .rules
            .iter()
            .filter(|rule| is_o_series(&rule.r#match) && !rule.r#match.contains('*'))
            .map(|rule| {
                let mut data = ModelData {
                    name: rule.r#match.clone(),
                    ..Default::default()
                };
                crate::client::catalog::apply_rules(quirks, &mut data);
                data
            });
        let patched_o_series: Vec<ModelData> = from_rules
            .chain(quirks.models.iter().cloned())
            .filter(|m| m.patch.is_some() && is_o_series(&m.name))
            .collect();
        assert!(
            patched_o_series.iter().any(|m| !m.name.ends_with("-high")),
            "quirks.yaml must patch an o-series base model"
        );
        assert!(
            patched_o_series.iter().any(|m| m.name.ends_with("-high")),
            "quirks.yaml must carry a patched o-series -high alias"
        );

        for data in &patched_o_series {
            let name = data.name.as_str();
            let effort = name.ends_with("-high").then_some("high");
            let config = api_key_config("openai", None);
            let mut client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
            client.model = Model::from_config("openai", std::slice::from_ref(data)).remove(0);
            let mut request_data = RequestData::new(
                format!("{API_BASE}/responses"),
                json!({ "model": name, "temperature": 0.5, "top_p": 0.9 }),
            )
            .wire(WireApi::Responses);

            client.patch_request_data(&mut request_data);

            assert!(
                request_data.body.get("temperature").is_none(),
                "{name}: {}",
                request_data.body
            );
            assert!(
                request_data.body.get("top_p").is_none(),
                "{name}: {}",
                request_data.body
            );
            match effort {
                Some(effort) => assert_eq!(
                    request_data.body["reasoning"]["effort"],
                    json!(effort),
                    "{name}: {}",
                    request_data.body
                ),
                None => assert!(
                    request_data.body.get("reasoning").is_none(),
                    "{name}: {}",
                    request_data.body
                ),
            }
        }
    }

    #[test]
    fn wire_api_deserializes_on_openai_config() {
        let config: OpenAIConfig = serde_yaml::from_str("wire_api: responses").unwrap();
        assert_eq!(config.wire_api, Some(WireApi::Responses));

        let config: OpenAIConfig = serde_yaml::from_str("wire_api: chat").unwrap();
        assert_eq!(config.wire_api, Some(WireApi::Chat));
    }

    #[test]
    fn bogus_wire_api_is_a_config_error() {
        let err = serde_yaml::from_str::<OpenAIConfig>("wire_api: bogus")
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("responses") && err.contains("chat"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolver_codex_defaults_to_responses() {
        assert_eq!(
            resolve_wire_api(None, true, false).unwrap(),
            WireApi::Responses
        );
        assert_eq!(
            resolve_wire_api(Some(WireApi::Responses), true, false).unwrap(),
            WireApi::Responses
        );
    }

    #[test]
    fn resolver_rejects_explicit_chat_on_codex() {
        let err = resolve_wire_api(Some(WireApi::Chat), true, false)
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("only speaks the Responses API"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolver_explicit_wins_off_codex() {
        for stock in [false, true] {
            assert_eq!(
                resolve_wire_api(Some(WireApi::Responses), false, stock).unwrap(),
                WireApi::Responses
            );
            assert_eq!(
                resolve_wire_api(Some(WireApi::Chat), false, stock).unwrap(),
                WireApi::Chat
            );
        }
    }

    #[test]
    fn resolver_defaults_stock_openai_to_responses() {
        assert_eq!(
            resolve_wire_api(None, false, true).unwrap(),
            WireApi::Responses
        );
    }

    #[test]
    fn resolver_defaults_to_chat_off_stock() {
        assert_eq!(resolve_wire_api(None, false, false).unwrap(), WireApi::Chat);
    }

    fn api_key_config(name: &str, wire_api: Option<WireApi>) -> OpenAIConfig {
        OpenAIConfig {
            name: Some(name.into()),
            api_key: Some("sk-test".into()),
            wire_api,
            ..Default::default()
        }
    }

    #[test]
    fn api_key_openai_defaults_to_the_responses_wire() {
        let config = api_key_config("openai-wire-default-test", None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare(&client).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, format!("{API_BASE}/responses"));
        assert!(
            request_data.body.get("input").is_some() && request_data.body.get("messages").is_none(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn api_key_openai_with_custom_api_base_defaults_to_the_chat_wire() {
        let mut config = api_key_config("openai-wire-custom-base-test", None);
        config.api_base = Some("https://gateway.example/v1".into());
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare(&client).unwrap();

        assert_eq!(wire, WireApi::Chat);
        assert_eq!(
            request_data.url,
            "https://gateway.example/v1/chat/completions"
        );
        assert!(
            request_data.body.get("messages").is_some(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn explicit_responses_wire_posts_a_responses_body_to_the_responses_endpoint() {
        let config = api_key_config("openai-wire-responses-test", Some(WireApi::Responses));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare(&client).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, format!("{API_BASE}/responses"));
        assert_eq!(request_data.body["store"], json!(false));
        assert!(
            request_data.body.get("input").is_some() && request_data.body.get("messages").is_none(),
            "body: {}",
            request_data.body
        );
    }

    /// A streamed chat request asks OpenAI for its usage chunk; a request
    /// that does not stream gets usage on the reply anyway and sends no
    /// stream options.
    #[test]
    fn a_streamed_chat_request_asks_for_its_usage() {
        let config = api_key_config("openai-wire-chat-usage-test", Some(WireApi::Chat));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config.clone())]);

        let (streamed, _) = prepare_with_stream(&client, true).unwrap();
        assert_eq!(
            streamed.body["stream_options"],
            json!({ "include_usage": true })
        );
        let (whole, _) = prepare_with_stream(&client, false).unwrap();
        assert!(whole.body.get("stream_options").is_none(), "{}", whole.body);

        // A custom endpoint may be a gateway that rejects the key.
        let mut gateway = config;
        gateway.api_base = Some("https://gateway.example/v1".to_string());
        let client = make_client(gateway.clone(), vec![ClientConfig::OpenAIConfig(gateway)]);
        let (streamed, _) = prepare_with_stream(&client, true).unwrap();
        assert!(streamed.body.get("stream_options").is_none(), "{}", streamed.body);
    }

    #[test]
    fn explicit_responses_wire_forks_the_streaming_path_too() {
        let config = api_key_config("openai-wire-responses-stream-test", Some(WireApi::Responses));
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare_with_stream(&client, true).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, format!("{API_BASE}/responses"));
        assert_eq!(request_data.body["stream"], json!(true));
        assert!(
            request_data.body.get("input").is_some(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn codex_with_explicit_chat_wire_is_rejected() {
        let name = "openai-codex-chat-wire-test";
        let mut config = openai_config(name, Some("oauth"), None);
        config.wire_api = Some(WireApi::Chat);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let err = prepare(&client).unwrap_err().to_string();

        assert!(
            err.contains("only speaks the Responses API"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn codex_responses_body_ignores_a_chat_shaped_model_patch() {
        let name = "openai-codex-chat-patch-test";
        let config = openai_config(name, Some("oauth"), None);
        let mut model_data = ModelData::new("gpt-test");
        model_data.patch = Some(json!({
            "body": {
                "max_tokens": null,
                "temperature": null,
                "top_p": null,
                "reasoning_effort": "high",
            }
        }));
        let mut client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);
        client.model = Model::from_config("openai", &[model_data]).remove(0);
        set_access_token(name, "codex-at".into(), Utc::now().timestamp() + 3600, None);

        let (mut request_data, wire) = prepare(&client).unwrap();
        assert_eq!(wire, WireApi::Responses);
        let body_before = request_data.body.clone();

        client.patch_request_data(&mut request_data);

        assert_eq!(request_data.body, body_before, "a chat-shaped model patch must not merge into a responses body");
    }

    mod thinking_events {
        use super::*;
        use crate::client::stream::test_support::{
            ThisThreadRecording, detached_pair, detached_pair_with_text, new_handler,
        };
        use crate::events::{Event, Origin};

        fn started() -> Event {
            Event::ThinkingStarted {
                origin: Origin::detached(),
            }
        }

        fn feed_chat(payloads: &[String]) -> (Vec<Event>, SseHandler) {
            let recording = ThisThreadRecording::install();
            let (mut handler, _rx) = new_handler();
            let mut state = OpenAiChatStreamState::default();
            for payload in payloads {
                openai_chat_handle_chunk(payload, &mut state, &mut handler).unwrap();
            }
            (recording.events(), handler)
        }

        fn chat_delta(delta: Value) -> String {
            json!({ "choices": [{ "index": 0, "delta": delta }] }).to_string()
        }

        /// A late chunk's `usage` lands on the handler, cached reads split
        /// out of the prompt count; a stream that reports none leaves it
        /// empty.
        #[test]
        #[serial_test::serial]
        fn a_streamed_usage_chunk_reaches_the_handler() {
            let usage = json!({ "choices": [], "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 30,
                "total_tokens": 150,
                "prompt_tokens_details": { "cached_tokens": 100 },
            }})
            .to_string();
            let (_, handler) = feed_chat(&[chat_delta(json!({ "content": "hi" })), usage]);
            let (_, _, _, usage) = handler.take();
            let usage = usage.expect("the stream's usage");
            assert_eq!(usage.input_tokens, Some(20));
            assert_eq!(usage.output_tokens, Some(30));
            assert_eq!(usage.cache_read_input_tokens, Some(100));
            assert_eq!(usage.cache_creation_input_tokens, None);

            let (_, handler) = feed_chat(&[chat_delta(json!({ "content": "hi" }))]);
            assert!(handler.take().3.is_none());
        }

        #[test]
        #[serial_test::serial]
        fn the_first_reasoning_chunk_opens_the_phase_once() {
            let (events, _) = feed_chat(&[
                chat_delta(json!({ "reasoning_content": "let me" })),
                chat_delta(json!({ "reasoning_content": " think" })),
            ]);
            assert_eq!(events, vec![started()]);
        }

        #[test]
        #[serial_test::serial]
        fn the_first_content_chunk_after_reasoning_closes_the_phase() {
            let (events, handler) = feed_chat(&[
                chat_delta(json!({ "reasoning_content": "hmm" })),
                chat_delta(json!({ "content": "answer" })),
                chat_delta(json!({ "content": "!" })),
            ]);
            assert_eq!(events, detached_pair());
            let (text, _, _, _) = handler.take();
            assert_eq!(text, "<think>\nhmm\n</think>\n\nanswer!");
        }

        #[test]
        #[serial_test::serial]
        fn a_tool_call_after_reasoning_closes_the_phase() {
            let (events, handler) = feed_chat(&[
                chat_delta(json!({ "reasoning_content": "hmm" })),
                chat_delta(json!({ "tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": { "name": "fs_read", "arguments": "{\"path\":\"x\"}" }
                }] })),
                "[DONE]".to_string(),
            ]);
            assert_eq!(events, detached_pair());
            let (text, calls, _, _) = handler.take();
            assert_eq!(text, "<think>\nhmm\n</think>\n\n");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "fs_read");
        }

        #[test]
        #[serial_test::serial]
        fn a_stream_that_ends_inside_reasoning_still_closes_the_phase() {
            let (events, handler) = feed_chat(&[
                chat_delta(json!({ "reasoning_content": "hmm" })),
                "[DONE]".to_string(),
            ]);
            assert_eq!(events, detached_pair());
            let (text, _, _, _) = handler.take();
            assert!(text.trim_end().ends_with("</think>"), "{text:?}");
        }

        fn feed_responses(events: &[Value]) -> (Vec<Event>, SseHandler) {
            let recording = ThisThreadRecording::install();
            let (mut handler, _rx) = new_handler();
            for event in events {
                openai_responses_handle_event(event, &mut handler).unwrap();
            }
            (recording.events(), handler)
        }

        fn reasoning_item() -> Value {
            json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{ "type": "summary_text", "text": "thinking" }],
                "encrypted_content": "enc123",
            })
        }

        #[test]
        #[serial_test::serial]
        fn a_reasoning_item_opens_the_phase_when_added() {
            let (events, _) = feed_responses(&[json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
            })]);
            assert_eq!(events, vec![started()]);
        }

        #[test]
        #[serial_test::serial]
        fn a_reasoning_item_added_then_done_then_text_publishes_one_pair() {
            let (events, handler) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
                }),
                json!({
                    "type": "response.reasoning_summary_text.delta",
                    "output_index": 0,
                    "delta": "thinking"
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": reasoning_item()
                }),
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] }
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 1,
                    "delta": "answer"
                }),
            ]);
            assert_eq!(events, detached_pair_with_text("thinking"));
            let (text, _, thinking, _) = handler.take();
            assert_eq!(text, "answer");
            assert_eq!(thinking.len(), 1);
        }

        #[test]
        #[serial_test::serial]
        fn a_reasoning_item_done_without_an_id_still_closes_the_phase() {
            let (events, handler) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "reasoning", "summary": [] }
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": { "type": "reasoning", "summary": [] }
                }),
            ]);
            assert_eq!(events, detached_pair());
            let (_, _, thinking, _) = handler.take();
            assert!(thinking.is_empty());
        }

        #[test]
        #[serial_test::serial]
        fn two_reasoning_items_publish_a_pair_each() {
            let (events, _) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": reasoning_item()
                }),
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": { "type": "reasoning", "id": "rs_2", "summary": [] }
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": { "type": "reasoning", "id": "rs_2", "summary": [] }
                }),
            ]);
            assert_eq!(
                events,
                [detached_pair_with_text("thinking"), detached_pair()].concat()
            );
        }

        #[test]
        #[serial_test::serial]
        fn text_arriving_while_reasoning_is_open_closes_it_first() {
            let (events, _) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 1,
                    "delta": "answer"
                }),
            ]);
            assert_eq!(events, detached_pair());
        }

        #[test]
        #[serial_test::serial]
        fn a_function_call_finishing_while_reasoning_is_open_closes_it_first() {
            let (events, handler) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "call_id": "call_1",
                        "name": "fs_read",
                        "arguments": "{\"path\":\"x\"}"
                    }
                }),
            ]);
            assert_eq!(events, detached_pair());
            let (_, calls, _, _) = handler.take();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "fs_read");
        }

        #[test]
        #[serial_test::serial]
        fn a_stream_without_reasoning_publishes_nothing() {
            let (events, handler) = feed_responses(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] }
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": "plain"
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] }
                }),
            ]);
            assert!(events.is_empty());
            let (text, _, _, _) = handler.take();
            assert_eq!(text, "plain");
        }
    }

    #[test]
    fn extract_chat_parses_usage_with_cached_reads() {
        let data = json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 30 },
            }
        });

        let usage = openai_extract_chat_completions(&data).unwrap().usage.unwrap();

        assert_eq!(usage.input_tokens, Some(70));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_input_tokens, Some(30));
        assert_eq!(usage.cache_creation_input_tokens, None);
    }

    #[test]
    fn extract_chat_subtracts_cache_writes_from_input() {
        let data = json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 30, "cache_write_tokens": 10 },
            }
        });

        let usage = openai_extract_chat_completions(&data).unwrap().usage.unwrap();

        assert_eq!(usage.input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_input_tokens, Some(30));
        assert_eq!(usage.cache_creation_input_tokens, Some(10));
    }

    #[test]
    fn extract_chat_without_usage_leaves_it_none() {
        let data = json!({ "choices": [{ "message": { "content": "hi" } }] });

        assert!(openai_extract_chat_completions(&data).unwrap().usage.is_none());
    }

    async fn try_stream_chat(events: &[&str]) -> (Result<()>, SseHandler) {
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        let url = super::test_server::serve_once("text/event-stream", body).await;
        let builder = super::test_server::client().post(url);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = SseHandler::new(sender, crate::utils::create_abort_signal());

        let result =
            openai_chat_completions_streaming(builder, &mut handler, &Model::new("openai", "gpt-test"))
                .await;

        (result, handler)
    }

    async fn stream_chat(events: &[&str]) -> SseHandler {
        let (result, handler) = try_stream_chat(events).await;
        result.unwrap();
        handler
    }

    #[tokio::test]
    async fn chat_stream_final_usage_chunk_delivers_usage() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":""}}],"usage":null}"#,
            r#"{"choices":[],"usage":null}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"}}],"usage":null}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":null}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":30}}}"#,
            "[DONE]",
        ])
        .await;

        let (text, _, _, usage) = handler.take();
        assert_eq!(text, "Hi");
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(70));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_input_tokens, Some(30));
        assert_eq!(usage.cache_creation_input_tokens, None);
    }

    #[tokio::test]
    async fn chat_stream_without_usage_chunk_yields_no_usage() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
            r#"{"choices":[],"usage":null}"#,
            "[DONE]",
        ])
        .await;

        let (text, _, _, usage) = handler.take();
        assert_eq!(text, "Hi");
        assert!(usage.is_none());
    }

    #[tokio::test]
    async fn chat_stream_usage_on_the_finish_chunk_is_delivered() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"}}],"usage":null}"#,
            r#"{"choices":[{"index":0,"delta":{"content":" there"},"finish_reason":"stop"}],"usage":{"prompt_tokens":50,"completion_tokens":7}}"#,
            "[DONE]",
        ])
        .await;

        let (text, _, _, usage) = handler.take();
        assert_eq!(text, "Hi there");
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.cache_read_input_tokens, None);
        assert_eq!(usage.cache_creation_input_tokens, None);
    }

    fn streamed_calls(handler: SseHandler) -> Vec<(String, Value, Option<String>)> {
        let (_, calls, _, _) = handler.take();
        calls
            .into_iter()
            .map(|call| (call.name, call.arguments, call.id))
            .collect()
    }

    fn call(name: &str, arg: &str, id: &str) -> (String, Value, Option<String>) {
        (name.to_string(), json!({ "arg": arg }), Some(id.to_string()))
    }

    #[tokio::test]
    async fn chat_stream_parallel_calls_with_repeated_ids_of_varying_length_stay_separate() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"alpha_0_f6676061","type":"function","function":{"name":"alpha","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"alpha_0_f6676061","function":{"arguments":"\"arg\": \"x\""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"alpha_0_f6676061","function":{"arguments":"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"beta_1_99ac8e80","type":"function","function":{"name":"beta","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"beta_1_99ac8e80","function":{"arguments":"\"arg\": \"y\""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"beta_1_99ac8e80","function":{"arguments":"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":"gamma_2_24226d27","type":"function","function":{"name":"gamma","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":"gamma_2_24226d27","function":{"arguments":"\"arg\": \"z\""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":"gamma_2_24226d27","function":{"arguments":"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![
                call("alpha", "x", "alpha_0_f6676061"),
                call("beta", "y", "beta_1_99ac8e80"),
                call("gamma", "z", "gamma_2_24226d27"),
            ]
        );
    }

    #[tokio::test]
    async fn chat_stream_parallel_calls_with_id_only_on_first_fragment_stay_separate() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"chatcmpl-tool-00000000000000000000000000000001","type":"function","function":{"name":"alpha","arguments":"{\"arg\": "}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":null,"function":{"arguments":"\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"chatcmpl-tool-00000000000000000000000000000002","type":"function","function":{"name":"beta","arguments":"{\"arg\": "}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":null,"function":{"arguments":"\"y\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":"chatcmpl-tool-00000000000000000000000000000003","type":"function","function":{"name":"gamma","arguments":"{\"arg\": "}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":2,"id":null,"function":{"arguments":"\"z\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![
                call("alpha", "x", "chatcmpl-tool-00000000000000000000000000000001"),
                call("beta", "y", "chatcmpl-tool-00000000000000000000000000000002"),
                call("gamma", "z", "chatcmpl-tool-00000000000000000000000000000003"),
            ]
        );
    }

    #[tokio::test]
    async fn chat_stream_chunk_with_several_tool_call_entries_keeps_each_call() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":\"x\"}"}},{"index":1,"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"arg\":\"y\"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![call("alpha", "x", "call_a"), call("beta", "y", "call_b")]
        );
    }

    #[tokio::test]
    async fn chat_stream_single_call_split_over_many_fragments_is_joined() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"fs_","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"ar"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"g\": \"x"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(streamed_calls(handler), vec![call("fs_read", "x", "call_1")]);
    }

    #[tokio::test]
    async fn chat_stream_calls_without_index_are_split_by_id() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_long_first_id","type":"function","function":{"name":"alpha","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_b","function":{"arguments":"\"y\"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![
                call("alpha", "x", "call_long_first_id"),
                call("beta", "y", "call_b"),
            ]
        );
    }

    #[tokio::test]
    async fn chat_stream_calls_sharing_an_index_are_split_by_id() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_b","function":{"arguments":"\"y\"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![call("alpha", "x", "call_a"), call("beta", "y", "call_b")]
        );
    }

    #[tokio::test]
    async fn chat_stream_name_repeated_in_full_on_every_fragment_is_not_doubled() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"fs_read","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"fs_read","arguments":"\"x\""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"fs_read","arguments":"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(streamed_calls(handler), vec![call("fs_read", "x", "call_1")]);
    }

    #[tokio::test]
    async fn chat_stream_prefix_related_names_on_different_indexes_stay_separate() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"fs_read","arguments":"{\"arg\":\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"type":"function","function":{"name":"fs_read_file","arguments":"{\"arg\":\"y\"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        let (_, calls, _, _) = handler.take();
        let calls: Vec<_> = calls
            .into_iter()
            .map(|call| (call.name, call.arguments))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("fs_read".to_string(), json!({ "arg": "x" })),
                ("fs_read_file".to_string(), json!({ "arg": "y" })),
            ]
        );
    }

    #[tokio::test]
    async fn chat_stream_calls_arriving_out_of_index_order_are_emitted_in_index_order() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"arg\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"\"y\"}"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![call("alpha", "x", "call_a"), call("beta", "y", "call_b")]
        );
    }

    #[tokio::test]
    async fn chat_stream_finish_reason_without_done_emits_the_calls() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":\"x\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"beta","arguments":"{\"arg\":\"y\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![call("alpha", "x", "call_a"), call("beta", "y", "call_b")]
        );
    }

    #[tokio::test]
    async fn chat_stream_empty_finish_reason_does_not_flush_a_partial_call() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":"}}]},"finish_reason":""}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]},"finish_reason":""}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(streamed_calls(handler), vec![call("alpha", "x", "call_a")]);
    }

    #[tokio::test]
    async fn chat_stream_name_only_call_gets_empty_object_arguments() {
        let handler = stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"list_tools"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        assert_eq!(
            streamed_calls(handler),
            vec![("list_tools".to_string(), json!({}), Some("call_a".to_string()))]
        );
    }

    #[tokio::test]
    async fn chat_stream_truncated_arguments_are_a_non_json_error() {
        let (result, _) = try_stream_chat(&[
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"alpha","arguments":"{\"arg\":"}}]}}]}"#,
            "[DONE]",
        ])
        .await;

        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("non-JSON arguments"), "error: {error}");
    }

    fn stock_chat_client(name: &str) -> OpenAIClient {
        let config = api_key_config(name, Some(WireApi::Chat));
        make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)])
    }

    #[test]
    fn native_structured_output_dialect_is_openai_strict() {
        let client = stock_chat_client("openai-dialect-test");

        assert_eq!(
            client.native_structured_output_dialect(),
            Some(SchemaDialect::OpenAiStrict)
        );
    }

    #[test]
    fn stock_openai_streaming_chat_requests_usage() {
        let client = stock_chat_client("openai-stream-usage-test");

        let (request_data, wire) = prepare_with_stream(&client, true).unwrap();

        assert_eq!(wire, WireApi::Chat);
        let mut expected =
            openai_build_chat_completions_body(plain_data(true), &Model::new("openai", "gpt-test"));
        expected["stream_options"] = json!({ "include_usage": true });
        assert_eq!(request_data.body, expected);
    }

    #[test]
    fn stock_openai_non_streaming_chat_body_is_unchanged() {
        let client = stock_chat_client("openai-non-stream-usage-test");

        let (request_data, _) = prepare(&client).unwrap();

        assert_eq!(
            request_data.body,
            openai_build_chat_completions_body(plain_data(false), &Model::new("openai", "gpt-test"))
        );
    }

    #[test]
    fn custom_api_base_streaming_chat_omits_stream_options() {
        let mut config = api_key_config("openai-stream-custom-base-test", None);
        config.api_base = Some("https://gateway.example/v1".into());
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare_with_stream(&client, true).unwrap();

        assert_eq!(wire, WireApi::Chat);
        assert_eq!(
            request_data.body,
            openai_build_chat_completions_body(plain_data(true), &Model::new("openai", "gpt-test"))
        );
    }

    #[test]
    fn responses_wire_streaming_omits_stream_options() {
        let config = api_key_config("openai-stream-responses-usage-test", None);
        let client = make_client(config.clone(), vec![ClientConfig::OpenAIConfig(config)]);

        let (request_data, wire) = prepare_with_stream(&client, true).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert!(
            request_data.body.get("stream_options").is_none(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn model_patch_can_remove_stream_options() {
        let mut client = stock_chat_client("openai-stream-usage-patch-test");
        let mut model_data = ModelData::new("gpt-test");
        model_data.patch = Some(json!({ "body": { "stream_options": null } }));
        client.model = Model::from_config("openai", &[model_data]).remove(0);

        let (mut request_data, _) = prepare_with_stream(&client, true).unwrap();
        assert!(request_data.body.get("stream_options").is_some());

        client.patch_request_data(&mut request_data);

        assert!(
            request_data.body.get("stream_options").is_none(),
            "body: {}",
            request_data.body
        );
    }

    fn structured_output_schema() -> Value {
        structured_output_data().structured_output.unwrap().schema
    }

    #[test]
    fn chat_spec_writes_a_strict_json_schema_response_format() {
        let body = openai_build_chat_completions_body(
            structured_output_data(),
            &Model::new("openai", "gpt-test"),
        );

        assert_eq!(
            body["response_format"],
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "answer",
                    "schema": convert_schema(&structured_output_schema(), SchemaDialect::OpenAiStrict),
                    "strict": true,
                },
            })
        );
    }

    #[test]
    fn chat_without_spec_body_is_unchanged() {
        let body =
            openai_build_chat_completions_body(plain_data(false), &Model::new("openai", "gpt-test"));

        assert_eq!(
            body.to_string(),
            r#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}"#
        );
    }

    #[test]
    fn responses_spec_writes_text_format_without_a_json_schema_wrapper() {
        let body =
            openai_build_responses_body(structured_output_data(), &Model::new("openai", "gpt-test"));

        assert_eq!(
            body["text"],
            json!({
                "format": {
                    "type": "json_schema",
                    "name": "answer",
                    "schema": convert_schema(&structured_output_schema(), SchemaDialect::OpenAiStrict),
                    "strict": true,
                },
            })
        );
    }

    #[test]
    fn responses_without_spec_has_no_text_key() {
        let body = openai_build_responses_body(plain_data(false), &Model::new("openai", "gpt-test"));

        assert!(body.get("text").is_none(), "body: {body}");
        assert_eq!(
            body.to_string(),
            r#"{"model":"gpt-test","input":[{"role":"user","content":"hello"}],"store":false,"include":["reasoning.encrypted_content"]}"#
        );
    }
}

#[cfg(test)]
pub(crate) mod test_server {
    use reqwest::Client as ReqwestClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves one canned `200 OK` response on a loopback port and returns its URL.
    pub async fn serve_once(content_type: &'static str, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 16 * 1024];
            let _ = socket.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/")
    }

    pub fn client() -> ReqwestClient {
        ReqwestClient::builder().no_proxy().build().unwrap()
    }
}
