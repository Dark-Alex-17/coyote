use std::collections::HashSet;
use std::mem;

use super::access_token::get_access_token;
use super::claude_context::{
    CONTEXT_MANAGEMENT_BETA, ClaudeContextManagement, apply_context_management,
    log_applied_edits, merge_beta_header,
};
use super::oauth::{self, OAuthConfig};
use super::structured_output::{SchemaDialect, StructuredOutputSpec, convert_schema};
use super::*;

use crate::function::ToolResult;
use crate::utils::strip_think_tag;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client as ReqwestClient, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.anthropic.com/v1";
const CLAUDE_CODE_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ClaudeConfig {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    pub auth: Option<String>,
    pub oauth: Option<Box<OAuthConfig>>,
    #[serde(default)]
    pub models: Vec<ModelData>,
    #[serde(default)]
    pub extend_models: bool,
    pub prompt_cache: Option<bool>,
    pub context_management: Option<ClaudeContextManagement>,
    pub patch: Option<RequestPatch>,
    pub extra: Option<ExtraConfig>,
}

impl ClaudeClient {
    config_get_fn!(api_key, get_api_key);
    config_get_fn!(api_base, get_api_base);

    create_oauth_supported_client_config!();
}

#[async_trait::async_trait]
impl Client for ClaudeClient {
    client_common_fns!();

    fn supports_oauth(&self) -> bool {
        self.config.auth.as_deref() == Some("oauth")
    }

    fn native_structured_output_dialect(&self) -> Option<SchemaDialect> {
        Some(SchemaDialect::Anthropic)
    }

    async fn chat_completions_inner(
        &self,
        client: &ReqwestClient,
        data: ChatCompletionsData,
    ) -> Result<ChatCompletionsOutput> {
        let request_data = prepare_chat_completions(self, client, data).await?;
        let builder = self.request_builder(client, request_data);
        claude_chat_completions(builder, self.model()).await
    }

    async fn chat_completions_streaming_inner(
        &self,
        client: &ReqwestClient,
        handler: &mut SseHandler,
        data: ChatCompletionsData,
    ) -> Result<()> {
        let request_data = prepare_chat_completions(self, client, data).await?;
        let builder = self.request_builder(client, request_data);
        claude_chat_completions_streaming(builder, handler, self.model()).await
    }
}

pub(super) async fn prepare_chat_completions(
    self_: &ClaudeClient,
    client: &ReqwestClient,
    data: ChatCompletionsData,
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

    let url = format!("{}/messages", api_base.trim_end_matches('/'));
    let body = claude_build_chat_completions_body(
        data,
        &self_.model,
        self_.config.prompt_cache.unwrap_or(true),
    )?;

    let mut request_data = RequestData::new(url, body);

    request_data.header("anthropic-version", "2023-06-01");

    if uses_oauth {
        let client_name = self_.name();
        let cc = locate_client_config(self_)?;
        let (provider, uses_stock_provider) =
            oauth::claude_oauth_provider_for_client(cc, &ALL_PROVIDER_MODELS);
        let ready = oauth::prepare_oauth_access_token(client, &*provider, client_name).await?;
        if !ready {
            bail!(
                "OAuth configured but no tokens found for '{}'. Run: 'coyote --authenticate {}' or '.authenticate' in the REPL",
                client_name,
                client_name
            );
        }
        let token = get_access_token(client_name)?;
        request_data.bearer_auth(token);
        for (key, value) in provider.extra_request_headers() {
            request_data.header(key, value);
        }
        if uses_stock_provider {
            inject_oauth_system_prompt(&mut request_data.body);
        }
    } else if let Ok(api_key) = self_.get_api_key() {
        request_data.header("x-api-key", api_key);
    } else {
        bail!(
            "No authentication configured for '{}'. Set `api_key` or use `auth: oauth` with `coyote --authenticate {}`.",
            self_.name(),
            self_.name()
        );
    }

    if let Some(context_management) = &self_.config.context_management {
        apply_context_management(&mut request_data.body, context_management);
        merge_beta_header(&mut request_data, CONTEXT_MANAGEMENT_BETA);
    }

    Ok(request_data)
}

fn resolve_api_base(self_: &ClaudeClient) -> Result<String> {
    resolve_api_base_against(self_, &ALL_PROVIDER_MODELS)
}

fn resolve_api_base_against(
    self_: &ClaudeClient,
    all_provider_models: &[ProviderModels],
) -> Result<String> {
    if let Ok(api_base) = self_.get_api_base() {
        return Ok(api_base);
    }
    let uses_config_oauth = self_.config.auth.as_deref() == Some("oauth")
        && match locate_client_config(self_) {
            Ok(cc) => oauth::config_oauth_for_client(cc, all_provider_models).is_some(),
            // Safe: oauth prepare paths bail on this locate failure before attaching any token.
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

fn locate_client_config(self_: &ClaudeClient) -> Result<&ClientConfig> {
    let client_name = self_.name();
    self_
        .app_config()
        .clients
        .iter()
        .find(|cc| {
            matches!(
                cc,
                ClientConfig::ClaudeConfig(c)
                if c.name.as_deref().unwrap_or(ClaudeClient::NAME) == client_name
            )
        })
        .ok_or_else(|| anyhow!("Could not locate ClientConfig entry for '{}'", client_name))
}

/// Anthropic requires OAuth-authenticated requests to include a Claude Code
/// system prompt prefix in order to consider a request body as "valid".
///
/// This behavior was discovered 2026-03-17.
///
/// The prefix must be in its **own** top-level system block. Concatenating it
/// with role / session content into a single block causes Anthropic to reject
/// the request with `rate_limit_error`. Any pre-existing system content is
/// preserved as additional blocks after the prefix.
fn inject_oauth_system_prompt(body: &mut Value) {
    let existing_blocks: Vec<Value> = match body.get("system") {
        Some(Value::String(s)) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": s })]
            }
        }
        Some(Value::Array(blocks)) => blocks.clone(),
        _ => Vec::new(),
    };

    let already_injected = existing_blocks
        .first()
        .and_then(|b| b.get("text").and_then(|t| t.as_str()))
        .map(|t| t == CLAUDE_CODE_PREFIX)
        .unwrap_or(false);
    if already_injected {
        return;
    }

    let mut system = vec![json!({ "type": "text", "text": CLAUDE_CODE_PREFIX })];
    system.extend(existing_blocks);
    body["system"] = Value::Array(system);
}

pub async fn claude_chat_completions(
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
    claude_extract_chat_completions(&data)
}

pub async fn claude_chat_completions_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
    _model: &Model,
) -> Result<()> {
    let mut state = ClaudeStreamState::default();
    let handle = |message: SseMessage| -> Result<bool> {
        let data: Value = serde_json::from_str(&message.data)?;
        debug!("stream-data: {data}");
        claude_handle_stream_data(&data, &mut state, handler)
    };

    sse_stream(builder, handle).await
}

/// What a Claude stream carries between frames: the tool call and the
/// thinking block being assembled from their deltas.
#[derive(Default)]
struct ClaudeStreamState {
    function_name: String,
    function_arguments: String,
    function_id: String,
    reasoning_open: bool,
    thinking_text: String,
    thinking_signature: String,
}

impl ClaudeStreamState {
    fn parse_arguments(&self) -> Result<Value> {
        if self.function_arguments.is_empty() {
            return Ok(json!({}));
        }
        self.function_arguments.parse().with_context(|| {
            format!(
                "Tool call '{}' has non-JSON arguments '{}'",
                self.function_name, self.function_arguments
            )
        })
    }
}

fn claude_handle_stream_data(
    data: &Value,
    state: &mut ClaudeStreamState,
    handler: &mut SseHandler,
) -> Result<bool> {
    if let Some(typ) = data["type"].as_str() {
        match typ {
            "content_block_start" => {
                if data["content_block"]["type"].as_str() == Some("thinking") {
                    handler.thinking_started();
                    // A block whose thinking is omitted streams only its
                    // signature, so the block opens here as well as at its
                    // first reasoning delta.
                    state.reasoning_open = true;
                }
                if let (Some("redacted_thinking"), Some(redacted_data)) = (
                    data["content_block"]["type"].as_str(),
                    data["content_block"]["data"].as_str(),
                ) {
                    handler.thinking_block(ThinkingBlock::RedactedThinking {
                        data: redacted_data.to_string(),
                    });
                }
                if let (Some("tool_use"), Some(name), Some(id)) = (
                    data["content_block"]["type"].as_str(),
                    data["content_block"]["name"].as_str(),
                    data["content_block"]["id"].as_str(),
                ) {
                    if !state.function_name.is_empty() {
                        let arguments = state.parse_arguments()?;
                        handler.tool_call(ToolCall::new(
                            state.function_name.clone(),
                            arguments,
                            Some(state.function_id.clone()),
                        ))?;
                    }
                    state.function_name = name.into();
                    state.function_arguments.clear();
                    state.function_id = id.into();
                }
            }
            "content_block_delta" => {
                if let Some(text) = data["delta"]["text"].as_str() {
                    handler.text(text)?;
                } else if let Some(text) = data["delta"]["thinking"].as_str() {
                    handler.thinking_started();
                    state.reasoning_open = true;
                    state.thinking_text.push_str(text);
                } else if let Some(signature) = data["delta"]["signature"].as_str() {
                    handler.thinking_started();
                    state.reasoning_open = true;
                    state.thinking_signature.push_str(signature);
                } else if let (true, Some(partial_json)) = (
                    !state.function_name.is_empty(),
                    data["delta"]["partial_json"].as_str(),
                ) {
                    state.function_arguments.push_str(partial_json);
                }
            }
            "content_block_stop" => {
                if mem::take(&mut state.reasoning_open) {
                    let thinking = mem::take(&mut state.thinking_text);
                    let signature = mem::take(&mut state.thinking_signature);
                    // An empty unsigned block has nothing the API would accept on replay.
                    if !thinking.is_empty() || !signature.is_empty() {
                        handler.thinking_block(ThinkingBlock::Thinking { thinking, signature });
                    }
                }
                handler.thinking_stopped();
                if !state.function_name.is_empty() {
                    let arguments = state.parse_arguments()?;
                    handler.tool_call(ToolCall::new(
                        mem::take(&mut state.function_name),
                        arguments,
                        Some(mem::take(&mut state.function_id)),
                    ))?;
                    state.function_arguments.clear();
                }
            }
            "message_start" => {
                if let Some(usage) = claude_parse_usage(&data["message"]["usage"]) {
                    debug!("token-usage: {usage:?}");
                    handler.usage(usage);
                }
            }
            "message_delta" => {
                if let Some(usage) = claude_parse_usage(&data["usage"]) {
                    debug!("token-usage: {usage:?}");
                    handler.usage(usage);
                }
                log_applied_edits(&data["context_management"]);
                if data["delta"]["stop_reason"].as_str() == Some("refusal") {
                    handler.refusal(ProviderRefusal::from_stop_details(
                        &data["delta"]["stop_details"],
                    ))?;
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

pub fn claude_build_chat_completions_body(
    data: ChatCompletionsData,
    model: &Model,
    prompt_cache: bool,
) -> Result<Value> {
    let ChatCompletionsData {
        mut messages,
        temperature,
        top_p,
        reasoning_effort,
        functions,
        stream,
        prompt_cache_ttl,
        structured_output,
        cache_leading_user_block,
        history_uses_default_ttl,
        forbid_tool_calls,
    } = data;

    let system_message = extract_system_message(&mut messages);

    let mut network_image_urls = vec![];
    let user_after_tool = model.accepts_user_after_tool();

    let messages_len = messages.len();
    let messages: Vec<Value> = messages
        .into_iter()
        .enumerate()
        .flat_map(|(i, message)| {
            let Message { role, content } = message;
            match content {
                MessageContent::Text(text) if role.is_assistant() && i != messages_len - 1 => {
                    vec![json!({ "role": role, "content": strip_think_tag(&text) })]
                }
                MessageContent::Text(text) => vec![json!({
                    "role": role,
                    "content": text,
                })],
                MessageContent::Array(list) => {
                    let content: Vec<_> = list
                        .into_iter()
                        .map(|item| match item {
                            MessageContentPart::Text { text } => {
                                json!({"type": "text", "text": text})
                            }
                            MessageContentPart::ImageUrl {
                                image_url: ImageUrl { url },
                            } => {
                                if let Some((mime_type, data)) = url
                                    .strip_prefix("data:")
                                    .and_then(|v| v.split_once(";base64,"))
                                {
                                    json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": mime_type,
                                            "data": data,
                                        }
                                    })
                                } else {
                                    network_image_urls.push(url.clone());
                                    json!({ "url": url })
                                }
                            }
                        })
                        .collect();
                    vec![json!({
                        "role": role,
                        "content": content,
                    })]
                }
                MessageContent::ToolCalls(MessageContentToolCalls {
                    tool_results,
                    text,
                    sequence,
                    round_starts,
                }) => {
                    // The user's mid-turn text goes after every tool_result
                    // of its round's user message: the API rejects text ahead
                    // of a tool_result.
                    let user_text_block = |text: String| json!({"type": "text", "text": text});
                    if !sequence {
                        let mut assistant_parts = vec![];
                        let mut user_parts = vec![];
                        for (index, tool_result) in tool_results.iter().enumerate() {
                            for block in &tool_result.thinking {
                                // Only Anthropic thinking blocks replay here;
                                // Responses reasoning items (and any future
                                // variant) are dropped.
                                if matches!(
                                    block,
                                    ThinkingBlock::Thinking { .. }
                                        | ThinkingBlock::RedactedThinking { .. }
                                ) {
                                    assistant_parts.push(json!(block));
                                }
                            }
                            let round_text = if index == 0 && !text.is_empty() {
                                Some(text.as_str())
                            } else {
                                tool_result.text.as_deref()
                            };
                            if let Some(round_text) = round_text {
                                let round_text = strip_think_tag(round_text);
                                let round_text = round_text.trim();
                                if !round_text.is_empty() {
                                    assistant_parts.push(json!({
                                        "type": "text",
                                        "text": round_text,
                                    }))
                                }
                            }
                            assistant_parts.push(json!({
                                "type": "tool_use",
                                "id": tool_result.call.id,
                                "name": tool_result.call.name,
                                "input": tool_result.call.arguments,
                            }));
                            user_parts.push(json!({
                                "type": "tool_result",
                                "tool_use_id": tool_result.call.id,
                                "content": claude_tool_result_content(tool_result),
                            }));
                        }
                        if user_after_tool {
                            user_parts.extend(
                                tool_results
                                    .iter()
                                    .filter_map(ToolResult::user_turn_text)
                                    .map(user_text_block),
                            );
                        }
                        // Empty tool_results (reachable via deserialized sessions) must not emit an empty pair.
                        if assistant_parts.is_empty() {
                            vec![]
                        } else {
                            vec![
                                json!({ "role": "assistant", "content": assistant_parts }),
                                json!({ "role": "user", "content": user_parts }),
                            ]
                        }
                    } else {
                        // One pair per round: Claude can reuse tool_use IDs across API calls.
                        // Round boundaries are recorded in `round_starts` at merge time.
                        // Splitting per round also keeps the serialized history append-only
                        // across tool-loop iterations, so prefix-based prompt caching keeps
                        // hitting on earlier rounds instead of rewriting them every request.
                        // Sessions recorded before round tracking carry no `round_starts`;
                        // for those, fall back to the presence of round text, plus an ID
                        // backstop: split whenever a tool_use ID would repeat within the
                        // current assistant message — the API rejects duplicate tool_use
                        // IDs in a single message.
                        let mut messages = vec![];
                        let mut assistant_parts: Vec<Value> = vec![];
                        let mut user_parts: Vec<Value> = vec![];
                        let mut pending_user_text: Vec<String> = vec![];
                        let mut chunk_ids: HashSet<&str> = HashSet::new();
                        for (index, tool_result) in tool_results.iter().enumerate() {
                            let id_collision = tool_result
                                .call
                                .id
                                .as_deref()
                                .is_some_and(|id| chunk_ids.contains(id));
                            if index > 0
                                && (round_starts.contains(&index)
                                    || tool_result.text.is_some()
                                    || id_collision)
                            {
                                messages.push(
                                    json!({ "role": "assistant", "content": assistant_parts }),
                                );
                                user_parts.extend(pending_user_text.drain(..).map(user_text_block));
                                messages.push(json!({ "role": "user", "content": user_parts }));
                                assistant_parts = vec![];
                                user_parts = vec![];
                                chunk_ids.clear();
                            }
                            if let Some(id) = tool_result.call.id.as_deref() {
                                chunk_ids.insert(id);
                            }
                            for block in &tool_result.thinking {
                                // Only Anthropic thinking blocks replay here;
                                // Responses reasoning items (and any future
                                // variant) are dropped.
                                if matches!(
                                    block,
                                    ThinkingBlock::Thinking { .. }
                                        | ThinkingBlock::RedactedThinking { .. }
                                ) {
                                    assistant_parts.push(json!(block));
                                }
                            }
                            let round_text = if index == 0 && !text.is_empty() {
                                Some(text.as_str())
                            } else {
                                tool_result.text.as_deref()
                            };
                            if let Some(round_text) = round_text {
                                let round_text = strip_think_tag(round_text);
                                let round_text = round_text.trim();
                                if !round_text.is_empty() {
                                    assistant_parts.push(json!({
                                        "type": "text",
                                        "text": round_text,
                                    }))
                                }
                            }
                            assistant_parts.push(json!({
                                "type": "tool_use",
                                "id": tool_result.call.id,
                                "name": tool_result.call.name,
                                "input": tool_result.call.arguments,
                            }));
                            user_parts.push(json!({
                                "type": "tool_result",
                                "tool_use_id": tool_result.call.id,
                                "content": claude_tool_result_content(tool_result),
                            }));
                            if user_after_tool {
                                pending_user_text.extend(tool_result.user_turn_text());
                            }
                        }
                        if !assistant_parts.is_empty() {
                            messages
                                .push(json!({ "role": "assistant", "content": assistant_parts }));
                            user_parts.extend(pending_user_text.drain(..).map(user_text_block));
                            messages.push(json!({ "role": "user", "content": user_parts }));
                        }
                        messages
                    }
                }
            }
        })
        .collect();

    if !network_image_urls.is_empty() {
        bail!(
            "The model does not support network images: {:?}",
            network_image_urls
        );
    }

    let mut body = json!({
        "model": model.real_name(),
        "messages": messages,
    });
    if let Some(v) = system_message {
        body["system"] = v.into();
    }
    if let Some(v) = model.max_tokens_param() {
        body["max_tokens"] = v.into();
    }
    if let Some(v) = temperature {
        body["temperature"] = v.into();
    }
    if let Some(v) = top_p {
        body["top_p"] = v.into();
    }
    if let Some(v) = reasoning_effort {
        body["output_config"]["effort"] = v.into();
    }
    if let Some(StructuredOutputSpec { schema, .. }) = structured_output {
        body["output_config"]["format"] = json!({
            "type": "json_schema",
            "schema": convert_schema(&schema, SchemaDialect::Anthropic),
        });
    }
    if stream {
        body["stream"] = true.into();
    }
    if let Some(functions) = functions {
        body["tools"] = functions
            .iter()
            .map(|v| {
								if v.parameters.is_empty_properties() {
									json!({
                    "name": v.name,
                    "description": v.description,
										"input_schema": { "type": "object", "properties": {}, "required": [] },
                	})
								} else {
									json!({
											"name": v.name,
											"description": v.description,
											"input_schema": v.parameters,
									})
								}
						})
					.collect();
    }
    if forbid_tool_calls {
        body["tool_choice"] = json!({ "type": "none" });
    }
    if prompt_cache {
        // A changed tool_choice invalidates the cached message blocks (tools
        // and system survive), so a history mark on a text-only request would
        // pay for a cache write that the next request cannot read.
        apply_prompt_cache_breakpoints(
            &mut body,
            prompt_cache_ttl.as_deref(),
            cache_leading_user_block && !forbid_tool_calls,
            history_uses_default_ttl,
            !forbid_tool_calls,
        );
    }
    Ok(body)
}

/// Anthropic only accepts tool-result images inside the `tool_result` block,
/// so attachments turn `content` into a block array. Results without
/// attachments keep the plain string form. An image the user sent mid-turn
/// follows a text block saying so.
fn claude_tool_result_content(tool_result: &ToolResult) -> Value {
    let text = tool_result.output.to_string();
    if tool_result.attachments.is_empty() {
        return Value::String(text);
    }
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for (label, attachment) in tool_result.user_labeled_attachments() {
        if let Some(label) = label {
            blocks.push(json!({ "type": "text", "text": label }));
        }
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": attachment.mime_type,
                "data": attachment.data,
            }
        }));
    }
    Value::Array(blocks)
}

/// Anthropic allows at most 4 cache_control breakpoints; all four are spent
/// here: the last tool, the system prompt, and the last two user messages.
/// Two moving breakpoints guarantee a cache read every turn: turn N+1's
/// second-to-last breakpoint sits exactly where turn N's last one was.
///
/// `ttl` goes on all four breakpoints. Anthropic only requires TTLs to be
/// non-increasing from tools through system to messages, so a uniform TTL is
/// valid. The history is most of the prompt, and a 5-minute entry on it
/// expires whenever a turn waits longer (a slow tool, a blocking collect),
/// which forces a full rewrite at the write price on the next request.
/// `history_uses_default_ttl` opts out of that for the two moving
/// breakpoints, which then omit `ttl`; the stable ones keep it, and coming
/// first they keep the TTLs non-increasing.
///
/// With `cache_leading_user_block`, the first block of the first user
/// message (a prefix shared by sibling calls) takes a breakpoint. When the
/// system prompt is marked, the tools mark is the one given up for it: tools
/// come before the system prompt, so the system breakpoint caches them too.
/// A moving breakpoint landing on that same block leaves its mark in place.
///
/// Without `mark_history` only the tools and the system prompt are marked.
fn apply_prompt_cache_breakpoints(
    body: &mut Value,
    ttl: Option<&str>,
    cache_leading_user_block: bool,
    history_uses_default_ttl: bool,
    mark_history: bool,
) {
    let cache_control = match ttl {
        Some(ttl) => json!({ "type": "ephemeral", "ttl": ttl }),
        None => json!({ "type": "ephemeral" }),
    };
    let history_cache_control = if history_uses_default_ttl {
        json!({ "type": "ephemeral" })
    } else {
        cache_control.clone()
    };
    let system_marked = if let Some(text) = body["system"].as_str().map(str::to_string) {
        body["system"] = json!([{
            "type": "text",
            "text": text,
            "cache_control": cache_control.clone(),
        }]);
        true
    } else {
        false
    };
    let prefix_marked = cache_leading_user_block
        && body
            .get_mut("messages")
            .and_then(|v| v.as_array_mut())
            .and_then(|messages| messages.iter_mut().find(|m| m["role"] == "user"))
            .and_then(|message| message["content"].as_array_mut())
            .and_then(|blocks| blocks.first_mut())
            .map(|block| block["cache_control"] = cache_control.clone())
            .is_some();
    if !(system_marked && prefix_marked)
        && let Some(tool) = body
            .get_mut("tools")
            .and_then(|v| v.as_array_mut())
            .and_then(|v| v.last_mut())
    {
        tool["cache_control"] = cache_control.clone();
    }
    if !mark_history {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(|v| v.as_array_mut()) else {
        return;
    };
    let mut remaining = 2;
    for message in messages.iter_mut().rev() {
        if remaining == 0 {
            break;
        }
        if message["role"] != "user" {
            continue;
        }
        if let Some(text) = message["content"].as_str().map(str::to_string) {
            message["content"] = json!([{ "type": "text", "text": text }]);
        }
        if let Some(block) = message["content"].as_array_mut().and_then(|v| v.last_mut()) {
            if block.get("cache_control").is_none() {
                block["cache_control"] = history_cache_control.clone();
            }
            remaining -= 1;
        }
    }
}

fn claude_parse_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }

    Some(TokenUsage {
        input_tokens: usage["input_tokens"].as_u64(),
        output_tokens: usage["output_tokens"].as_u64(),
        cache_creation_input_tokens: usage["cache_creation_input_tokens"].as_u64(),
        cache_read_input_tokens: usage["cache_read_input_tokens"].as_u64(),
        cache_creation_1h_input_tokens: usage["cache_creation"]["ephemeral_1h_input_tokens"]
            .as_u64(),
    })
}

pub fn claude_extract_chat_completions(data: &Value) -> Result<ChatCompletionsOutput> {
    log_applied_edits(&data["context_management"]);
    let mut text = String::new();
    let mut tool_calls = vec![];
    let mut thinking = vec![];
    if let Some(list) = data["content"].as_array() {
        for item in list {
            match item["type"].as_str() {
                Some("thinking") => {
                    let text = item["thinking"].as_str().unwrap_or_default();
                    let signature = item["signature"].as_str().unwrap_or_default();
                    if !text.is_empty() || !signature.is_empty() {
                        thinking.push(ThinkingBlock::Thinking {
                            thinking: text.to_string(),
                            signature: signature.to_string(),
                        });
                    }
                }
                Some("redacted_thinking") => {
                    if let Some(v) = item["data"].as_str() {
                        thinking.push(ThinkingBlock::RedactedThinking {
                            data: v.to_string(),
                        });
                    }
                }
                Some("text") => {
                    if let Some(v) = item["text"].as_str() {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(v);
                    }
                }
                Some("tool_use") => {
                    if let (Some(name), Some(input), Some(id)) = (
                        item["name"].as_str(),
                        item.get("input"),
                        item["id"].as_str(),
                    ) {
                        tool_calls.push(ToolCall::new(
                            name.to_string(),
                            input.clone(),
                            Some(id.to_string()),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    let refusal = (data["stop_reason"].as_str() == Some("refusal"))
        .then(|| ProviderRefusal::from_stop_details(&data["stop_details"]));
    let output = ChatCompletionsOutput {
        text: text.to_string(),
        tool_calls,
        thinking,
        usage: claude_parse_usage(&data["usage"]),
        refusal,
        ..Default::default()
    };
    finish_extract(data, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::access_token::set_access_token;
    use crate::config::AppConfig;
    use crate::function::{FunctionDeclaration, ImageAttachment, ToolCall, ToolResult};
    use chrono::Utc;
    use std::sync::Arc;

    fn tool_result(id: &str, text: Option<&str>) -> ToolResult {
        ToolResult {
            call: ToolCall::new("fs_read".into(), json!({"path": "x"}), Some(id.into())),
            output: json!("ok"),
            text: text.map(|t| t.to_string()),
            thinking: vec![],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        }
    }

    fn png_attachment(data: &str) -> ImageAttachment {
        ImageAttachment {
            source: "/tmp/a.png".into(),
            mime_type: "image/png".into(),
            data: data.into(),
        }
    }

    fn image_tool_result(id: &str, attachments: Vec<ImageAttachment>) -> ToolResult {
        tool_result(id, None).with_attachments(attachments)
    }

    fn png_block(data: &str) -> Value {
        json!({
            "type": "image",
            "source": { "type": "base64", "media_type": "image/png", "data": data }
        })
    }

    fn expected_image_content() -> Value {
        json!([{ "type": "text", "text": "\"ok\"" }, png_block("aGVsbG8=")])
    }

    fn tool_result_blocks(body: &Value, message: usize) -> Vec<Value> {
        body["messages"][message]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["type"] == "tool_result")
            .cloned()
            .collect()
    }

    #[test]
    fn interleaved_user_parts_keep_their_order() {
        let body = claude_build_chat_completions_body(
            interleaved_user_data(),
            &Model::new("claude", "claude-test"),
            false,
        )
        .unwrap();

        let image = |media_type: &str, data: &str| {
            json!({
                "type": "image",
                "source": { "type": "base64", "media_type": media_type, "data": data },
            })
        };
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                { "type": "text", "text": "before" },
                image("image/png", "QQ=="),
                { "type": "text", "text": "after" },
                image("image/jpeg", "Qg=="),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn interleaved_user_parts_keep_their_order_with_prompt_cache() {
        let body = claude_build_chat_completions_body(
            interleaved_user_data(),
            &Model::new("claude", "claude-test"),
            true,
        )
        .unwrap();

        let content = body["messages"][0]["content"].as_array().unwrap();
        let kinds: Vec<_> = content.iter().map(|block| block["type"].clone()).collect();
        assert_eq!(kinds, vec!["text", "image", "text", "image"], "body: {body}");
        assert_eq!(content[0]["text"], "before");
        assert_eq!(content[1]["source"]["data"], "QQ==");
        assert_eq!(content[2]["text"], "after");
        assert_eq!(content[3]["source"]["data"], "Qg==");
        let marked: Vec<_> = content
            .iter()
            .map(|block| block.get("cache_control").is_some())
            .collect();
        assert_eq!(marked, vec![false, false, false, true], "body: {body}");
        assert_eq!(
            content[3]["cache_control"],
            json!({ "type": "ephemeral" }),
            "body: {body}"
        );
    }

    fn build_body_with(
        tool_results: Vec<ToolResult>,
        text: &str,
        sequence: bool,
        prompt_cache: bool,
    ) -> Value {
        build_body_for("claude-test", tool_results, text, sequence, vec![], prompt_cache)
    }

    fn build_body(tool_results: Vec<ToolResult>, prompt_cache: bool) -> Value {
        build_body_with(tool_results, "", true, prompt_cache)
    }

    fn build_body_rounds(tool_results: Vec<ToolResult>, round_starts: Vec<usize>) -> Value {
        build_body_for("claude-test", tool_results, "", true, round_starts, false)
    }

    fn build_body_for(
        model_name: &str,
        tool_results: Vec<ToolResult>,
        text: &str,
        sequence: bool,
        round_starts: Vec<usize>,
        prompt_cache: bool,
    ) -> Value {
        build_body_for_model(
            &Model::new("claude", model_name),
            tool_results,
            text,
            sequence,
            round_starts,
            prompt_cache,
        )
    }

    fn build_body_for_model(
        model: &Model,
        tool_results: Vec<ToolResult>,
        text: &str,
        sequence: bool,
        round_starts: Vec<usize>,
        prompt_cache: bool,
    ) -> Value {
        let data = ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::User, MessageContent::Text("hello".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::ToolCalls(MessageContentToolCalls {
                        tool_results,
                        text: text.to_string(),
                        sequence,
                        round_starts,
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
        claude_build_chat_completions_body(data, model, prompt_cache).unwrap()
    }

    fn multi_turn_data(
        functions: Option<Vec<FunctionDeclaration>>,
        prompt_cache_ttl: Option<&str>,
    ) -> ChatCompletionsData {
        ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::System, MessageContent::Text("sys".to_string())),
                Message::new(MessageRole::User, MessageContent::Text("first".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::Text("reply".to_string()),
                ),
                Message::new(
                    MessageRole::User,
                    MessageContent::Text("second".to_string()),
                ),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::Text("reply2".to_string()),
                ),
                Message::new(MessageRole::User, MessageContent::Text("third".to_string())),
            ],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions,
            stream: false,
            prompt_cache_ttl: prompt_cache_ttl.map(str::to_string),
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        }
    }

    fn function_declaration(name: &str) -> FunctionDeclaration {
        FunctionDeclaration {
            name: name.to_string(),
            description: format!("{name} description"),
            parameters: Default::default(),
            agent: false,
        }
    }

    fn assert_unique_tool_use_ids_per_message(body: &Value) {
        for message in body["messages"].as_array().unwrap() {
            let Some(content) = message["content"].as_array() else {
                continue;
            };
            let mut seen = HashSet::new();
            for block in content {
                if block["type"] == "tool_use" {
                    let id = block["id"].as_str().unwrap();
                    assert!(
                        seen.insert(id.to_string()),
                        "duplicate tool_use id `{id}` within a single assistant message: {message}"
                    );
                }
            }
        }
    }

    #[test]
    fn sequence_splits_on_round_text() {
        let body = build_body(
            vec![
                tool_result("toolu_A", None),
                tool_result("toolu_B", None),
                tool_result("toolu_C", Some("running another tool")),
            ],
            false,
        );

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 5, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    /// Regression: tool-loop rounds where the model emitted no narration text
    /// (the norm with thinking models) must still serialize as one
    /// assistant/user pair per round. Collapsing them into one growing pair
    /// rewrites the whole accumulated history on every request, which defeats
    /// prefix-based prompt caching (cache reads stall at the system prompt).
    #[test]
    fn sequence_splits_on_round_starts_without_text() {
        let body = build_body_rounds(
            vec![
                tool_result("toolu_A", None),
                tool_result("toolu_B", None),
                tool_result("toolu_C", None),
            ],
            vec![1, 2],
        );

        let messages = body["messages"].as_array().unwrap();

        // user + 3 × (assistant, user) — one pair per round.
        assert_eq!(messages.len(), 7, "body: {body}");
        for pair in messages[1..].chunks(2) {
            assert_eq!(pair[0]["role"], "assistant", "body: {body}");
            assert_eq!(pair[0]["content"].as_array().unwrap().len(), 1);
            assert_eq!(pair[1]["role"], "user", "body: {body}");
        }
        assert_unique_tool_use_ids_per_message(&body);
    }

    /// The serialized history must be append-only across tool-loop
    /// iterations: request N+1's messages must start with exactly request N's
    /// messages, so the prompt-cache prefix keeps matching and the cache read
    /// grows monotonically instead of re-writing every round each request.
    #[test]
    fn round_history_is_append_only_across_iterations() {
        let two = build_body_rounds(
            vec![tool_result("toolu_A", None), tool_result("toolu_B", None)],
            vec![1],
        );
        let three = build_body_rounds(
            vec![
                tool_result("toolu_A", None),
                tool_result("toolu_B", None),
                tool_result("toolu_C", None),
            ],
            vec![1, 2],
        );

        let two_messages = two["messages"].as_array().unwrap();
        let three_messages = three["messages"].as_array().unwrap();

        assert_eq!(
            &three_messages[..two_messages.len()],
            &two_messages[..],
            "two: {two}, three: {three}"
        );
    }

    #[test]
    fn sequence_splits_on_reused_id_in_textless_round() {
        let body = build_body(
            vec![
                tool_result("toolu_A", None),
                tool_result("toolu_B", None),
                tool_result("toolu_A", None),
            ],
            false,
        );

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 5, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    /// Legacy sessions recorded before round tracking carry no
    /// `round_starts`; without a text marker or an ID collision their
    /// textless rounds still serialize merged (the pre-round-tracking shape).
    #[test]
    fn sequence_keeps_textless_rounds_merged_when_ids_are_unique() {
        let body = build_body(
            vec![
                tool_result("toolu_A", None),
                tool_result("toolu_B", None),
                tool_result("toolu_C", None),
            ],
            false,
        );

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 3, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    #[test]
    fn non_sequence_emits_assistant_user_pair() {
        let body = build_body_with(
            vec![tool_result("toolu_A", None), tool_result("toolu_B", None)],
            "",
            false,
            false,
        );

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 3, "body: {body}");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn non_sequence_empty_tool_results_emits_no_messages() {
        let body = build_body_with(vec![], "leftover text", false, false);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    #[test]
    fn sequence_empty_tool_results_emits_no_messages() {
        let body = build_body_with(vec![], "leftover text", true, false);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    #[test]
    fn replays_only_anthropic_thinking_blocks() {
        let mixed = ToolResult {
            call: ToolCall::new(
                "fs_read".into(),
                json!({"path": "x"}),
                Some("toolu_A".into()),
            ),
            output: json!("ok"),
            text: None,
            thinking: vec![
                ThinkingBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: "sig123".into(),
                },
                ThinkingBlock::RedactedThinking {
                    data: "b64data".into(),
                },
                ThinkingBlock::Reasoning {
                    id: "rs_1".into(),
                    summary: json!([{ "type": "summary_text", "text": "thinking" }]),
                    encrypted_content: Some("enc123".into()),
                },
            ],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        };

        for sequence in [false, true] {
            let body = build_body_with(vec![mixed.clone()], "", sequence, false);

            let content = body["messages"][1]["content"].as_array().unwrap();
            let types: Vec<_> = content
                .iter()
                .map(|block| block["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                types,
                ["thinking", "redacted_thinking", "tool_use"],
                "body: {body}"
            );
        }
    }

    /// The system block, the last tool and the two message breakpoints all
    /// carry `cache_control`.
    fn assert_breakpoints(body: &Value, cache_control: &Value) {
        let tools = body["tools"].as_array().unwrap();
        assert!(tools[0].get("cache_control").is_none(), "body: {body}");
        assert_eq!(&tools[1]["cache_control"], cache_control, "body: {body}");

        let system = body["system"].as_array().unwrap();
        assert_eq!(system.last().unwrap()["text"], "sys");
        assert_eq!(&system.last().unwrap()["cache_control"], cache_control);

        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages[0]["content"].is_string(),
            "older user messages stay untouched: {body}"
        );
        for idx in [2, 4] {
            let blocks = messages[idx]["content"].as_array().unwrap();
            let last = blocks.last().unwrap();
            assert_eq!(last["type"], "text", "body: {body}");
            assert_eq!(&last["cache_control"], cache_control, "body: {body}");
        }
    }

    #[test]
    fn prompt_cache_places_breakpoints() {
        let functions = vec![function_declaration("a"), function_declaration("b")];
        let body = claude_build_chat_completions_body(
            multi_turn_data(Some(functions), None),
            &Model::new("claude", "claude-test"),
            true,
        )
        .unwrap();

        assert_breakpoints(&body, &json!({ "type": "ephemeral" }));
        assert!(!body.to_string().contains("ttl"), "body: {body}");
    }

    #[test]
    fn prompt_cache_ttl_marks_every_breakpoint() {
        let functions = vec![function_declaration("a"), function_declaration("b")];
        let body = claude_build_chat_completions_body(
            multi_turn_data(Some(functions), Some("1h")),
            &Model::new("claude", "claude-test"),
            true,
        )
        .unwrap();

        assert_breakpoints(&body, &json!({ "type": "ephemeral", "ttl": "1h" }));
        assert_eq!(body.to_string().matches("\"ttl\"").count(), 4, "body: {body}");
    }

    #[test]
    fn a_text_only_request_forbids_tools_and_marks_no_message() {
        let functions = vec![function_declaration("a"), function_declaration("b")];
        let data = ChatCompletionsData {
            forbid_tool_calls: true,
            cache_leading_user_block: true,
            ..multi_turn_data(Some(functions), Some("1h"))
        };
        let body =
            claude_build_chat_completions_body(data, &Model::new("claude", "claude-test"), true)
                .unwrap();

        assert_eq!(body["tool_choice"], json!({ "type": "none" }), "body: {body}");
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2, "body: {body}");
        assert!(tools[1]["cache_control"].is_object(), "body: {body}");
        let system = body["system"].as_array().unwrap();
        assert!(system.last().unwrap()["cache_control"].is_object(), "body: {body}");
        assert!(
            !body["messages"].to_string().contains("cache_control"),
            "body: {body}"
        );
    }

    #[test]
    fn a_request_with_tools_allowed_sends_no_tool_choice() {
        let functions = vec![function_declaration("a")];
        let body = claude_build_chat_completions_body(
            multi_turn_data(Some(functions), None),
            &Model::new("claude", "claude-test"),
            true,
        )
        .unwrap();

        assert!(body.get("tool_choice").is_none(), "body: {body}");
    }

    #[test]
    fn an_expanded_forced_reply_follows_its_round_in_sequence_mode() {
        let mut asked = tool_result("toolu_B", None);
        asked.user_messages = vec!["status?".into()];
        asked.forced_reply = Some("Working on it.".into());
        let mut messages = vec![
            Message::new(MessageRole::User, MessageContent::Text("hello".into())),
            Message::new(
                MessageRole::Assistant,
                MessageContent::ToolCalls(MessageContentToolCalls {
                    tool_results: vec![
                        tool_result("toolu_A", None),
                        asked,
                        tool_result("toolu_C", None),
                    ],
                    text: String::new(),
                    sequence: true,
                    round_starts: vec![1, 2],
                }),
            ),
        ];
        crate::client::expand_forced_replies(&mut messages);
        let data = ChatCompletionsData {
            messages,
            ..multi_turn_data(Some(vec![function_declaration("fs_read")]), None)
        };
        let body =
            claude_build_chat_completions_body(data, &Model::new("claude", "claude-test"), false)
                .unwrap();

        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        for pair in roles.windows(2) {
            assert_ne!(pair[0], pair[1], "roles must alternate: {body}");
        }
        let reply_at = messages
            .iter()
            .position(|m| m.to_string().contains("Working on it."))
            .unwrap();
        assert_eq!(roles[reply_at], "assistant", "body: {body}");
        let before = &messages[reply_at - 1]["content"];
        assert_eq!(before[0]["tool_use_id"], "toolu_B", "body: {body}");
        assert!(
            messages[reply_at + 1]
                .to_string()
                .contains("Continue the task where you left off"),
            "body: {body}"
        );
        assert_eq!(
            messages.last().unwrap()["content"][0]["tool_use_id"],
            "toolu_C",
            "body: {body}"
        );
    }

    fn breakpoint_fixture() -> Value {
        json!({
            "system": "sys",
            "tools": [{ "name": "a" }, { "name": "b" }],
            "messages": [
                { "role": "user", "content": "first" },
                { "role": "assistant", "content": "reply" },
                { "role": "user", "content": "second" },
            ],
        })
    }

    #[test]
    fn prompt_cache_breakpoints_exact_shape_without_ttl() {
        let mut body = breakpoint_fixture();
        apply_prompt_cache_breakpoints(&mut body, None, false, false, true);
        assert_eq!(
            body,
            json!({
                "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral" } }],
                "tools": [{ "name": "a" }, { "name": "b", "cache_control": { "type": "ephemeral" } }],
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "first", "cache_control": { "type": "ephemeral" } }] },
                    { "role": "assistant", "content": "reply" },
                    { "role": "user", "content": [{ "type": "text", "text": "second", "cache_control": { "type": "ephemeral" } }] },
                ],
            })
        );
    }

    #[test]
    fn prompt_cache_breakpoints_exact_shape_with_ttl() {
        let mut body = breakpoint_fixture();
        apply_prompt_cache_breakpoints(&mut body, Some("1h"), false, false, true);
        assert_eq!(
            body,
            json!({
                "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
                "tools": [{ "name": "a" }, { "name": "b", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "first", "cache_control": { "type": "ephemeral", "ttl": "1h" } }] },
                    { "role": "assistant", "content": "reply" },
                    { "role": "user", "content": [{ "type": "text", "text": "second", "cache_control": { "type": "ephemeral", "ttl": "1h" } }] },
                ],
            })
        );
    }

    #[test]
    fn prompt_cache_breakpoints_exact_shape_with_default_ttl_history() {
        let mut body = breakpoint_fixture();
        apply_prompt_cache_breakpoints(&mut body, Some("1h"), false, true, true);
        assert_eq!(
            body,
            json!({
                "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
                "tools": [{ "name": "a" }, { "name": "b", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "first", "cache_control": { "type": "ephemeral" } }] },
                    { "role": "assistant", "content": "reply" },
                    { "role": "user", "content": [{ "type": "text", "text": "second", "cache_control": { "type": "ephemeral" } }] },
                ],
            })
        );
    }

    #[test]
    fn prompt_cache_breakpoints_keep_the_leading_block_ttl_with_default_ttl_history() {
        let mut body = json!({
            "system": "sys",
            "tools": [{ "name": "a" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "shared" }, { "type": "text", "text": "item" }] },
                { "role": "assistant", "content": "reply" },
                { "role": "user", "content": "more" },
            ],
        });
        apply_prompt_cache_breakpoints(&mut body, Some("1h"), true, true, true);
        assert_eq!(
            body,
            json!({
                "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
                "tools": [{ "name": "a" }],
                "messages": [
                    { "role": "user", "content": [
                        { "type": "text", "text": "shared", "cache_control": { "type": "ephemeral", "ttl": "1h" } },
                        { "type": "text", "text": "item", "cache_control": { "type": "ephemeral" } },
                    ] },
                    { "role": "assistant", "content": "reply" },
                    { "role": "user", "content": [{ "type": "text", "text": "more", "cache_control": { "type": "ephemeral" } }] },
                ],
            })
        );
    }

    #[test]
    fn moving_breakpoint_on_the_leading_block_keeps_its_ttl() {
        let mut body = json!({
            "system": "sys",
            "tools": [{ "name": "a" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "shared" }] },
            ],
        });
        apply_prompt_cache_breakpoints(&mut body, Some("1h"), true, true, true);

        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" }),
            "body: {body}"
        );
        assert!(body.to_string().matches("cache_control").count() <= 4);
    }

    /// A first user message of [shared prefix, item text], then `later_turns`
    /// assistant/user pairs.
    fn leading_block_data(system: bool, later_turns: usize) -> ChatCompletionsData {
        let mut messages = vec![];
        if system {
            messages.push(Message::new(
                MessageRole::System,
                MessageContent::Text("sys".to_string()),
            ));
        }
        messages.push(Message::new(
            MessageRole::User,
            MessageContent::Array(vec![
                MessageContentPart::Text {
                    text: "shared".to_string(),
                },
                MessageContentPart::Text {
                    text: "item".to_string(),
                },
            ]),
        ));
        for turn in 0..later_turns {
            messages.push(Message::new(
                MessageRole::Assistant,
                MessageContent::Text(format!("reply {turn}")),
            ));
            messages.push(Message::new(
                MessageRole::User,
                MessageContent::Text(format!("more {turn}")),
            ));
        }
        ChatCompletionsData {
            messages,
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: Some(vec![function_declaration("a"), function_declaration("b")]),
            stream: false,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: true,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        }
    }

    fn leading_block_body(system: bool, later_turns: usize) -> Value {
        claude_build_chat_completions_body(
            leading_block_data(system, later_turns),
            &Model::new("claude", "claude-test"),
            true,
        )
        .unwrap()
    }

    #[test]
    fn leading_user_block_is_marked_on_the_first_turn_in_place_of_tools() {
        let body = leading_block_body(true, 0);

        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["text"], "shared", "body: {body}");
        assert_eq!(blocks[0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(blocks[1]["cache_control"], json!({ "type": "ephemeral" }));
        assert!(body["system"][0]["cache_control"].is_object(), "body: {body}");
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool.get("cache_control").is_none()),
            "body: {body}"
        );
        assert_eq!(body.to_string().matches("cache_control").count(), 3);
    }

    #[test]
    fn leading_user_block_keeps_its_mark_on_later_turns_within_four() {
        let body = leading_block_body(true, 2);

        let messages = body["messages"].as_array().unwrap();
        let first = messages[0]["content"].as_array().unwrap();
        assert!(first[0]["cache_control"].is_object(), "body: {body}");
        assert!(first[1].get("cache_control").is_none(), "body: {body}");
        for idx in [2, 4] {
            let last = messages[idx]["content"].as_array().unwrap().last().unwrap();
            assert!(last["cache_control"].is_object(), "body: {body}");
        }
        assert!(body["system"][0]["cache_control"].is_object(), "body: {body}");
        assert_eq!(body.to_string().matches("cache_control").count(), 4);
    }

    #[test]
    fn leading_user_block_keeps_the_tools_mark_without_a_system_prompt() {
        let body = leading_block_body(false, 2);

        assert!(body.get("system").is_none(), "body: {body}");
        assert!(
            body["tools"].as_array().unwrap().last().unwrap()["cache_control"].is_object(),
            "body: {body}"
        );
        assert!(
            body["messages"][0]["content"][0]["cache_control"].is_object(),
            "body: {body}"
        );
        assert_eq!(body.to_string().matches("cache_control").count(), 4);
    }

    #[test]
    fn cache_breakpoints_never_exceed_four_in_any_combination() {
        for history_default in [false, true] {
            for system in [false, true] {
                for leading in [false, true] {
                    for user_turns in 1..=3usize {
                        for first_as_string in [false, true] {
                            let mut data = leading_block_data(system, user_turns - 1);
                            data.cache_leading_user_block = leading;
                            data.prompt_cache_ttl = history_default.then(|| "1h".to_string());
                            data.history_uses_default_ttl = history_default;
                            if first_as_string {
                                let first = data
                                    .messages
                                    .iter_mut()
                                    .find(|m| m.role == MessageRole::User)
                                    .unwrap();
                                first.content = MessageContent::Text("shared item".to_string());
                            }
                            let body = claude_build_chat_completions_body(
                                data,
                                &Model::new("claude", "claude-test"),
                                true,
                            )
                            .unwrap();

                            // A string first message has no separate leading
                            // block to mark, so the tools keep their mark.
                            let prefix_marked = leading && !first_as_string;
                            let expected = usize::from(!(system && prefix_marked))
                                + usize::from(system)
                                + usize::from(prefix_marked)
                                + user_turns.min(2);
                            let count = body.to_string().matches("cache_control").count();
                            assert_eq!(count, expected, "body: {body}");
                            assert!(count <= 4, "body: {body}");
                            assert_eq!(
                                body["messages"][0]["content"][0]
                                    .get("cache_control")
                                    .is_some(),
                                prefix_marked || (first_as_string && user_turns <= 2),
                                "body: {body}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn prompt_cache_marks_last_tool_result_block() {
        let body = build_body(
            vec![tool_result("toolu_A", None), tool_result("toolu_B", None)],
            true,
        );

        assert!(body.get("system").is_none(), "body: {body}");
        assert!(body.get("tools").is_none(), "body: {body}");

        let cache_control = json!({ "type": "ephemeral" });
        let messages = body["messages"].as_array().unwrap();
        let last_blocks = messages.last().unwrap()["content"].as_array().unwrap();
        let last_block = last_blocks.last().unwrap();
        assert_eq!(last_block["type"], "tool_result", "body: {body}");
        assert_eq!(last_block["cache_control"], cache_control);
        assert!(last_blocks[0].get("cache_control").is_none());

        let first_blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(first_blocks.last().unwrap()["type"], "text");
        assert_eq!(first_blocks.last().unwrap()["cache_control"], cache_control);
    }

    #[test]
    fn prompt_cache_disabled_leaves_body_unchanged() {
        let functions = vec![function_declaration("a")];
        let body = claude_build_chat_completions_body(
            multi_turn_data(Some(functions), None),
            &Model::new("claude", "claude-test"),
            false,
        )
        .unwrap();

        assert!(body["system"].is_string(), "body: {body}");
        assert!(!body.to_string().contains("cache_control"), "body: {body}");
    }

    #[test]
    fn tool_result_without_attachments_keeps_string_content() {
        for sequence in [false, true] {
            let body = build_body_with(vec![tool_result("toolu_A", None)], "", sequence, false);

            let blocks = tool_result_blocks(&body, 2);
            assert_eq!(
                blocks,
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": "toolu_A",
                    "content": "\"ok\"",
                })],
                "body: {body}"
            );
        }
    }

    #[test]
    fn non_sequence_tool_result_carries_image_blocks() {
        let body = build_body_with(
            vec![image_tool_result("toolu_A", vec![png_attachment("aGVsbG8=")])],
            "",
            false,
            false,
        );

        let blocks = tool_result_blocks(&body, 2);
        assert_eq!(blocks[0]["content"], expected_image_content(), "body: {body}");
    }

    #[test]
    fn sequence_tool_result_carries_image_blocks() {
        let body = build_body(
            vec![image_tool_result("toolu_A", vec![png_attachment("aGVsbG8=")])],
            false,
        );

        let blocks = tool_result_blocks(&body, 2);
        assert_eq!(blocks[0]["content"], expected_image_content(), "body: {body}");
    }

    #[test]
    fn round_starts_tool_result_carries_image_blocks() {
        let body = build_body_rounds(
            vec![
                tool_result("toolu_A", None),
                image_tool_result("toolu_B", vec![png_attachment("aGVsbG8=")]),
            ],
            vec![0, 1],
        );

        assert_eq!(body["messages"].as_array().unwrap().len(), 5, "body: {body}");
        assert_eq!(tool_result_blocks(&body, 2)[0]["content"], "\"ok\"", "body: {body}");
        assert_eq!(
            tool_result_blocks(&body, 4)[0]["content"],
            expected_image_content(),
            "body: {body}"
        );
    }

    #[test]
    fn only_results_with_attachments_get_array_content() {
        for sequence in [false, true] {
            let body = build_body_with(
                vec![
                    tool_result("toolu_A", None),
                    image_tool_result("toolu_B", vec![png_attachment("aGVsbG8=")]),
                ],
                "",
                sequence,
                false,
            );

            let blocks = tool_result_blocks(&body, 2);
            assert_eq!(blocks.len(), 2, "body: {body}");
            assert_eq!(blocks[0]["content"], "\"ok\"", "body: {body}");
            assert_eq!(blocks[1]["content"], expected_image_content(), "body: {body}");
        }
    }

    #[test]
    fn multiple_attachments_keep_their_order() {
        let body = build_body(
            vec![image_tool_result(
                "toolu_A",
                vec![png_attachment("Zmlyc3Q="), png_attachment("c2Vjb25k")],
            )],
            false,
        );

        let blocks = tool_result_blocks(&body, 2);
        assert_eq!(
            blocks[0]["content"],
            json!([
                { "type": "text", "text": "\"ok\"" },
                png_block("Zmlyc3Q="),
                png_block("c2Vjb25k"),
            ]),
            "body: {body}"
        );
    }

    /// A line the user sent mid-turn rides on the tool result that handed
    /// it over, so its images are image blocks of that tool_result, after
    /// the tool's own, each after a text block naming it as the user's.
    /// The tool's own image keeps its unlabeled shape.
    #[test]
    fn a_mid_turn_lines_images_are_blocks_of_its_tool_result() {
        let mut result = image_tool_result(
            "toolu_A",
            vec![png_attachment("dG9vbA=="), png_attachment("dXNlcg==")],
        );
        result.user_messages = vec!["see [Image #2]".into()];
        result.user_images = vec!["/tmp/a.png".into()];
        result.user_message_images = vec![vec!["/tmp/gone.png".into(), "/tmp/a.png".into()]];
        let body = build_body(vec![result], false);

        let blocks = tool_result_blocks(&body, 2);
        assert_eq!(
            blocks[0]["content"],
            json!([
                { "type": "text", "text": "\"ok\"" },
                png_block("dG9vbA=="),
                { "type": "text", "text": "Image #2 from the user's message sent mid-turn" },
                png_block("dXNlcg=="),
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn prompt_cache_marks_tool_result_with_image_content() {
        let body = build_body(
            vec![image_tool_result("toolu_A", vec![png_attachment("aGVsbG8=")])],
            true,
        );

        let last_blocks = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_array()
            .unwrap()
            .clone();
        let last_block = last_blocks.last().unwrap();
        assert_eq!(last_block["type"], "tool_result", "body: {body}");
        assert_eq!(last_block["cache_control"], json!({ "type": "ephemeral" }), "body: {body}");
        assert_eq!(last_block["content"], expected_image_content(), "body: {body}");
    }

    /// The serializer keys on `MessageContent::ToolCalls`, not the wrapper
    /// role, so rounds committed to the session mid-loop (role Tool) must
    /// produce the same wire prefix they did in flight (role Assistant);
    /// otherwise a checkpoint would invalidate the prompt cache.
    #[test]
    fn checkpointed_rounds_serialize_byte_identical_prefix() {
        use crate::config::{AppState, Input, RequestContext, RoleLike, Session, WorkingMode};

        let mut data = ModelData::new("claude-test");
        data.max_input_tokens = Some(20_000);
        let model = Model::from_config("claude", &[data]).remove(0);
        // Hermetic: the test must not read the host's instruction files or
        // memory store.
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            workspace_instructions: Some(false),
            memory: Some(false),
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let mut session = Session::default();
        session.set_model(model.clone());
        ctx.session = Some(session);

        let rounds = 3;
        let mut input = Input::from_str(&ctx, "do things", None).unwrap();
        for round in 0..rounds {
            let results = (round * 10..(round + 1) * 10)
                .map(|i| ToolResult {
                    output: json!("x".repeat(1_200)),
                    ..tool_result(&format!("id-{i}"), None)
                })
                .collect();
            input = input.merge_tool_results(format!("round {round}"), results);
        }
        let body_for = |input: &Input| {
            let data = input.prepare_completion_data(&model, false).unwrap();
            claude_build_chat_completions_body(data, &model, false).unwrap()["messages"]
                .as_array()
                .unwrap()
                .clone()
        };

        let in_flight = body_for(&input);
        let (continuation, checkpoint) = ctx.maybe_checkpoint_tool_loop(input).unwrap();
        assert!(checkpoint.is_some(), "the fixture must be large enough to checkpoint");
        let committed = body_for(&continuation);

        // User question, then one assistant/user pair per round.
        let prefix_len = 1 + 2 * rounds;
        assert_eq!(in_flight.len(), prefix_len);
        assert_eq!(
            committed.len(),
            prefix_len + 2,
            "checkpoint text and the continuation prompt follow the committed rounds"
        );
        assert_eq!(
            serde_json::to_string(&in_flight[..prefix_len]).unwrap(),
            serde_json::to_string(&committed[..prefix_len]).unwrap()
        );
    }

    #[test]
    fn extract_populates_usage() {
        let data = json!({
            "content": [{ "type": "text", "text": "hi" }],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 200,
            }
        });

        let output = claude_extract_chat_completions(&data).unwrap();

        let usage = output.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.cache_creation_input_tokens, Some(100));
        assert_eq!(usage.cache_read_input_tokens, Some(200));
        assert_eq!(usage.cache_creation_1h_input_tokens, None);
    }

    #[test]
    fn extract_reads_the_1h_part_of_cache_writes() {
        let data = json!({
            "content": [{ "type": "text", "text": "hi" }],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 200,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 30,
                    "ephemeral_1h_input_tokens": 70,
                },
            }
        });

        let usage = claude_extract_chat_completions(&data).unwrap().usage.unwrap();
        assert_eq!(usage.cache_creation_input_tokens, Some(100));
        assert_eq!(usage.cache_creation_1h_input_tokens, Some(70));
    }

    fn logged_cleared_tokens(cleared_input_tokens: u64) -> bool {
        let marker = format!("{cleared_input_tokens} input tokens");
        crate::testing::info_snapshot()
            .iter()
            .any(|message| message.contains("context editing applied") && message.contains(&marker))
    }

    fn applied_edits(cleared_input_tokens: u64) -> Value {
        json!({
            "applied_edits": [{
                "type": "clear_tool_uses_20250919",
                "cleared_tool_uses": 7,
                "cleared_input_tokens": cleared_input_tokens,
            }]
        })
    }

    #[test]
    fn extract_logs_applied_context_edits() {
        crate::testing::install_log_collector();
        let data = json!({
            "content": [{ "type": "text", "text": "hi" }],
            "context_management": applied_edits(61_337),
        });

        claude_extract_chat_completions(&data).unwrap();

        assert!(logged_cleared_tokens(61_337));
    }

    #[test]
    fn stream_message_delta_logs_applied_context_edits() {
        crate::testing::install_log_collector();
        let (mut handler, _rx) = crate::client::stream::test_support::new_handler();
        let mut state = ClaudeStreamState::default();
        let data = json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "context_management": applied_edits(62_449),
        });

        claude_handle_stream_data(&data, &mut state, &mut handler).unwrap();

        assert!(logged_cleared_tokens(62_449));
    }

    fn assert_non_streamed_interleaved_thinking_is_kept_as(
        first: Value,
        second: Value,
        expected: Value,
    ) {
        let data = json!({
            "content": [
                first,
                { "type": "text", "text": "visible reply" },
                second,
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "agent__collect",
                    "input": { "id": "agent_x" }
                }
            ],
            "stop_reason": "tool_use"
        });

        let output = claude_extract_chat_completions(&data).unwrap();

        assert_eq!(output.text, "visible reply");
        assert_eq!(output.tool_calls.len(), 1);
        assert_eq!(output.tool_calls[0].name, "agent__collect");
        assert_eq!(output.tool_calls[0].arguments, json!({ "id": "agent_x" }));
        assert_eq!(json!(output.thinking), expected);
    }

    #[test]
    fn a_non_streamed_interleaved_response_keeps_text_and_both_blocks() {
        let first = json!({ "type": "thinking", "thinking": "hmm", "signature": "sig_a" });
        let second = json!({ "type": "thinking", "thinking": "hmm", "signature": "sig_b" });
        assert_non_streamed_interleaved_thinking_is_kept_as(
            first.clone(),
            second.clone(),
            json!([first, second]),
        );
    }

    #[test]
    fn a_non_streamed_signature_only_interleaved_response_keeps_text_and_both_blocks() {
        let first = json!({ "type": "thinking", "thinking": "", "signature": "sig_a" });
        let second = json!({ "type": "thinking", "thinking": "", "signature": "sig_b" });
        assert_non_streamed_interleaved_thinking_is_kept_as(
            first.clone(),
            second.clone(),
            json!([first, second]),
        );
    }

    #[test]
    fn a_non_streamed_block_without_a_thinking_key_is_kept_and_an_empty_one_dropped() {
        assert_non_streamed_interleaved_thinking_is_kept_as(
            json!({ "type": "thinking", "signature": "sig_a" }),
            json!({ "type": "thinking", "thinking": "", "signature": "" }),
            json!([{ "type": "thinking", "thinking": "", "signature": "sig_a" }]),
        );
    }

    fn claude_config(name: &str, auth: Option<&str>, oauth: Option<OAuthConfig>) -> ClaudeConfig {
        ClaudeConfig {
            name: Some(name.into()),
            api_base: oauth
                .as_ref()
                .map(|_| "https://gateway.example/v1".to_string()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        }
    }

    fn minimal_oauth_config() -> OAuthConfig {
        serde_yaml::from_str("client_id: gateway\ntoken_url: https://gateway.example/token")
            .unwrap()
    }

    fn make_client(config: ClaudeConfig, clients: Vec<ClientConfig>) -> ClaudeClient {
        ClaudeClient {
            app_config: Arc::new(AppConfig {
                clients,
                ..AppConfig::default()
            }),
            config,
            model: Model::new("claude", "claude-test"),
        }
    }

    #[test]
    fn native_structured_output_dialect_is_anthropic() {
        let client = make_client(ClaudeConfig::default(), vec![]);

        assert_eq!(
            client.native_structured_output_dialect(),
            Some(SchemaDialect::Anthropic)
        );
    }

    fn prepare(client: &ClaudeClient) -> Result<RequestData> {
        let data = plain_data(false);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(prepare_chat_completions(
                client,
                &ReqwestClient::new(),
                data,
            ))
    }

    #[test]
    fn oauth_stock_provider_applies_claude_code_spoof() {
        let name = "claude-gate-stock-test";
        let config = claude_config(name, Some("oauth"), None);
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);
        set_access_token(name, "stock-at".into(), Utc::now().timestamp() + 3600, None);

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer stock-at")
        );
        assert_eq!(
            request_data
                .headers
                .get("anthropic-beta")
                .map(String::as_str),
            Some("oauth-2025-04-20")
        );
        assert_eq!(request_data.body["system"][0]["text"], CLAUDE_CODE_PREFIX);
    }

    #[test]
    fn oauth_config_provider_skips_claude_code_spoof() {
        let name = "claude-gate-gateway-test";
        let config = claude_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);
        set_access_token(
            name,
            "gateway-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer gateway-at")
        );
        assert!(
            !request_data.headers.contains_key("anthropic-beta"),
            "headers: {:?}",
            request_data.headers
        );
        assert!(
            request_data.body.get("system").is_none(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn api_key_auth_sets_x_api_key_without_spoof() {
        let name = "claude-gate-apikey-test";
        let mut config = claude_config(name, None, None);
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data.headers.get("x-api-key").map(String::as_str),
            Some("sk-test")
        );
        assert!(!request_data.headers.contains_key("authorization"));
        assert!(!request_data.headers.contains_key("anthropic-beta"));
        assert!(
            request_data.body.get("system").is_none(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn context_management_adds_edit_and_merges_beta_onto_oauth() {
        let name = "claude-context-management-oauth-test";
        let mut config = claude_config(name, Some("oauth"), None);
        config.context_management = Some(ClaudeContextManagement::default());
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);
        set_access_token(name, "stock-at".into(), Utc::now().timestamp() + 3600, None);

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("anthropic-beta")
                .map(String::as_str),
            Some("oauth-2025-04-20,context-management-2025-06-27")
        );
        assert_eq!(
            request_data.body["context_management"]["edits"][0]["type"],
            "clear_tool_uses_20250919"
        );
    }

    #[test]
    fn context_management_off_by_default_sends_no_edit() {
        let name = "claude-context-management-off-test";
        let mut config = claude_config(name, None, None);
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

        let request_data = prepare(&client).unwrap();

        assert!(request_data.body.get("context_management").is_none());
        assert!(!request_data.headers.contains_key("anthropic-beta"));
    }

    #[test]
    fn client_config_load_rejects_invalid_context_management() {
        let error = serde_yaml::from_str::<ClaudeConfig>(
            "name: claude\ncontext_management:\n  keep_tool_uses: 0\n",
        )
        .expect_err("keep_tool_uses: 0 should be rejected")
        .to_string();

        assert!(
            error.contains("context_management.keep_tool_uses must be greater than 0"),
            "{error}"
        );
    }

    #[test]
    fn oauth_block_without_auth_oauth_is_rejected() {
        let name = "claude-gate-contradiction-test";
        let mut config = claude_config(name, None, Some(minimal_oauth_config()));
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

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
    fn oauth_block_without_api_base_is_rejected() {
        let name = "claude-gate-apibase-missing-test";
        let mut config = claude_config(name, Some("oauth"), Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

        let err = resolve_api_base(&client).unwrap_err().to_string();

        assert!(
            err.contains(name) && err.contains("refusing to fall back"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn catalog_only_oauth_block_without_api_base_is_rejected() {
        let name = "claude-gate-catalog-oauth-test";
        let config = claude_config(name, Some("oauth"), None);
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);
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
    fn catalog_oauth_block_with_api_key_auth_falls_back_to_stock_api_base() {
        let name = "claude-gate-catalog-apikey-test";
        let mut config = claude_config(name, None, None);
        config.api_key = Some("sk-test".into());
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);
        let catalog = vec![ProviderModels {
            provider: name.into(),
            oauth: Some(minimal_oauth_config()),
            models: vec![],
        }];

        let api_base = resolve_api_base_against(&client, &catalog).unwrap();

        assert_eq!(api_base, API_BASE);
    }

    #[test]
    fn auth_mismatch_bails_before_missing_api_base_guard() {
        let name = "claude-gate-bail-order-test";
        let mut config = claude_config(name, None, Some(minimal_oauth_config()));
        config.api_base = None;
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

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
    fn oauth_block_with_api_base_resolves_it() {
        let name = "claude-gate-apibase-set-test";
        let config = claude_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

        let api_base = resolve_api_base(&client).unwrap();

        assert_eq!(api_base, "https://gateway.example/v1");
    }

    #[test]
    fn no_oauth_block_falls_back_to_stock_api_base() {
        let name = "claude-gate-apibase-fallback-test";
        let config = claude_config(name, None, None);
        let client = make_client(config.clone(), vec![ClientConfig::ClaudeConfig(config)]);

        let api_base = resolve_api_base(&client).unwrap();

        assert_eq!(api_base, API_BASE);
    }

    #[test]
    fn oauth_lookup_resolves_entry_matching_client_name() {
        let name = "claude-gate-lookup-test";
        // The sibling entry resolves to the stock provider; if the lookup
        // ignored the name it would apply the Claude Code spoof here.
        let sibling = claude_config("claude-gate-lookup-sibling-test", Some("oauth"), None);
        let config = claude_config(name, Some("oauth"), Some(minimal_oauth_config()));
        let client = make_client(
            config.clone(),
            vec![
                ClientConfig::ClaudeConfig(sibling),
                ClientConfig::ClaudeConfig(config),
            ],
        );
        set_access_token(
            name,
            "lookup-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer lookup-at")
        );
        assert!(!request_data.headers.contains_key("anthropic-beta"));
        assert!(request_data.body.get("system").is_none());
    }

    #[test]
    fn oauth_lookup_falls_back_to_default_name_for_unnamed_entry() {
        // An entry with `name: None` must match a client named "claude" via
        // the `unwrap_or(ClaudeClient::NAME)` fallback.
        let sibling = claude_config("claude-gate-fallback-sibling-test", Some("oauth"), None);
        let mut config = claude_config("ignored", Some("oauth"), Some(minimal_oauth_config()));
        config.name = None;
        let client = make_client(
            config.clone(),
            vec![
                ClientConfig::ClaudeConfig(sibling),
                ClientConfig::ClaudeConfig(config),
            ],
        );
        set_access_token(
            ClaudeClient::NAME,
            "fallback-at".into(),
            Utc::now().timestamp() + 3600,
            None,
        );

        let request_data = prepare(&client).unwrap();

        assert_eq!(
            request_data
                .headers
                .get("authorization")
                .map(String::as_str),
            Some("Bearer fallback-at")
        );
        assert!(!request_data.headers.contains_key("anthropic-beta"));
        assert!(request_data.body.get("system").is_none());
    }

    #[test]
    fn oauth_lookup_errors_when_config_entry_missing() {
        let config = claude_config("claude-gate-missing-test", Some("oauth"), None);
        let client = make_client(config, vec![]);

        let err = match prepare(&client) {
            Ok(_) => panic!("expected the lookup to fail"),
            Err(err) => err.to_string(),
        };

        assert!(
            err.contains("Could not locate ClientConfig entry"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn shipped_catalog_resolves_stock_claude_provider() {
        let cc = ClientConfig::ClaudeConfig(claude_config("claude", Some("oauth"), None));
        let bundled: Vec<ProviderModels> = serde_yaml::from_str(MODELS_YAML).unwrap();

        let (_, is_stock) = oauth::claude_oauth_provider_for_client(&cc, &bundled);

        assert!(
            is_stock,
            "bundled models.yaml must not carry a claude oauth block: it would silently drop the Claude Code spoof for stock Pro/Max users"
        );
    }

    mod thinking_events {
        use super::*;
        use crate::client::stream::test_support::{
            ThisThreadRecording, detached_pair, detached_pair_with_text, new_handler,
        };
        use crate::events::{Event, Origin};

        fn feed(frames: &[Value]) -> (Vec<Event>, SseHandler) {
            let recording = ThisThreadRecording::install();
            let (mut handler, _rx) = new_handler();
            let mut state = ClaudeStreamState::default();
            for frame in frames {
                claude_handle_stream_data(frame, &mut state, &mut handler).unwrap();
            }
            (recording.events(), handler)
        }

        fn started() -> Event {
            Event::ThinkingStarted {
                origin: Origin::detached(),
            }
        }

        #[test]
        #[serial_test::serial]
        fn a_thinking_block_start_opens_the_phase_before_any_delta() {
            let (events, _) = feed(&[json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            })]);
            assert_eq!(events, vec![started()]);
        }

        #[test]
        #[serial_test::serial]
        fn a_thinking_delta_without_a_start_opens_the_phase_once() {
            let (events, _) = feed(&[
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "let me" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": " think" }
                }),
            ]);
            assert_eq!(events, vec![started()]);
        }

        #[test]
        #[serial_test::serial]
        fn a_thinking_block_stop_closes_the_phase_once() {
            let (events, handler) = feed(&[
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "hmm" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "signature_delta", "signature": "sig" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "text", "text": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "answer" }
                }),
                json!({ "type": "content_block_stop", "index": 1 }),
            ]);
            assert_eq!(events, detached_pair_with_text("hmm"));
            let (text, _, thinking, _) = handler.take();
            assert_eq!(text, "answer");
            assert!(matches!(
                &thinking[0],
                ThinkingBlock::Thinking { thinking, signature }
                    if thinking == "hmm" && signature == "sig"
            ));
        }

        #[test]
        #[serial_test::serial]
        fn two_thinking_blocks_publish_a_pair_each() {
            let (events, _) = feed(&[
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({ "type": "content_block_stop", "index": 1 }),
            ]);
            assert_eq!(
                events,
                [detached_pair(), detached_pair()].concat()
            );
        }

        #[test]
        #[serial_test::serial]
        fn a_redacted_block_publishes_one_pair_around_it() {
            let (events, handler) = feed(&[
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "redacted_thinking", "data": "b64" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
            ]);
            assert_eq!(events, detached_pair());
            let (_, _, thinking, _) = handler.take();
            assert!(matches!(
                &thinking[0],
                ThinkingBlock::RedactedThinking { data } if data == "b64"
            ));
        }

        #[test]
        #[serial_test::serial]
        fn a_text_only_stream_publishes_nothing() {
            let (events, _) = feed(&[
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "plain" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
            ]);
            assert!(events.is_empty());
        }

        #[test]
        fn text_between_a_thinking_block_and_a_tool_use_reaches_the_stream() {
            let (mut handler, mut rx) = new_handler();
            let mut state = ClaudeStreamState::default();
            let frames = [
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "hmm" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "signature_delta", "signature": "sig" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "text", "text": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "First paragraph.\n\n" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "Second paragraph." }
                }),
                json!({ "type": "content_block_stop", "index": 1 }),
                json!({
                    "type": "content_block_start",
                    "index": 2,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "agent__collect",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"id\":" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 2,
                    "delta": { "type": "input_json_delta", "partial_json": "\"agent_x\"}" }
                }),
                json!({ "type": "content_block_stop", "index": 2 }),
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 9 }
                }),
                json!({ "type": "message_stop" }),
            ];
            for frame in &frames {
                claude_handle_stream_data(frame, &mut state, &mut handler).unwrap();
            }
            handler.done();

            let mut streamed = String::new();
            while let Ok(event) = rx.try_recv() {
                if let SseEvent::Text(text) = event {
                    streamed.push_str(&text);
                }
            }
            assert_eq!(streamed, "First paragraph.\n\nSecond paragraph.");
            let (text, tool_calls, _, _) = handler.take();
            assert_eq!(text, streamed);
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "agent__collect");
            assert_eq!(tool_calls[0].arguments, json!({ "id": "agent_x" }));
        }

        /// Interleaved thinking: a thinking block on each side of the reply
        /// text, then the tool call. `thinking` is the text each thinking
        /// block streams, or None for a block that carries only its
        /// signature, the shape a response with omitted thinking takes.
        fn interleaved_frames(thinking: Option<&str>) -> Vec<Value> {
            let thinking_block = |index: usize, signature: &str| {
                let mut frames = vec![json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": { "type": "thinking", "thinking": "" }
                })];
                if let Some(thinking) = thinking {
                    frames.push(json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "thinking_delta", "thinking": thinking }
                    }));
                }
                frames.push(json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "signature_delta", "signature": signature }
                }));
                frames.push(json!({ "type": "content_block_stop", "index": index }));
                frames
            };
            let mut frames = thinking_block(0, "sig_a");
            frames.extend([
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "text", "text": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "visible " }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": "reply" }
                }),
                json!({ "type": "content_block_stop", "index": 1 }),
            ]);
            frames.extend(thinking_block(2, "sig_b"));
            frames.extend([
                json!({
                    "type": "content_block_start",
                    "index": 3,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "agent__collect",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 3,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"id\":\"agent_x\"}" }
                }),
                json!({ "type": "content_block_stop", "index": 3 }),
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 9 }
                }),
                json!({ "type": "message_stop" }),
            ]);
            frames
        }

        fn assert_interleaved_response_survives(thinking: Option<&str>) {
            let (mut handler, mut rx) = new_handler();
            let mut state = ClaudeStreamState::default();
            for frame in &interleaved_frames(thinking) {
                claude_handle_stream_data(frame, &mut state, &mut handler).unwrap();
            }
            handler.done();

            let mut streamed = String::new();
            while let Ok(event) = rx.try_recv() {
                if let SseEvent::Text(text) = event {
                    streamed.push_str(&text);
                }
            }
            assert_eq!(streamed, "visible reply");
            let (text, tool_calls, blocks, _) = handler.take();
            assert_eq!(text, "visible reply");
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "agent__collect");
            assert_eq!(tool_calls[0].arguments, json!({ "id": "agent_x" }));
            let thinking = thinking.unwrap_or_default();
            assert_eq!(
                json!(blocks),
                json!([
                    { "type": "thinking", "thinking": thinking, "signature": "sig_a" },
                    { "type": "thinking", "thinking": thinking, "signature": "sig_b" },
                ])
            );
        }

        #[test]
        fn text_between_two_thinking_blocks_survives_with_both_blocks_in_order() {
            assert_interleaved_response_survives(Some("hmm"));
        }

        #[test]
        fn signature_only_thinking_blocks_are_kept_apart_around_the_text() {
            assert_interleaved_response_survives(None);
        }

        /// Publishing the thinking for display leaves the reply text and the
        /// next request alone: the body built from the streamed round is the
        /// one built from the same blocks and text given directly.
        #[test]
        #[serial_test::serial]
        fn published_thinking_stays_out_of_the_reply_and_the_next_request() {
            let (events, handler) = feed(&interleaved_frames(Some("hmm")));
            assert_eq!(
                events,
                [detached_pair_with_text("hmm"), detached_pair_with_text("hmm")].concat()
            );
            let (text, tool_calls, thinking, _) = handler.take();
            assert_eq!(text, "visible reply");
            let streamed = ToolResult {
                call: tool_calls[0].clone(),
                thinking,
                ..tool_result("toolu_1", None)
            };
            let given = ToolResult {
                call: ToolCall::new(
                    "agent__collect".into(),
                    json!({ "id": "agent_x" }),
                    Some("toolu_1".into()),
                ),
                thinking: vec![
                    ThinkingBlock::Thinking {
                        thinking: "hmm".into(),
                        signature: "sig_a".into(),
                    },
                    ThinkingBlock::Thinking {
                        thinking: "hmm".into(),
                        signature: "sig_b".into(),
                    },
                ],
                ..tool_result("toolu_1", None)
            };

            let body = build_body_with(vec![streamed], &text, false, false).to_string();
            let expected = build_body_with(vec![given], "visible reply", false, false).to_string();
            assert_eq!(body, expected);
            assert!(!body.contains("<think>"), "{body}");
        }

        #[test]
        #[serial_test::serial]
        fn signature_only_thinking_blocks_publish_a_pair_each() {
            let (events, _) = feed(&interleaved_frames(None));
            assert_eq!(events, [detached_pair(), detached_pair()].concat());
        }

        #[test]
        #[serial_test::serial]
        fn an_empty_unsigned_thinking_block_is_not_kept() {
            let (events, handler) = feed(&[
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
            ]);
            assert_eq!(events, detached_pair());
            let (_, _, thinking, _) = handler.take();
            assert!(thinking.is_empty(), "{thinking:?}");
        }

        #[test]
        #[serial_test::serial]
        fn a_signature_without_a_start_frame_stays_in_its_own_block() {
            let (events, handler) = feed(&[
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "signature_delta", "signature": "sig_a" }
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": { "type": "thinking", "thinking": "" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "thinking_delta", "thinking": "hmm" }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "signature_delta", "signature": "sig_b" }
                }),
                json!({ "type": "content_block_stop", "index": 1 }),
            ]);
            assert_eq!(
                events,
                [detached_pair(), detached_pair_with_text("hmm")].concat()
            );
            let (_, _, thinking, _) = handler.take();
            assert_eq!(
                json!(thinking),
                json!([
                    { "type": "thinking", "thinking": "", "signature": "sig_a" },
                    { "type": "thinking", "thinking": "hmm", "signature": "sig_b" },
                ])
            );
        }
    }

    fn structured_output_body(effort: Option<&str>, with_spec: bool) -> Value {
        let mut data = structured_output_data();
        data.reasoning_effort = effort.map(str::to_string);
        if !with_spec {
            data.structured_output = None;
        }
        claude_build_chat_completions_body(data, &Model::new("claude", "claude-test"), false)
            .unwrap()
    }

    fn anthropic_format() -> Value {
        let schema = structured_output_data().structured_output.unwrap().schema;
        json!({
            "type": "json_schema",
            "schema": convert_schema(&schema, SchemaDialect::Anthropic),
        })
    }

    #[test]
    fn spec_and_effort_share_output_config() {
        let body = structured_output_body(Some("high"), true);

        assert_eq!(
            body["output_config"],
            json!({ "effort": "high", "format": anthropic_format() })
        );
    }

    #[test]
    fn effort_only_output_config_is_byte_identical() {
        let body = structured_output_body(Some("high"), false);

        assert_eq!(
            body.to_string(),
            r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}],"output_config":{"effort":"high"}}"#
        );
    }

    #[test]
    fn spec_only_output_config_has_only_format() {
        let body = structured_output_body(None, true);

        assert_eq!(body["output_config"], json!({ "format": anthropic_format() }));
    }

    #[test]
    fn without_spec_or_effort_has_no_output_config() {
        let body = structured_output_body(None, false);

        assert_eq!(
            body.to_string(),
            r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#
        );
    }

    fn user_message_result(id: &str, message: &str) -> ToolResult {
        let mut result = tool_result(id, None);
        result.user_messages = vec![message.into()];
        result
    }

    fn block_types(message: &Value) -> Vec<&str> {
        message["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn non_sequence_appends_user_turn_text_after_tool_results() {
        let last = user_message_result("toolu_B", "stop and answer me");
        let expected = last.user_turn_text().unwrap();
        let body = build_body_for(
            "claude-test",
            vec![tool_result("toolu_A", None), last],
            "",
            false,
            vec![],
            false,
        );

        let user = &body["messages"][2];
        assert_eq!(block_types(user), ["tool_result", "tool_result", "text"]);
        assert_eq!(user["content"][2]["text"], expected, "body: {body}");
    }

    #[test]
    fn sequence_puts_user_turn_text_in_its_own_round_only() {
        let first = user_message_result("toolu_A", "hi");
        let expected = first.user_turn_text().unwrap();
        let body = build_body_for(
            "claude-test",
            vec![first, tool_result("toolu_B", None)],
            "",
            true,
            vec![1],
            false,
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5, "body: {body}");
        assert_eq!(block_types(&messages[2]), ["tool_result", "text"]);
        assert_eq!(messages[2]["content"][1]["text"], expected);
        assert_eq!(block_types(&messages[4]), ["tool_result"]);
    }

    #[test]
    fn sequence_user_turn_text_follows_every_tool_result_of_its_chunk() {
        let body = build_body_for(
            "claude-test",
            vec![
                user_message_result("toolu_A", "hi"),
                tool_result("toolu_B", None),
                tool_result("toolu_C", None),
            ],
            "",
            true,
            vec![],
            false,
        );

        assert_eq!(
            block_types(&body["messages"][2]),
            ["tool_result", "tool_result", "tool_result", "text"],
            "body: {body}"
        );
    }

    #[test]
    fn prompt_cache_marks_the_user_turn_text_block() {
        let body = build_body_for(
            "claude-test",
            vec![user_message_result("toolu_A", "hi")],
            "",
            true,
            vec![],
            true,
        );

        let content = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["cache_control"], json!({ "type": "ephemeral" }));
        assert!(content[0].get("cache_control").is_none(), "body: {body}");
    }

    #[test]
    fn a_model_refusing_user_after_tool_gets_no_user_turn_text() {
        for sequence in [false, true] {
            let body = build_body_for_model(
                &Model::refusing_user_after_tool("claude", "claude-test"),
                vec![user_message_result("toolu_A", "hi")],
                "",
                sequence,
                vec![],
                false,
            );

            assert_eq!(block_types(&body["messages"][2]), ["tool_result"]);
        }
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use crate::config::{AppState, Input, RequestContext, WorkingMode};
    use futures_util::future::BoxFuture;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one canned SSE body to the first request, then closes.
    async fn serve_sse(body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}/")
    }

    async fn stream(body: &'static str) -> (Result<()>, SseHandler) {
        let url = serve_sse(body).await;
        let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = SseHandler::new(sender, crate::utils::create_abort_signal());
        handler.set_silent(true);
        let builder = ReqwestClient::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url);
        let res = claude_chat_completions_streaming(
            builder,
            &mut handler,
            &Model::new("claude", "claude-test"),
        )
        .await;
        (res, handler)
    }

    #[test]
    fn non_streaming_refusal_is_a_typed_error_with_its_category() {
        let data = json!({
            "id": "msg_x",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-4-1",
            "content": [],
            "stop_reason": "refusal",
            "stop_details": {"category": "cyber", "explanation": "looks like an attack"},
            "usage": {"input_tokens": 10, "output_tokens": 0}
        });

        let err = claude_extract_chat_completions(&data).unwrap_err();

        let refusal = err.downcast_ref::<ProviderRefusal>().unwrap();
        assert_eq!(refusal.category.as_deref(), Some("cyber"));
        assert_eq!(
            refusal.explanation.as_deref(),
            Some("looks like an attack")
        );
        let rendered = format!("{err:#}");
        assert_eq!(
            rendered,
            "the model declined to answer (provider refusal: cyber)"
        );
    }

    #[test]
    fn refusal_without_a_category_renders_the_fallback() {
        let data = json!({"content": [], "stop_reason": "refusal"});

        let err = claude_extract_chat_completions(&data).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "the model declined to answer (provider refusal: no category given)"
        );
    }

    #[test]
    fn empty_reply_without_refusal_is_still_invalid_data() {
        let data = json!({"content": [], "stop_reason": "end_turn"});

        let err = claude_extract_chat_completions(&data).unwrap_err();

        assert!(err.downcast_ref::<ProviderRefusal>().is_none());
    }

    #[tokio::test]
    async fn streaming_refusal_is_a_typed_error_with_its_category() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"category\":\"cyber\"}},\"usage\":{\"output_tokens\":0}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let (res, handler) = stream(body).await;

        let err = res.unwrap_err();
        let refusal = err.downcast_ref::<ProviderRefusal>().unwrap();
        assert_eq!(refusal.category.as_deref(), Some("cyber"));
        assert!(!format!("{err:#}").contains('{'));
        let (_, _, _, usage) = handler.take();
        assert_eq!(usage.unwrap().output_tokens, Some(0));
    }

    #[tokio::test]
    async fn streaming_refusal_after_text_keeps_the_text() {
        let body = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"partial\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\n",
        );

        let (res, handler) = stream(body).await;

        res.unwrap();
        let (text, _, _, _) = handler.take();
        assert_eq!(text, "partial");
    }

    fn stream_claude(request: RequestBuilder, handler: &mut SseHandler) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            claude_chat_completions_streaming(
                request,
                handler,
                &Model::new("claude", "claude-test"),
            )
            .await
        })
    }

    #[tokio::test]
    async fn a_streamed_refusal_after_text_is_recorded_on_the_run() {
        let body = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"partial\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"category\":\"cyber\"}}}\n\n",
        );
        let request = ReqwestClient::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(serve_sse(body).await);
        let client = test_fakes::ProviderStreamClient::new(request, stream_claude);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let input = Input::from_str(&ctx, "hi", None).unwrap();

        let (text, _) = call_chat_completions_streaming_quiet(
            &input,
            &client,
            &mut ctx,
            crate::utils::create_abort_signal(),
        )
        .await
        .unwrap();

        assert_eq!(text, "partial");
        assert!(ctx.run_usage.snapshot().refused_after_output);
    }

    mod non_stream_refusal_tests {
        use super::*;

        #[test]
        fn a_refusal_after_text_keeps_the_text_and_carries_the_refusal() {
            let data = json!({
                "content": [{"type": "text", "text": "partial"}],
                "stop_reason": "refusal",
                "stop_details": {"category": "cyber"}
            });

            let output = claude_extract_chat_completions(&data).unwrap();

            assert_eq!(output.text, "partial");
            let refusal = output.refusal.expect("the refusal rides with the text");
            assert_eq!(refusal.category.as_deref(), Some("cyber"));
        }

        #[test]
        fn an_ordinary_stop_after_text_carries_no_refusal() {
            let data = json!({
                "content": [{"type": "text", "text": "done"}],
                "stop_reason": "end_turn"
            });

            let output = claude_extract_chat_completions(&data).unwrap();

            assert!(output.refusal.is_none());
        }
    }
}
