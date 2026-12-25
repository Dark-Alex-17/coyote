use std::collections::HashSet;
use std::mem;

use super::structured_output::{SchemaDialect, StructuredOutputSpec, convert_schema};
use super::*;

use crate::function::ToolResult;
use crate::utils::{base64_decode, encode_uri, hex_encode, hmac_sha256, sha256, strip_think_tag};

use anyhow::{Context, Result, bail};
use aws_smithy_eventstream::frame::{DecodedFrame, MessageFrameDecoder};
use aws_smithy_eventstream::smithy::parse_response_headers;
use bytes::BytesMut;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use indexmap::IndexMap;
use reqwest::{Client as ReqwestClient, Method, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BedrockConfig {
    pub name: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub region: Option<String>,
    pub session_token: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelData>,
    #[serde(default)]
    pub extend_models: bool,
    pub prompt_cache: Option<bool>,
    pub patch: Option<RequestPatch>,
    pub extra: Option<ExtraConfig>,
}

impl BedrockClient {
    config_get_fn!(access_key_id, get_access_key_id);
    config_get_fn!(secret_access_key, get_secret_access_key);
    config_get_fn!(region, get_region);
    config_get_fn!(session_token, get_session_token);

    create_client_config!([
        ("access_key_id", "AWS Access Key ID", None, true),
        ("secret_access_key", "AWS Secret Access Key", None, true),
        ("region", "AWS Region", None, false),
    ]);

    pub(super) fn chat_completions_builder(
        &self,
        client: &ReqwestClient,
        data: ChatCompletionsData,
    ) -> Result<RequestBuilder> {
        let access_key_id = self.get_access_key_id()?;
        let secret_access_key = self.get_secret_access_key()?;
        let region = self.get_region()?;
        let session_token = self.get_session_token().ok();
        let host = format!("bedrock-runtime.{region}.amazonaws.com");

        let model_name = &self.model.real_name();

        let uri = if data.stream {
            format!("/model/{model_name}/converse-stream")
        } else {
            format!("/model/{model_name}/converse")
        };

        let body = build_chat_completions_body(
            data,
            &self.model,
            self.config.prompt_cache.unwrap_or(true),
        )?;

        let mut request_data = RequestData::new("", body);
        self.patch_request_data(&mut request_data);
        let RequestData {
            url: _,
            headers,
            body,
            ..
        } = request_data;

        let builder = aws_fetch(
            client,
            &AwsCredentials {
                access_key_id,
                secret_access_key,
                region,
                session_token,
            },
            AwsRequest {
                method: Method::POST,
                host,
                service: "bedrock".into(),
                uri,
                querystring: "".into(),
                headers,
                body: body.to_string(),
            },
        )?;

        Ok(builder)
    }

    fn embeddings_builder(
        &self,
        client: &ReqwestClient,
        data: &EmbeddingsData,
    ) -> Result<RequestBuilder> {
        let access_key_id = self.get_access_key_id()?;
        let secret_access_key = self.get_secret_access_key()?;
        let region = self.get_region()?;
        let session_token = self.get_session_token().ok();
        let host = format!("bedrock-runtime.{region}.amazonaws.com");

        let uri = format!("/model/{}/invoke", self.model.real_name());

        let input_type = match data.query {
            true => "search_query",
            false => "search_document",
        };

        let body = json!({
            "texts": data.texts,
            "input_type": input_type,
        });

        let mut request_data = RequestData::new("", body);
        self.patch_request_data(&mut request_data);
        let RequestData {
            url: _,
            headers,
            body,
            ..
        } = request_data;

        let builder = aws_fetch(
            client,
            &AwsCredentials {
                access_key_id,
                secret_access_key,
                region,
                session_token,
            },
            AwsRequest {
                method: Method::POST,
                host,
                service: "bedrock".into(),
                uri,
                querystring: "".into(),
                headers,
                body: body.to_string(),
            },
        )?;

        Ok(builder)
    }
}

#[async_trait::async_trait]
impl Client for BedrockClient {
    client_common_fns!();

    fn native_structured_output_dialect(&self) -> Option<SchemaDialect> {
        Some(SchemaDialect::Anthropic)
    }

    async fn chat_completions_inner(
        &self,
        client: &ReqwestClient,
        data: ChatCompletionsData,
    ) -> Result<ChatCompletionsOutput> {
        let builder = self.chat_completions_builder(client, data)?;
        chat_completions(builder).await
    }

    async fn chat_completions_streaming_inner(
        &self,
        client: &ReqwestClient,
        handler: &mut SseHandler,
        data: ChatCompletionsData,
    ) -> Result<()> {
        let builder = self.chat_completions_builder(client, data)?;
        chat_completions_streaming(builder, handler).await
    }

    async fn embeddings_inner(
        &self,
        client: &ReqwestClient,
        data: &EmbeddingsData,
    ) -> Result<EmbeddingsResponse> {
        let builder = self.embeddings_builder(client, data)?;
        embeddings(builder).await
    }
}

async fn chat_completions(builder: RequestBuilder) -> Result<ChatCompletionsOutput> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;

    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }

    debug!("non-stream-data: {data}");
    extract_chat_completions(&data)
}

async fn chat_completions_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
) -> Result<()> {
    let res = builder.send().await?;
    let status = res.status();
    if !status.is_success() {
        let headers = res.headers().clone();
        let data: Value = res.json().await?;
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
        bail!("Invalid response data: {data}");
    }

    // Converse sends the usage after `messageStop`, so a refusal is returned only once
    // the stream has ended and the billed tokens are on record. A stream that breaks
    // after the refusal still ends on the refusal, the answer the model gave.
    let mut state = BedrockStreamState::default();
    let streamed = read_event_stream(res, handler, &mut state).await;
    if !state.refused {
        return streamed;
    }
    handler.refusal(ProviderRefusal::default())
}

async fn read_event_stream(
    res: reqwest::Response,
    handler: &mut SseHandler,
    state: &mut BedrockStreamState,
) -> Result<()> {
    let mut stream = res.bytes_stream();
    let mut buffer = BytesMut::new();
    let mut decoder = MessageFrameDecoder::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        buffer.extend_from_slice(&chunk);
        while let DecodedFrame::Complete(message) = decoder.decode_frame(&mut buffer)? {
            let response_headers = parse_response_headers(&message)?;
            let message_type = response_headers.message_type.as_str();
            let smithy_type = response_headers.smithy_type.as_str();
            match (message_type, smithy_type) {
                ("event", _) => {
                    let data: Value = serde_json::from_slice(message.payload())?;
                    debug!("stream-data: {smithy_type} {data}");
                    bedrock_handle_stream_event(smithy_type, &data, state, handler)?;
                }
                ("exception", _) => {
                    let payload = base64_decode(message.payload())?;
                    let data = String::from_utf8_lossy(&payload);

                    bail!("Invalid response data: {data} (smithy_type: {smithy_type})")
                }
                _ => {
                    bail!(
                        "Unrecognized message, message_type: {message_type}, smithy_type: {smithy_type}",
                    );
                }
            }
        }
    }
    Ok(())
}

/// What a Converse stream carries between events: the tool call and the
/// thinking block being assembled from their deltas, and whether the model
/// stopped on a refusal.
#[derive(Default)]
struct BedrockStreamState {
    function_name: String,
    function_arguments: String,
    function_id: String,
    reasoning_open: bool,
    thinking_text: String,
    thinking_signature: String,
    refused: bool,
}

impl BedrockStreamState {
    fn parse_arguments(&mut self) -> Result<Value> {
        if self.function_arguments.is_empty() {
            self.function_arguments = String::from("{}");
        }
        self.function_arguments.parse().with_context(|| {
            format!(
                "Tool call '{}' has non-JSON arguments '{}'",
                self.function_name, self.function_arguments
            )
        })
    }
}

/// Reasoning only ever arrives through `contentBlockDelta`: a Converse
/// `contentBlockStart` carries nothing but `toolUse`, so the thinking phase
/// opens at the first reasoning delta, whether it carries text or a
/// signature (a block whose reasoning is omitted streams only its
/// signature).
fn bedrock_handle_stream_event(
    smithy_type: &str,
    data: &Value,
    state: &mut BedrockStreamState,
    handler: &mut SseHandler,
) -> Result<()> {
    match smithy_type {
        "contentBlockStart" => {
            if let Some(tool_use) = data["start"]["toolUse"].as_object()
                && let (Some(id), Some(name)) = (
                    json_str_from_map(tool_use, "toolUseId"),
                    json_str_from_map(tool_use, "name"),
                )
            {
                if !state.function_name.is_empty() {
                    let arguments = state.parse_arguments()?;
                    handler.tool_call(ToolCall::new(
                        state.function_name.clone(),
                        arguments,
                        Some(state.function_id.clone()),
                    ))?;
                }
                state.function_arguments.clear();
                state.function_name = name.into();
                state.function_id = id.into();
            }
        }
        "contentBlockDelta" => {
            if let Some(text) = data["delta"]["text"].as_str() {
                handler.text(text)?;
            } else if let Some(text) = data["delta"]["reasoningContent"]["text"].as_str() {
                handler.thinking_started();
                state.reasoning_open = true;
                state.thinking_text.push_str(text);
            } else if let Some(signature) = data["delta"]["reasoningContent"]["signature"].as_str()
            {
                handler.thinking_started();
                state.reasoning_open = true;
                state.thinking_signature.push_str(signature);
            } else if let Some(redacted_data) =
                data["delta"]["reasoningContent"]["redactedContent"].as_str()
            {
                handler.thinking_block(ThinkingBlock::RedactedThinking {
                    data: redacted_data.to_string(),
                });
            } else if let Some(input) = data["delta"]["toolUse"]["input"].as_str() {
                state.function_arguments.push_str(input);
            }
        }
        "contentBlockStop" => {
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
        "metadata" => {
            if let Some(usage) = bedrock_parse_usage(&data["usage"]) {
                debug!("token-usage: {usage:?}");
                handler.usage(usage);
            }
        }
        "messageStop" if is_refusal_stop(&data["stopReason"]) => {
            state.refused = true;
        }
        _ => {}
    }
    Ok(())
}

async fn embeddings(builder: RequestBuilder) -> Result<EmbeddingsResponse> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;

    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }

    parse_embeddings(data, &headers)
}

/// The Cohere embed body InvokeModel returns carries no token counts; Bedrock
/// reports the input count in a response header instead.
fn parse_embeddings(data: Value, headers: &reqwest::header::HeaderMap) -> Result<EmbeddingsResponse> {
    let usage = headers
        .get("x-amzn-bedrock-input-token-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|input| TokenUsage {
            input_tokens: Some(input),
            ..Default::default()
        });
    let res_body: EmbeddingsResBody =
        serde_json::from_value(data).context("Invalid embeddings data")?;
    Ok(EmbeddingsResponse {
        vectors: res_body.embeddings,
        usage,
    })
}

#[derive(Deserialize)]
struct EmbeddingsResBody {
    embeddings: Vec<Vec<f32>>,
}

fn build_chat_completions_body(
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
        stream: _,
        prompt_cache_ttl,
        structured_output,
        cache_leading_user_block,
        history_uses_default_ttl,
        forbid_tool_calls: _,
    } = data;

    let system_message = extract_system_message(&mut messages);

    let mut network_image_urls = vec![];
    // Claude on Converse accepts text blocks after the toolResult blocks of
    // the same user message, and a separate user message would break
    // Converse's role alternation. Other Converse models reject text mixed
    // with tool results, so they rely on the copy in the tool output.
    let user_after_tool = is_anthropic_model(model) && model.accepts_user_after_tool();

    let messages_len = messages.len();
    let messages: Vec<Value> = messages
        .into_iter()
        .enumerate()
        .flat_map(|(i, message)| {
            let Message { role, content } = message;
            match content {
                MessageContent::Text(text) if role.is_assistant() && i != messages_len - 1 => {
                    vec![json!({ "role": role, "content": [ { "text": strip_think_tag(&text) } ] })]
                }
                MessageContent::Text(text) => vec![json!({
                    "role": role,
                    "content": [
                        {
                            "text": text,
                        }
                    ],
                })],
                MessageContent::Array(list) => {
                    let content: Vec<_> = list
                        .into_iter()
                        .map(|item| match item {
                            MessageContentPart::Text { text } => {
                                json!({"text": text})
                            }
                            MessageContentPart::ImageUrl {
                                image_url: ImageUrl { url },
                            } => {
                                if let Some((mime_type, data)) = url
                                    .strip_prefix("data:")
                                    .and_then(|v| v.split_once(";base64,"))
                                {
                                    json!({
                                        "image": {
                                            "format": mime_type.replace("image/", ""),
                                            "source": {
                                                "bytes": data,
                                            }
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
                    let user_text_block = |text: String| json!({ "text": text });
                    if !sequence {
                        let mut assistant_parts = vec![];
                        let mut user_parts = vec![];
                        for (index, tool_result) in tool_results.iter().enumerate() {
                            for block in &tool_result.thinking {
                                if let Some(part) = converse_reasoning_block(block) {
                                    assistant_parts.push(part);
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
                                        "text": round_text,
                                    }))
                                }
                            }
                            assistant_parts.push(json!({
                                "toolUse": {
                                    "toolUseId": tool_result.call.id,
                                    "name": tool_result.call.name,
                                    "input": tool_result.call.arguments,
                                }
                            }));
                            user_parts.push(json!({
                                "toolResult": {
                                    "toolUseId": tool_result.call.id,
                                    "content": bedrock_tool_result_blocks(tool_result)
                                }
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
                        // across tool-loop iterations, so prompt caching keeps hitting on
                        // earlier rounds instead of rewriting them every request.
                        // Sessions recorded before round tracking carry no `round_starts`;
                        // for those, fall back to the presence of round text, plus an ID
                        // backstop: split whenever a toolUseId would repeat within the
                        // current assistant message. Converse rejects duplicate toolUseIds
                        // in a single message.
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
                                if let Some(part) = converse_reasoning_block(block) {
                                    assistant_parts.push(part);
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
                                        "text": round_text,
                                    }))
                                }
                            }
                            assistant_parts.push(json!({
                                "toolUse": {
                                    "toolUseId": tool_result.call.id,
                                    "name": tool_result.call.name,
                                    "input": tool_result.call.arguments,
                                }
                            }));
                            user_parts.push(json!({
                                "toolResult": {
                                    "toolUseId": tool_result.call.id,
                                    "content": bedrock_tool_result_blocks(tool_result)
                                }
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
        "inferenceConfig": {},
        "messages": messages,
    });
    if let Some(v) = system_message {
        body["system"] = json!([
            {
                "text": v,
            }
        ])
    }

    if let Some(v) = model.max_tokens_param() {
        body["inferenceConfig"]["maxTokens"] = v.into();
    }
    if let Some(v) = temperature {
        body["inferenceConfig"]["temperature"] = v.into();
    }
    if let Some(v) = top_p {
        body["inferenceConfig"]["topP"] = v.into();
    }
    if let Some(v) = reasoning_effort {
        body["additionalModelRequestFields"] = json!({ "output_config": { "effort": v } });
    }
    if let Some(StructuredOutputSpec { name, schema }) = structured_output {
        // Converse takes the schema as a JSON-encoded string, not an object.
        let schema = serde_json::to_string(&convert_schema(&schema, SchemaDialect::Anthropic))?;
        body["outputConfig"] = json!({
            "textFormat": {
                "type": "json_schema",
                "structure": {
                    "jsonSchema": {
                        "schema": schema,
                        "name": name,
                    },
                },
            },
        });
    }
    if let Some(functions) = functions {
        let tools: Vec<_> = functions
            .iter()
            .map(|v| {
                json!({
                    "toolSpec": {
                        "name": v.name,
                        "description": v.description,
                        "inputSchema": {
                            "json": v.parameters,
                        },
                    }
                })
            })
            .collect();
        body["toolConfig"] = json!({
            "tools": tools,
        })
    }
    if prompt_cache && is_anthropic_model(model) {
        apply_prompt_cache_points(
            &mut body,
            prompt_cache_ttl.as_deref(),
            cache_leading_user_block,
            history_uses_default_ttl,
        );
    }
    Ok(body)
}

/// Converse rejects cachePoint blocks for models that don't support them
/// (e.g. openai.gpt-*), and text blocks mixed with toolResult blocks for
/// non-Claude models, so both cache points and the user's mid-turn text are
/// only sent to Anthropic models.
pub(super) fn is_anthropic_model(model: &Model) -> bool {
    let name = model.real_name();
    name.contains("anthropic.") || name.contains("claude")
}

/// Converse counterpart of the claude client's cache_control breakpoints:
/// a cachePoint after the tools, the system prompt, and the last two user
/// messages, and after the first block of the first user message under
/// `cache_leading_user_block`. See `apply_prompt_cache_breakpoints` in
/// claude.rs for why the last two, why `ttl` goes on every point unless
/// `history_uses_default_ttl` drops it from the two moving ones, and which
/// point the leading block displaces.
fn apply_prompt_cache_points(
    body: &mut Value,
    ttl: Option<&str>,
    cache_leading_user_block: bool,
    history_uses_default_ttl: bool,
) {
    let cache_point = match ttl {
        Some(ttl) => json!({ "cachePoint": { "type": "default", "ttl": ttl } }),
        None => json!({ "cachePoint": { "type": "default" } }),
    };
    let history_cache_point = if history_uses_default_ttl {
        json!({ "cachePoint": { "type": "default" } })
    } else {
        cache_point.clone()
    };
    let system_marked = match body.get_mut("system").and_then(|v| v.as_array_mut()) {
        Some(system) => {
            system.push(cache_point.clone());
            true
        }
        None => false,
    };
    let prefix_marked = cache_leading_user_block
        && body
            .get_mut("messages")
            .and_then(|v| v.as_array_mut())
            .and_then(|messages| messages.iter_mut().find(|m| m["role"] == "user"))
            .and_then(|message| message["content"].as_array_mut())
            .filter(|content| !content.is_empty())
            .map(|content| content.insert(1, cache_point.clone()))
            .is_some();
    if !(system_marked && prefix_marked)
        && let Some(tools) = body
            .get_mut("toolConfig")
            .and_then(|v| v.get_mut("tools"))
            .and_then(|v| v.as_array_mut())
    {
        tools.push(cache_point.clone());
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
        // Converse rejects a cachePoint with no preceding block, so an empty
        // content array (a tool-call pair with no results) passes the
        // breakpoint to an earlier user message. A leading block with nothing
        // after it already ends on its cachePoint.
        if let Some(content) = message["content"].as_array_mut()
            && !content.is_empty()
        {
            if content.last().and_then(|block| block.get("cachePoint")).is_none() {
                content.push(history_cache_point.clone());
            }
            remaining -= 1;
        }
    }
}

fn bedrock_parse_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    Some(TokenUsage {
        input_tokens: usage["inputTokens"].as_u64(),
        output_tokens: usage["outputTokens"].as_u64(),
        cache_creation_input_tokens: usage["cacheWriteInputTokens"].as_u64(),
        cache_read_input_tokens: usage["cacheReadInputTokens"].as_u64(),
        cache_creation_1h_input_tokens: bedrock_cache_write_1h_tokens(usage),
    })
}

/// The 1h rows of `cacheDetails`, trusted only when every row has a known TTL
/// and the rows add up to `cacheWriteInputTokens`; otherwise None, which
/// prices every write at 5m.
fn bedrock_cache_write_1h_tokens(usage: &Value) -> Option<u64> {
    let total = usage["cacheWriteInputTokens"].as_u64()?;
    let rows = usage["cacheDetails"].as_array().filter(|rows| !rows.is_empty())?;
    let (mut sum, mut one_hour) = (0u64, 0u64);
    for row in rows {
        let tokens = row["inputTokens"].as_u64()?;
        match row["ttl"].as_str()? {
            "1h" => one_hour = one_hour.checked_add(tokens)?,
            "5m" => {}
            _ => return None,
        }
        sum = sum.checked_add(tokens)?;
    }
    (sum == total).then_some(one_hour)
}

fn bedrock_tool_result_content(output: &Value) -> Value {
    match output {
        Value::Object(_) => json!({ "json": output }),
        Value::String(text) => json!({ "text": text }),
        _ => json!({ "text": output.to_string() }),
    }
}

fn bedrock_tool_result_blocks(tool_result: &ToolResult) -> Vec<Value> {
    let mut blocks = vec![bedrock_tool_result_content(&tool_result.output)];
    for (label, attachment) in tool_result.user_labeled_attachments() {
        if let Some(label) = label {
            blocks.push(json!({ "text": label }));
        }
        blocks.push(json!({
            "image": {
                "format": attachment.mime_type.replace("image/", ""),
                "source": { "bytes": attachment.data },
            }
        }));
    }
    blocks
}

/// Maps a ThinkingBlock (Anthropic tagged shape) to the Converse
/// reasoningContent union so signed blocks replay verbatim. OpenAI Responses
/// reasoning items have no Converse encoding, so they are dropped when the
/// session moves to Bedrock.
fn converse_reasoning_block(block: &ThinkingBlock) -> Option<Value> {
    match block {
        ThinkingBlock::Thinking {
            thinking,
            signature,
        } => Some(json!({
            "reasoningContent": {
                "reasoningText": {
                    "text": thinking,
                    "signature": signature,
                }
            }
        })),
        ThinkingBlock::RedactedThinking { data } => Some(json!({
            "reasoningContent": { "redactedContent": data }
        })),
        ThinkingBlock::Reasoning { .. } => None,
    }
}

fn extract_chat_completions(data: &Value) -> Result<ChatCompletionsOutput> {
    let mut text = String::new();
    let mut tool_calls = vec![];
    let mut thinking = vec![];
    if let Some(array) = data["output"]["message"]["content"].as_array() {
        for item in array {
            if let Some(v) = item["text"].as_str() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(v);
            } else if let Some(reasoning_text) =
                item["reasoningContent"]["reasoningText"].as_object()
            {
                let text = json_str_from_map(reasoning_text, "text").unwrap_or_default();
                let signature = json_str_from_map(reasoning_text, "signature").unwrap_or_default();
                if !text.is_empty() || !signature.is_empty() {
                    thinking.push(ThinkingBlock::Thinking {
                        thinking: text.to_string(),
                        signature: signature.to_string(),
                    });
                }
            } else if let Some(v) = item["reasoningContent"]["redactedContent"].as_str() {
                thinking.push(ThinkingBlock::RedactedThinking {
                    data: v.to_string(),
                });
            } else if let Some(tool_use) = item["toolUse"].as_object()
                && let (Some(id), Some(name), Some(input)) = (
                    json_str_from_map(tool_use, "toolUseId"),
                    json_str_from_map(tool_use, "name"),
                    tool_use.get("input"),
                )
            {
                tool_calls.push(ToolCall::new(
                    name.to_string(),
                    input.clone(),
                    Some(id.to_string()),
                ))
            }
        }
    }

    let refusal = is_refusal_stop(&data["stopReason"]).then(ProviderRefusal::default);
    let output = ChatCompletionsOutput {
        text,
        tool_calls,
        thinking,
        usage: bedrock_parse_usage(&data["usage"]),
        refusal,
        ..Default::default()
    };
    finish_extract(data, output)
}

/// Converse reports a model-side refusal as `content_filtered`.
/// `guardrail_intervened` is a user-configured guardrail whose message
/// arrives as ordinary content, so it is not a refusal.
fn is_refusal_stop(stop_reason: &Value) -> bool {
    matches!(stop_reason.as_str(), Some("content_filtered" | "refusal"))
}

#[derive(Debug)]
struct AwsCredentials {
    access_key_id: String,
    secret_access_key: String,
    region: String,
    session_token: Option<String>,
}

#[derive(Debug)]
struct AwsRequest {
    method: Method,
    host: String,
    service: String,
    uri: String,
    querystring: String,
    headers: IndexMap<String, String>,
    body: String,
}

fn aws_fetch(
    client: &ReqwestClient,
    credentials: &AwsCredentials,
    request: AwsRequest,
) -> Result<RequestBuilder> {
    let AwsRequest {
        method,
        host,
        service,
        uri,
        querystring,
        mut headers,
        body,
    } = request;
    let region = &credentials.region;

    let endpoint = format!("https://{host}{uri}");

    let now: DateTime<Utc> = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = amz_date[0..8].to_string();
    headers.insert("host".into(), host.clone());
    headers.insert("x-amz-date".into(), amz_date.clone());
    if let Some(token) = credentials.session_token.clone() {
        headers.insert("x-amz-security-token".into(), token);
    }

    let canonical_headers = headers
        .iter()
        .map(|(key, value)| format!("{key}:{value}\n"))
        .collect::<Vec<_>>()
        .join("");

    let signed_headers = headers
        .iter()
        .map(|(key, _)| key.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let payload_hash = sha256(&body);

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method,
        encode_uri(&uri),
        querystring,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let algorithm = "AWS4-HMAC-SHA256";
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        amz_date,
        credential_scope,
        sha256(&canonical_request)
    );

    let signing_key = gen_signing_key(
        &credentials.secret_access_key,
        &date_stamp,
        region,
        &service,
    );
    let signature = hmac_sha256(&signing_key, &string_to_sign);
    let signature = hex_encode(&signature);

    let authorization_header = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm, credentials.access_key_id, credential_scope, signed_headers, signature
    );

    headers.insert("authorization".into(), authorization_header);

    debug!("Request {endpoint} {body}");

    let mut request_builder = client.request(method, endpoint).body(body);

    for (key, value) in &headers {
        request_builder = request_builder.header(key, value);
    }

    Ok(request_builder)
}

fn gen_signing_key(key: &str, date_stamp: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{key}").as_bytes(), date_stamp);
    let k_region = hmac_sha256(&k_date, region);
    let k_service = hmac_sha256(&k_region, service);
    hmac_sha256(&k_service, "aws4_request")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::{FunctionDeclaration, ImageAttachment, ToolCall, ToolResult};

    #[test]
    fn embeddings_take_input_tokens_from_the_response_header() {
        let body = || json!({"embeddings": [[0.5, 0.25]], "id": "x", "texts": ["hi"]});
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-amzn-bedrock-input-token-count", "12".parse().unwrap());

        let resp = parse_embeddings(body(), &headers).unwrap();
        assert_eq!(resp.vectors, vec![vec![0.5, 0.25]]);
        assert_eq!(resp.usage.unwrap().input_tokens, Some(12));

        let unreported = parse_embeddings(body(), &reqwest::header::HeaderMap::new()).unwrap();
        assert_eq!(unreported.usage, None);
    }

    fn usage_with_cache_details(details: Value) -> Value {
        json!({
            "inputTokens": 0,
            "cacheReadInputTokens": 0,
            "cacheWriteInputTokens": 1_000_000,
            "cacheDetails": details,
            "outputTokens": 0,
        })
    }

    #[test]
    fn parse_usage_sums_the_1h_rows_of_cache_details_in_any_order() {
        let usage = bedrock_parse_usage(&usage_with_cache_details(json!([
            {"ttl": "5m", "inputTokens": 500_000},
            {"ttl": "1h", "inputTokens": 250_000},
            {"ttl": "1h", "inputTokens": 250_000},
        ])))
        .unwrap();
        assert_eq!(usage.cache_creation_input_tokens, Some(1_000_000));
        assert_eq!(usage.cache_creation_1h_input_tokens, Some(500_000));

        let only_5m = bedrock_parse_usage(&usage_with_cache_details(json!([
            {"ttl": "5m", "inputTokens": 1_000_000},
        ])))
        .unwrap();
        assert_eq!(only_5m.cache_creation_1h_input_tokens, Some(0));
    }

    #[test]
    fn parse_usage_ignores_a_cache_details_split_it_cannot_trust() {
        let untrusted = [
            Value::Null,
            json!([]),
            json!([{"ttl": "1h", "inputTokens": 250_000}, {"ttl": "24h", "inputTokens": 750_000}]),
            json!([{"ttl": "1h", "inputTokens": 250_000}, {"ttl": "5m", "inputTokens": 700_000}]),
            json!([{"ttl": "1h", "inputTokens": 250_000}, {"inputTokens": 750_000}]),
            json!([{"ttl": "1h", "inputTokens": 250_000}, {"ttl": "5m"}]),
        ];
        for details in untrusted {
            let usage = bedrock_parse_usage(&usage_with_cache_details(details.clone())).unwrap();
            assert_eq!(usage.cache_creation_1h_input_tokens, None, "{details}");
        }

        let no_total = json!({"cacheDetails": [{"ttl": "1h", "inputTokens": 1}]});
        assert_eq!(
            bedrock_parse_usage(&no_total)
                .unwrap()
                .cache_creation_1h_input_tokens,
            None
        );
    }

    #[test]
    fn native_structured_output_dialect_is_anthropic() {
        let client = BedrockClient {
            app_config: std::sync::Arc::new(crate::config::AppConfig::default()),
            config: BedrockConfig::default(),
            model: Model::new("bedrock", "anthropic.claude-sonnet-4"),
        };

        assert_eq!(
            client.native_structured_output_dialect(),
            Some(SchemaDialect::Anthropic)
        );
    }

    #[test]
    fn interleaved_user_parts_keep_their_order() {
        let body = build_chat_completions_body(
            interleaved_user_data(),
            &Model::new("bedrock", "test"),
            false,
        )
        .unwrap();

        assert_eq!(
            body["messages"][0]["content"],
            json!([
                { "text": "before" },
                { "image": { "format": "png", "source": { "bytes": "QQ==" } } },
                { "text": "after" },
                { "image": { "format": "jpeg", "source": { "bytes": "Qg==" } } },
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn interleaved_user_parts_keep_their_order_with_prompt_cache() {
        let body = build_chat_completions_body(
            interleaved_user_data(),
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            true,
        )
        .unwrap();

        assert_eq!(
            body["messages"][0]["content"],
            json!([
                { "text": "before" },
                { "image": { "format": "png", "source": { "bytes": "QQ==" } } },
                { "text": "after" },
                { "image": { "format": "jpeg", "source": { "bytes": "Qg==" } } },
                { "cachePoint": { "type": "default" } },
            ]),
            "body: {body}"
        );
    }

    fn tool_result(output: Value) -> ToolResult {
        ToolResult {
            call: ToolCall::new(
                "fs_read".into(),
                json!({"path": "x"}),
                Some("tool_A".into()),
            ),
            output,
            text: None,
            thinking: vec![],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        }
    }

    fn sequence_tool_result(id: &str, text: Option<&str>) -> ToolResult {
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

    fn build_body_with(tool_results: Vec<ToolResult>, text: &str, sequence: bool) -> Value {
        build_body_for(&Model::new("bedrock", "test"), tool_results, text, sequence, vec![], false)
    }

    fn build_body(tool_results: Vec<ToolResult>) -> Value {
        build_body_with(tool_results, "", true)
    }

    fn build_body_rounds(tool_results: Vec<ToolResult>, round_starts: Vec<usize>) -> Value {
        build_body_for(&Model::new("bedrock", "test"), tool_results, "", true, round_starts, false)
    }

    fn build_body_for(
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
        build_chat_completions_body(data, model, prompt_cache)
            .unwrap()
    }

    fn tool_result_content_block(output: Value) -> Value {
        let body = build_body(vec![tool_result(output)]);
        body["messages"][2]["content"][0]["toolResult"]["content"][0].clone()
    }

    #[test]
    fn forbid_tool_calls_leaves_the_converse_body_unchanged() {
        let model = Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0");
        let body = |forbid| {
            build_chat_completions_body(
                ChatCompletionsData {
                    forbid_tool_calls: forbid,
                    ..cache_fixture(None)
                },
                &model,
                false,
            )
            .unwrap()
        };

        assert_eq!(body(true), body(false));
        assert!(body(true)["toolConfig"]["tools"].is_array());
    }

    fn image_attachment(mime_type: &str, data: &str) -> ImageAttachment {
        ImageAttachment {
            source: "/tmp/a".into(),
            mime_type: mime_type.into(),
            data: data.into(),
        }
    }

    fn jpeg_tool_result(id: &str) -> ToolResult {
        ToolResult {
            call: ToolCall::new("fs_read".into(), json!({"path": "x"}), Some(id.into())),
            ..tool_result(json!({"a": 1}))
        }
        .with_attachments(vec![image_attachment("image/jpeg", "aGVsbG8=")])
    }

    fn expected_jpeg_content() -> Value {
        json!([
            {"json": {"a": 1}},
            {"image": {"format": "jpeg", "source": {"bytes": "aGVsbG8="}}}
        ])
    }

    fn assert_unique_tool_use_ids_per_message(body: &Value) {
        for message in body["messages"].as_array().unwrap() {
            let Some(content) = message["content"].as_array() else {
                continue;
            };
            let mut seen = HashSet::new();
            for block in content {
                if let Some(id) = block["toolUse"]["toolUseId"].as_str() {
                    assert!(
                        seen.insert(id.to_string()),
                        "duplicate toolUseId `{id}` within a single assistant message: {message}"
                    );
                }
            }
        }
    }

    fn cache_fixture(prompt_cache_ttl: Option<&str>) -> ChatCompletionsData {
        ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::System, MessageContent::Text("sys".to_string())),
                Message::new(MessageRole::User, MessageContent::Text("hello".to_string())),
                Message::new(
                    MessageRole::Assistant,
                    MessageContent::Text("hi".to_string()),
                ),
                Message::new(MessageRole::User, MessageContent::Text("again".to_string())),
            ],
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: Some(vec![FunctionDeclaration {
                name: "fs_read".to_string(),
                description: "Read a file".to_string(),
                parameters: Default::default(),
                agent: false,
            }]),
            stream: false,
            prompt_cache_ttl: prompt_cache_ttl.map(str::to_string),
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        }
    }

    /// The system, tools and two message cache points all carry `cache_point`.
    fn assert_cache_points(body: &Value, cache_point: &Value) {
        assert_eq!(
            body["system"].as_array().unwrap().last(),
            Some(cache_point),
            "body: {body}"
        );
        assert_eq!(
            body["toolConfig"]["tools"].as_array().unwrap().last(),
            Some(cache_point),
            "body: {body}"
        );
        let messages = body["messages"].as_array().unwrap();
        for idx in [0, 2] {
            assert_eq!(
                messages[idx]["content"].as_array().unwrap().last(),
                Some(cache_point),
                "body: {body}"
            );
        }
        assert!(
            messages[1]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|block| block.get("cachePoint").is_none()),
            "assistant messages must not get cache points: {body}"
        );
    }

    #[test]
    fn test_bedrock_prompt_cache_inserts_cache_points_for_anthropic_models() {
        let body = build_chat_completions_body(
            cache_fixture(None),
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            true,
        )
        .unwrap();

        assert_cache_points(&body, &json!({ "cachePoint": { "type": "default" } }));
        assert!(!body.to_string().contains("ttl"), "body: {body}");
    }

    #[test]
    fn test_bedrock_prompt_cache_ttl_marks_every_cache_point() {
        let body = build_chat_completions_body(
            cache_fixture(Some("1h")),
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            true,
        )
        .unwrap();

        assert_cache_points(
            &body,
            &json!({ "cachePoint": { "type": "default", "ttl": "1h" } }),
        );
        assert_eq!(body.to_string().matches("\"ttl\"").count(), 4, "body: {body}");
    }

    #[test]
    fn test_bedrock_default_ttl_history_keeps_the_ttl_on_system_and_tools_only() {
        let mut data = cache_fixture(Some("1h"));
        data.history_uses_default_ttl = true;
        let body = build_chat_completions_body(
            data,
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            true,
        )
        .unwrap();

        let stable = json!({ "cachePoint": { "type": "default", "ttl": "1h" } });
        assert_eq!(body["system"].as_array().unwrap().last(), Some(&stable));
        assert_eq!(
            body["toolConfig"]["tools"].as_array().unwrap().last(),
            Some(&stable)
        );
        let messages = body["messages"].as_array().unwrap();
        for idx in [0, 2] {
            assert_eq!(
                messages[idx]["content"].as_array().unwrap().last(),
                Some(&json!({ "cachePoint": { "type": "default" } })),
                "body: {body}"
            );
        }
        assert_eq!(
            body.to_string().matches("\"ttl\"").count(),
            2,
            "body: {body}"
        );
    }

    fn cache_point_fixture() -> Value {
        json!({
            "system": [{ "text": "sys" }],
            "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
            "messages": [
                { "role": "user", "content": [{ "text": "hello" }] },
                { "role": "assistant", "content": [{ "text": "hi" }] },
                { "role": "user", "content": [{ "text": "again" }] },
            ],
        })
    }

    #[test]
    fn test_bedrock_prompt_cache_points_exact_shape_without_ttl() {
        let mut body = cache_point_fixture();
        apply_prompt_cache_points(&mut body, None, false, false);
        assert_eq!(
            body,
            json!({
                "system": [{ "text": "sys" }, { "cachePoint": { "type": "default" } }],
                "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }, { "cachePoint": { "type": "default" } }] },
                "messages": [
                    { "role": "user", "content": [{ "text": "hello" }, { "cachePoint": { "type": "default" } }] },
                    { "role": "assistant", "content": [{ "text": "hi" }] },
                    { "role": "user", "content": [{ "text": "again" }, { "cachePoint": { "type": "default" } }] },
                ],
            })
        );
    }

    #[test]
    fn test_bedrock_prompt_cache_points_exact_shape_with_ttl() {
        let mut body = cache_point_fixture();
        apply_prompt_cache_points(&mut body, Some("1h"), false, false);
        assert_eq!(
            body,
            json!({
                "system": [{ "text": "sys" }, { "cachePoint": { "type": "default", "ttl": "1h" } }],
                "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }, { "cachePoint": { "type": "default", "ttl": "1h" } }] },
                "messages": [
                    { "role": "user", "content": [{ "text": "hello" }, { "cachePoint": { "type": "default", "ttl": "1h" } }] },
                    { "role": "assistant", "content": [{ "text": "hi" }] },
                    { "role": "user", "content": [{ "text": "again" }, { "cachePoint": { "type": "default", "ttl": "1h" } }] },
                ],
            })
        );
    }

    #[test]
    fn test_bedrock_leading_user_block_takes_the_tools_point_on_the_first_turn() {
        let mut body = json!({
            "system": [{ "text": "sys" }],
            "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
            "messages": [
                { "role": "user", "content": [{ "text": "shared" }, { "text": "item" }] },
            ],
        });
        apply_prompt_cache_points(&mut body, None, true, false);

        let cache_point = json!({ "cachePoint": { "type": "default" } });
        assert_eq!(
            body,
            json!({
                "system": [{ "text": "sys" }, cache_point],
                "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
                "messages": [
                    { "role": "user", "content": [{ "text": "shared" }, cache_point, { "text": "item" }, cache_point] },
                ],
            })
        );
    }

    #[test]
    fn test_bedrock_leading_user_block_keeps_its_ttl_with_default_ttl_history() {
        let mut body = json!({
            "system": [{ "text": "sys" }],
            "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
            "messages": [
                { "role": "user", "content": [{ "text": "shared" }, { "text": "item" }] },
                { "role": "assistant", "content": [{ "text": "hi" }] },
                { "role": "user", "content": [{ "text": "again" }] },
            ],
        });
        apply_prompt_cache_points(&mut body, Some("1h"), true, true);

        let stable = json!({ "cachePoint": { "type": "default", "ttl": "1h" } });
        let moving = json!({ "cachePoint": { "type": "default" } });
        assert_eq!(
            body,
            json!({
                "system": [{ "text": "sys" }, stable],
                "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
                "messages": [
                    { "role": "user", "content": [{ "text": "shared" }, stable, { "text": "item" }, moving] },
                    { "role": "assistant", "content": [{ "text": "hi" }] },
                    { "role": "user", "content": [{ "text": "again" }, moving] },
                ],
            })
        );
    }

    #[test]
    fn test_bedrock_one_block_leading_message_keeps_its_ttl_with_default_ttl_history() {
        let mut body = json!({
            "system": [{ "text": "sys" }],
            "messages": [{ "role": "user", "content": [{ "text": "shared" }] }],
        });
        apply_prompt_cache_points(&mut body, Some("1h"), true, true);

        assert_eq!(
            body["messages"][0]["content"],
            json!([{ "text": "shared" }, { "cachePoint": { "type": "default", "ttl": "1h" } }]),
            "body: {body}"
        );
    }

    #[test]
    fn test_bedrock_leading_user_block_on_a_later_turn_stays_within_four_points() {
        let mut body = json!({
            "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
            "messages": [
                { "role": "user", "content": [{ "text": "shared" }, { "text": "item" }] },
                { "role": "assistant", "content": [{ "text": "hi" }] },
                { "role": "user", "content": [{ "text": "again" }] },
                { "role": "assistant", "content": [{ "text": "hi" }] },
                { "role": "user", "content": [{ "text": "more" }] },
            ],
        });
        apply_prompt_cache_points(&mut body, None, true, false);

        assert_eq!(body.to_string().matches("cachePoint").count(), 4, "body: {body}");
        assert!(
            body["toolConfig"]["tools"][1]["cachePoint"].is_object(),
            "without a system prompt the tools keep their point: {body}"
        );
        let first = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(first.len(), 3, "body: {body}");
        assert!(first[1]["cachePoint"].is_object(), "body: {body}");
    }

    #[test]
    fn test_bedrock_cache_points_never_exceed_four_in_any_combination() {
        for system in [false, true] {
            for leading in [false, true] {
                for user_turns in 1..=3usize {
                    for first_blocks in [1usize, 2] {
                        let mut first = vec![json!({ "text": "shared" })];
                        if first_blocks == 2 {
                            first.push(json!({ "text": "item" }));
                        }
                        let mut messages = vec![json!({ "role": "user", "content": first })];
                        for turn in 1..user_turns {
                            messages.push(json!({ "role": "assistant", "content": [{ "text": "hi" }] }));
                            messages.push(json!({ "role": "user", "content": [{ "text": format!("more {turn}") }] }));
                        }
                        let mut body = json!({
                            "toolConfig": { "tools": [{ "toolSpec": { "name": "a" } }] },
                            "messages": messages,
                        });
                        if system {
                            body["system"] = json!([{ "text": "sys" }]);
                        }

                        apply_prompt_cache_points(&mut body, None, leading, false);

                        // A one-block leading message inside the last two
                        // already ends on its own point, which then counts
                        // as that message's trailing point.
                        let shared_point = leading && first_blocks == 1 && user_turns <= 2;
                        let expected = usize::from(!(system && leading))
                            + usize::from(system)
                            + usize::from(leading)
                            + user_turns.min(2)
                            - usize::from(shared_point);
                        let count = body.to_string().matches("cachePoint").count();
                        assert_eq!(count, expected, "body: {body}");
                        assert!(count <= 4, "body: {body}");
                        for message in body["messages"].as_array().unwrap() {
                            let content = message["content"].as_array().unwrap();
                            assert!(content[0].get("cachePoint").is_none(), "body: {body}");
                            assert!(
                                content.windows(2).all(|pair| pair[0].get("cachePoint").is_none()
                                    || pair[1].get("cachePoint").is_none()),
                                "body: {body}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_bedrock_prompt_cache_skips_non_anthropic_models() {
        let body = build_chat_completions_body(
            cache_fixture(None),
            &Model::new("bedrock", "openai.gpt-oss-120b-1:0"),
            true,
        )
        .unwrap();

        assert!(!body.to_string().contains("cachePoint"), "body: {body}");
    }

    /// Converse rejects a cachePoint with no preceding block, so a user
    /// message with an empty content array must be skipped and the
    /// breakpoint placed on an earlier user message instead.
    #[test]
    fn test_bedrock_prompt_cache_skips_empty_user_content() {
        let mut body = json!({
            "messages": [
                { "role": "user", "content": [ { "text": "hello" } ] },
                { "role": "assistant", "content": [ { "text": "hi" } ] },
                { "role": "user", "content": [ { "text": "again" } ] },
                { "role": "assistant", "content": [ { "text": "calling" } ] },
                { "role": "user", "content": [] },
            ],
        });
        apply_prompt_cache_points(&mut body, Some("1h"), false, false);

        let cache_point = json!({ "cachePoint": { "type": "default", "ttl": "1h" } });
        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages[4]["content"].as_array().unwrap().is_empty(),
            "empty user content must not get a cachePoint: {body}"
        );
        for idx in [0, 2] {
            assert_eq!(
                messages[idx]["content"].as_array().unwrap().last(),
                Some(&cache_point),
                "body: {body}"
            );
        }
    }

    #[test]
    fn sequence_splits_on_round_text() {
        let body = build_body(vec![
            sequence_tool_result("toolu_A", None),
            sequence_tool_result("toolu_B", None),
            sequence_tool_result("toolu_C", Some("running another tool")),
        ]);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 5, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    #[test]
    fn sequence_splits_on_reused_id_in_textless_round() {
        let body = build_body(vec![
            sequence_tool_result("toolu_A", None),
            sequence_tool_result("toolu_B", None),
            sequence_tool_result("toolu_A", None),
        ]);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 5, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    /// Legacy sessions recorded before round tracking carry no
    /// `round_starts`; without a text marker or an ID collision their
    /// textless rounds still serialize merged (the pre-round-tracking shape).
    #[test]
    fn sequence_keeps_textless_rounds_merged_when_ids_are_unique() {
        let body = build_body(vec![
            sequence_tool_result("toolu_A", None),
            sequence_tool_result("toolu_B", None),
            sequence_tool_result("toolu_C", None),
        ]);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 3, "body: {body}");
        assert_unique_tool_use_ids_per_message(&body);
    }

    /// Regression: textless tool-loop rounds must split into one
    /// assistant/user pair per recorded round so the serialized history stays
    /// append-only across iterations and prompt caching keeps hitting on
    /// earlier rounds (mirrors the claude client's round_starts handling).
    #[test]
    fn sequence_splits_on_round_starts_without_text() {
        let body = build_body_rounds(
            vec![
                sequence_tool_result("toolu_A", None),
                sequence_tool_result("toolu_B", None),
                sequence_tool_result("toolu_C", None),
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
    /// messages, so the prompt-cache prefix keeps matching.
    #[test]
    fn round_history_is_append_only_across_iterations() {
        let two = build_body_rounds(
            vec![
                sequence_tool_result("toolu_A", None),
                sequence_tool_result("toolu_B", None),
            ],
            vec![1],
        );
        let three = build_body_rounds(
            vec![
                sequence_tool_result("toolu_A", None),
                sequence_tool_result("toolu_B", None),
                sequence_tool_result("toolu_C", None),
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
    fn non_sequence_emits_assistant_user_pair() {
        let body = build_body_with(
            vec![
                sequence_tool_result("toolu_A", None),
                sequence_tool_result("toolu_B", None),
            ],
            "",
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
        let body = build_body_with(vec![], "leftover text", false);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    #[test]
    fn sequence_empty_tool_results_emits_no_messages() {
        let body = build_body_with(vec![], "leftover text", true);

        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1, "body: {body}");
    }

    #[test]
    fn test_bedrock_tool_result_object_uses_json_block() {
        assert_eq!(
            tool_result_content_block(json!({"output": "ok"})),
            json!({"json": {"output": "ok"}})
        );
        assert_eq!(tool_result_content_block(json!({})), json!({"json": {}}));
    }

    #[test]
    fn test_bedrock_tool_result_array_uses_text_block() {
        assert_eq!(
            tool_result_content_block(json!([{"id": 1}, {"id": 2}])),
            json!({"text": "[{\"id\":1},{\"id\":2}]"})
        );
    }

    #[test]
    fn test_bedrock_tool_result_scalars_use_text_block() {
        assert_eq!(
            tool_result_content_block(json!("plain text")),
            json!({"text": "plain text"})
        );
        assert_eq!(tool_result_content_block(json!(42)), json!({"text": "42"}));
        assert_eq!(
            tool_result_content_block(json!(null)),
            json!({"text": "null"})
        );
    }

    #[test]
    fn test_bedrock_tool_result_without_attachments_has_single_block() {
        let body = build_body(vec![tool_result(json!({"a": 1}))]);

        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["content"],
            json!([{"json": {"a": 1}}]),
            "body: {body}"
        );
    }

    #[test]
    fn test_bedrock_tool_result_appends_image_blocks() {
        for sequence in [false, true] {
            let body = build_body_with(vec![jpeg_tool_result("tool_A")], "", sequence);

            assert_eq!(
                body["messages"][2]["content"][0]["toolResult"]["content"],
                expected_jpeg_content(),
                "body: {body}"
            );
        }
    }

    #[test]
    fn test_bedrock_round_starts_tool_result_appends_image_blocks() {
        let body = build_body_rounds(
            vec![sequence_tool_result("tool_A", None), jpeg_tool_result("tool_B")],
            vec![0, 1],
        );

        assert_eq!(body["messages"].as_array().unwrap().len(), 5, "body: {body}");
        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["content"],
            json!([{"text": "ok"}]),
            "body: {body}"
        );
        assert_eq!(
            body["messages"][4]["content"][0]["toolResult"]["content"],
            expected_jpeg_content(),
            "body: {body}"
        );
    }

    /// A line the user sent mid-turn rides on the tool result that handed
    /// it over, so its image is an image block of that toolResult, after
    /// the tool's own and after a text block naming it as the user's. The
    /// tool's own image keeps its unlabeled shape.
    #[test]
    fn test_bedrock_mid_turn_lines_image_is_a_block_of_its_tool_result() {
        let mut result = jpeg_tool_result("tool_A");
        result
            .attachments
            .push(image_attachment("image/png", "dXNlcg=="));
        result.user_messages = vec!["see [Image #1]".into()];
        result.user_images = vec!["/tmp/a".into()];
        result.user_message_images = vec![vec!["/tmp/a".into()]];
        let body = build_body_with(vec![result], "", false);

        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["content"],
            json!([
                {"json": {"a": 1}},
                {"image": {"format": "jpeg", "source": {"bytes": "aGVsbG8="}}},
                {"text": "Image #1 from the user's message sent mid-turn"},
                {"image": {"format": "png", "source": {"bytes": "dXNlcg=="}}}
            ]),
            "body: {body}"
        );
    }

    #[test]
    fn test_bedrock_tool_result_images_keep_order_and_format() {
        let result = tool_result(json!("done")).with_attachments(vec![
            image_attachment("image/gif", "Z2lm"),
            image_attachment("image/png", "cG5n"),
        ]);
        let body = build_body(vec![result]);

        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["content"],
            json!([
                {"text": "done"},
                {"image": {"format": "gif", "source": {"bytes": "Z2lm"}}},
                {"image": {"format": "png", "source": {"bytes": "cG5n"}}}
            ]),
            "body: {body}"
        );
    }

    fn thinking_tool_result() -> ToolResult {
        ToolResult {
            call: ToolCall::new(
                "fs_read".into(),
                json!({"path": "x"}),
                Some("tool_A".into()),
            ),
            output: json!("ok"),
            text: None,
            thinking: vec![
                ThinkingBlock::Thinking {
                    thinking: "let me think".into(),
                    signature: "sig123".into(),
                },
                ThinkingBlock::RedactedThinking {
                    data: "b64data".into(),
                },
            ],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        }
    }

    #[test]
    fn replays_thinking_blocks_in_converse_shape() {
        for sequence in [false, true] {
            let body = build_body_with(vec![thinking_tool_result()], "", sequence);

            let content = body["messages"][1]["content"].as_array().unwrap();
            assert_eq!(
                content[0],
                json!({
                    "reasoningContent": {
                        "reasoningText": { "text": "let me think", "signature": "sig123" }
                    }
                }),
                "body: {body}"
            );
            assert_eq!(
                content[1],
                json!({ "reasoningContent": { "redactedContent": "b64data" } }),
                "body: {body}"
            );
            assert!(content[2].get("toolUse").is_some(), "body: {body}");
        }
    }

    #[test]
    fn skips_openai_reasoning_blocks_in_converse_shape() {
        let reasoning = ToolResult {
            call: ToolCall::new(
                "fs_read".into(),
                json!({"path": "x"}),
                Some("tool_A".into()),
            ),
            output: json!("ok"),
            text: None,
            thinking: vec![ThinkingBlock::Reasoning {
                id: "rs_1".into(),
                summary: json!([{ "type": "summary_text", "text": "thinking" }]),
                encrypted_content: Some("enc123".into()),
            }],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        };

        for sequence in [false, true] {
            let body = build_body_with(vec![reasoning.clone()], "", sequence);

            let content = body["messages"][1]["content"].as_array().unwrap();
            assert_eq!(content.len(), 1, "body: {body}");
            assert!(content[0].get("toolUse").is_some(), "body: {body}");
        }
    }

    #[test]
    fn extract_chat_completions_captures_reasoning_content() {
        let data = json!({
            "output": {
                "message": {
                    "content": [
                        {
                            "reasoningContent": {
                                "reasoningText": { "text": "let me think", "signature": "sig123" }
                            }
                        },
                        { "reasoningContent": { "redactedContent": "b64data" } },
                        {
                            "reasoningContent": {
                                "reasoningText": { "signature": "sig_only" }
                            }
                        },
                        { "reasoningContent": { "reasoningText": { "text": "" } } },
                        { "reasoningContent": { "reasoningText": {} } },
                        { "text": "answer" },
                        {
                            "toolUse": {
                                "toolUseId": "tool_A",
                                "name": "fs_read",
                                "input": { "path": "x" }
                            }
                        }
                    ]
                }
            }
        });

        let output = extract_chat_completions(&data).unwrap();

        assert_eq!(output.text, "answer");
        assert_eq!(output.tool_calls.len(), 1);
        assert_eq!(output.thinking.len(), 3);
        match &output.thinking[0] {
            ThinkingBlock::Thinking {
                thinking,
                signature,
            } => {
                assert_eq!(thinking, "let me think");
                assert_eq!(signature, "sig123");
            }
            other => panic!("unexpected block: {other:?}"),
        }
        assert!(matches!(
            &output.thinking[1],
            ThinkingBlock::RedactedThinking { data } if data == "b64data"
        ));
        assert!(matches!(
            &output.thinking[2],
            ThinkingBlock::Thinking { thinking, signature }
                if thinking.is_empty() && signature == "sig_only"
        ));
    }

    mod thinking_events {
        use super::*;
        use crate::client::stream::test_support::{
            ThisThreadRecording, detached_pair, detached_pair_with_text, new_handler,
        };
        use crate::events::{Event, Origin};

        fn feed(events: &[(&str, Value)]) -> (Vec<Event>, SseHandler) {
            let recording = ThisThreadRecording::install();
            let (mut handler, _rx) = new_handler();
            let mut state = BedrockStreamState::default();
            for (smithy_type, data) in events {
                bedrock_handle_stream_event(smithy_type, data, &mut state, &mut handler).unwrap();
            }
            (recording.events(), handler)
        }

        #[test]
        #[serial_test::serial]
        fn the_first_reasoning_delta_opens_the_phase_once() {
            let (events, _) = feed(&[
                ("contentBlockStart", json!({ "contentBlockIndex": 0 })),
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": "let me" } } }),
                ),
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": " think" } } }),
                ),
            ]);
            assert_eq!(
                events,
                vec![Event::ThinkingStarted {
                    origin: Origin::detached()
                }]
            );
        }

        #[test]
        #[serial_test::serial]
        fn a_block_stop_closes_the_phase_once() {
            let (events, handler) = feed(&[
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": "hmm" } } }),
                ),
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "signature": "sig" } } }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 0 })),
                ("contentBlockDelta", json!({ "delta": { "text": "answer" } })),
                ("contentBlockStop", json!({ "contentBlockIndex": 1 })),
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
        fn two_reasoning_blocks_publish_a_pair_each() {
            let (events, _) = feed(&[
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": "first" } } }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 0 })),
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": "second" } } }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 1 })),
            ]);
            assert_eq!(
                events,
                [
                    detached_pair_with_text("first"),
                    detached_pair_with_text("second")
                ]
                .concat()
            );
        }

        #[test]
        #[serial_test::serial]
        fn an_empty_unsigned_reasoning_block_is_not_kept() {
            let (events, handler) = feed(&[
                (
                    "contentBlockDelta",
                    json!({ "delta": { "reasoningContent": { "text": "" } } }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 0 })),
            ]);
            assert_eq!(events, detached_pair());
            let (_, _, thinking, _) = handler.take();
            assert!(thinking.is_empty(), "{thinking:?}");
        }

        /// Interleaved reasoning around the reply text, then a tool call.
        /// `reasoning` is the text each reasoning block streams, or None for
        /// a block that carries only its signature.
        fn interleaved_events(reasoning: Option<&str>) -> Vec<(&'static str, Value)> {
            let reasoning_block = |index: usize, signature: &str| {
                let mut events = vec![("contentBlockStart", json!({ "contentBlockIndex": index }))];
                if let Some(reasoning) = reasoning {
                    events.push((
                        "contentBlockDelta",
                        json!({
                            "contentBlockIndex": index,
                            "delta": { "reasoningContent": { "text": reasoning } }
                        }),
                    ));
                }
                events.push((
                    "contentBlockDelta",
                    json!({
                        "contentBlockIndex": index,
                        "delta": { "reasoningContent": { "signature": signature } }
                    }),
                ));
                events.push(("contentBlockStop", json!({ "contentBlockIndex": index })));
                events
            };
            let mut events = reasoning_block(0, "sig_a");
            events.extend([
                (
                    "contentBlockDelta",
                    json!({ "contentBlockIndex": 1, "delta": { "text": "visible " } }),
                ),
                (
                    "contentBlockDelta",
                    json!({ "contentBlockIndex": 1, "delta": { "text": "reply" } }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 1 })),
            ]);
            events.extend(reasoning_block(2, "sig_b"));
            events.extend([
                (
                    "contentBlockStart",
                    json!({
                        "contentBlockIndex": 3,
                        "start": { "toolUse": { "toolUseId": "tool_1", "name": "agent__collect" } }
                    }),
                ),
                (
                    "contentBlockDelta",
                    json!({
                        "contentBlockIndex": 3,
                        "delta": { "toolUse": { "input": "{\"id\":\"agent_x\"}" } }
                    }),
                ),
                ("contentBlockStop", json!({ "contentBlockIndex": 3 })),
                ("messageStop", json!({ "stopReason": "tool_use" })),
            ]);
            events
        }

        fn assert_interleaved_response_survives(reasoning: Option<&str>) {
            let (mut handler, mut rx) = new_handler();
            let mut state = BedrockStreamState::default();
            for (smithy_type, data) in &interleaved_events(reasoning) {
                bedrock_handle_stream_event(smithy_type, data, &mut state, &mut handler).unwrap();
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
            let reasoning = reasoning.unwrap_or_default();
            assert_eq!(
                json!(blocks),
                json!([
                    { "type": "thinking", "thinking": reasoning, "signature": "sig_a" },
                    { "type": "thinking", "thinking": reasoning, "signature": "sig_b" },
                ])
            );
        }

        #[test]
        fn text_between_two_reasoning_blocks_survives_with_both_blocks_in_order() {
            assert_interleaved_response_survives(Some("hmm"));
        }

        #[test]
        fn signature_only_reasoning_blocks_are_kept_apart_around_the_text() {
            assert_interleaved_response_survives(None);
        }

        #[test]
        #[serial_test::serial]
        fn signature_only_reasoning_blocks_publish_a_pair_each() {
            let (events, _) = feed(&interleaved_events(None));
            assert_eq!(events, [detached_pair(), detached_pair()].concat());
        }
    }

    #[test]
    fn spec_writes_output_config_with_a_string_schema() {
        let schema = structured_output_data().structured_output.unwrap().schema;
        let body = build_chat_completions_body(
            structured_output_data(),
            &Model::new("bedrock", "anthropic.claude-sonnet-4"),
            false,
        )
        .unwrap();

        let text_format = &body["outputConfig"]["textFormat"];
        assert_eq!(text_format["type"], "json_schema");
        assert_eq!(text_format["structure"]["jsonSchema"]["name"], "answer");
        let schema_string = text_format["structure"]["jsonSchema"]["schema"]
            .as_str()
            .expect("schema must be a string");
        assert_eq!(
            serde_json::from_str::<Value>(schema_string).unwrap(),
            convert_schema(&schema, SchemaDialect::Anthropic)
        );
    }

    #[test]
    fn spec_leaves_effort_in_additional_model_request_fields() {
        let mut data = structured_output_data();
        data.reasoning_effort = Some("high".into());

        let body =
            build_chat_completions_body(data, &Model::new("bedrock", "anthropic.claude-sonnet-4"), false)
                .unwrap();

        assert_eq!(
            body["additionalModelRequestFields"],
            json!({ "output_config": { "effort": "high" } })
        );
    }

    #[test]
    fn without_spec_body_is_unchanged() {
        let mut data = structured_output_data();
        data.structured_output = None;

        let body = build_chat_completions_body(data, &Model::new("bedrock", "test"), false).unwrap();

        assert_eq!(
            body.to_string(),
            r#"{"inferenceConfig":{},"messages":[{"role":"user","content":[{"text":"hello"}]}]}"#
        );
    }

    fn user_message_result(id: &str, message: &str) -> ToolResult {
        let mut result = sequence_tool_result(id, None);
        result.user_messages = vec![message.into()];
        result
    }

    fn block_kinds(message: &Value) -> Vec<&str> {
        message["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| {
                block
                    .as_object()
                    .unwrap()
                    .keys()
                    .next()
                    .unwrap()
                    .as_str()
            })
            .collect()
    }

    #[test]
    fn anthropic_model_gets_user_turn_text_before_the_cache_point() {
        let last = user_message_result("tool_B", "hi");
        let expected = last.user_turn_text().unwrap();
        let body = build_body_for(
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            vec![sequence_tool_result("tool_A", None), last],
            "",
            false,
            vec![],
            true,
        );

        let user = &body["messages"][2];
        assert_eq!(
            block_kinds(user),
            ["toolResult", "toolResult", "text", "cachePoint"],
            "body: {body}"
        );
        assert_eq!(user["content"][2]["text"], expected);
    }

    #[test]
    fn non_anthropic_or_flagged_model_gets_no_user_turn_text() {
        for model in [
            Model::new("bedrock", "amazon.nova-pro-v1:0"),
            Model::refusing_user_after_tool("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
        ] {
            let body = build_body_for(
                &model,
                vec![user_message_result("tool_A", "hi")],
                "",
                false,
                vec![],
                false,
            );

            assert_eq!(block_kinds(&body["messages"][2]), ["toolResult"], "body: {body}");
        }
    }

    #[test]
    fn sequence_puts_user_turn_text_in_its_own_round_only() {
        let body = build_body_for(
            &Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0"),
            vec![
                user_message_result("tool_A", "hi"),
                sequence_tool_result("tool_B", None),
                sequence_tool_result("tool_C", None),
            ],
            "",
            true,
            vec![2],
            false,
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5, "body: {body}");
        assert_eq!(block_kinds(&messages[2]), ["toolResult", "toolResult", "text"]);
        assert_eq!(block_kinds(&messages[4]), ["toolResult"]);
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use aws_smithy_eventstream::frame::write_message_to;
    use aws_smithy_types::event_stream::{Header, HeaderValue, Message};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn empty_reply(stop_reason: &str) -> Value {
        json!({
            "output": {"message": {"role": "assistant", "content": []}},
            "stopReason": stop_reason,
            "usage": {"inputTokens": 10, "outputTokens": 0, "totalTokens": 10}
        })
    }

    #[test]
    fn content_filtered_with_no_content_is_a_refusal_without_category() {
        for stop_reason in ["content_filtered", "refusal"] {
            let err = extract_chat_completions(&empty_reply(stop_reason)).unwrap_err();

            let refusal = err.downcast_ref::<ProviderRefusal>().unwrap();
            assert_eq!(refusal.category, None);
            assert_eq!(
                format!("{err:#}"),
                "the model declined to answer (provider refusal: no category given)"
            );
        }
    }

    #[test]
    fn guardrail_intervened_is_not_a_refusal() {
        let err = extract_chat_completions(&empty_reply("guardrail_intervened")).unwrap_err();

        assert!(err.downcast_ref::<ProviderRefusal>().is_none());
    }

    #[test]
    fn only_model_side_stop_reasons_count_as_refusals() {
        assert!(is_refusal_stop(&json!("content_filtered")));
        assert!(is_refusal_stop(&json!("refusal")));
        assert!(!is_refusal_stop(&json!("guardrail_intervened")));
        assert!(!is_refusal_stop(&json!("end_turn")));
        assert!(!is_refusal_stop(&Value::Null));
    }

    fn event(kind: &'static str, data: Value) -> Vec<u8> {
        let message = Message::new(data.to_string().into_bytes())
            .add_header(Header::new(
                ":message-type",
                HeaderValue::String("event".into()),
            ))
            .add_header(Header::new(":event-type", HeaderValue::String(kind.into())));
        let mut frame = Vec::new();
        write_message_to(&message, &mut frame).unwrap();
        frame
    }

    /// Serves one canned event stream to the first request, then closes.
    async fn serve_events(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(&body).await.unwrap();
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn a_streamed_refusal_is_returned_after_the_usage_that_follows_it() {
        let body = [
            event("messageStop", json!({"stopReason": "content_filtered"})),
            event(
                "metadata",
                json!({"usage": {"inputTokens": 10, "outputTokens": 3, "totalTokens": 13}}),
            ),
        ]
        .concat();
        let url = serve_events(body).await;
        let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = SseHandler::new(sender, crate::utils::create_abort_signal());
        handler.set_silent(true);
        let builder = ReqwestClient::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url);

        let err = chat_completions_streaming(builder, &mut handler)
            .await
            .unwrap_err();

        assert!(err.downcast_ref::<ProviderRefusal>().is_some(), "{err:#}");
        let (_, _, _, usage) = handler.take();
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(3));
    }

    mod partial_and_broken_stream_tests {
        use super::*;
        use crate::config::{AppState, Input, RequestContext, WorkingMode};
        use futures_util::future::BoxFuture;
        use std::sync::Arc;

        /// Serves the frames under a `Content-Length` longer than them and then
        /// closes, so the client reads every frame and then a broken body.
        async fn serve_truncated(body: Vec<u8>) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() + 64
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            });
            format!("http://{addr}/")
        }

        async fn stream_from(url: String) -> (Result<()>, SseHandler) {
            let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handler = SseHandler::new(sender, crate::utils::create_abort_signal());
            handler.set_silent(true);
            let builder = ReqwestClient::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url);
            let res = chat_completions_streaming(builder, &mut handler).await;
            (res, handler)
        }

        fn text_then(stop: Option<&'static str>) -> Vec<u8> {
            let mut frames = event("contentBlockDelta", json!({"delta": {"text": "partial"}}));
            if let Some(stop_reason) = stop {
                frames.extend(event("messageStop", json!({"stopReason": stop_reason})));
            }
            frames
        }

        #[tokio::test]
        async fn a_refusal_after_streamed_text_keeps_the_text() {
            let url = serve_events(text_then(Some("content_filtered"))).await;

            let (res, handler) = stream_from(url).await;

            res.unwrap();
            let (text, _, _, _) = handler.take();
            assert_eq!(text, "partial");
        }

        fn stream_bedrock(
            request: RequestBuilder,
            handler: &mut SseHandler,
        ) -> BoxFuture<'_, Result<()>> {
            Box::pin(chat_completions_streaming(request, handler))
        }

        #[tokio::test]
        async fn a_refusal_after_streamed_text_is_recorded_on_the_run() {
            let request = ReqwestClient::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(serve_events(text_then(Some("content_filtered"))).await);
            let client = test_fakes::ProviderStreamClient::new(request, stream_bedrock);
            let mut ctx =
                RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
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

        #[tokio::test]
        async fn a_stream_that_breaks_after_a_refusal_returns_the_refusal() {
            let url = serve_truncated(event(
                "messageStop",
                json!({"stopReason": "content_filtered"}),
            ))
            .await;

            let (res, _) = stream_from(url).await;

            let err = res.unwrap_err();
            assert!(err.downcast_ref::<ProviderRefusal>().is_some(), "{err:#}");
        }

        #[tokio::test]
        async fn a_stream_that_breaks_after_text_and_a_refusal_keeps_the_text() {
            let url = serve_truncated(text_then(Some("content_filtered"))).await;

            let (res, handler) = stream_from(url).await;

            res.unwrap();
            let (text, _, _, _) = handler.take();
            assert_eq!(text, "partial");
        }

        #[tokio::test]
        async fn a_stream_that_breaks_without_a_refusal_is_a_transport_error() {
            let url = serve_truncated(text_then(None)).await;

            let (res, _) = stream_from(url).await;

            let err = res.unwrap_err();
            assert!(err.downcast_ref::<ProviderRefusal>().is_none(), "{err:#}");
        }
    }

    mod non_stream_refusal_tests {
        use super::*;

        fn text_reply(stop_reason: &str) -> Value {
            json!({
                "output": {"message": {"role": "assistant", "content": [{"text": "partial"}]}},
                "stopReason": stop_reason,
                "usage": {"inputTokens": 10, "outputTokens": 3, "totalTokens": 13}
            })
        }

        #[test]
        fn a_refusal_after_text_keeps_the_text_and_carries_the_refusal() {
            let output = extract_chat_completions(&text_reply("content_filtered")).unwrap();

            assert_eq!(output.text, "partial");
            assert!(output.refusal.is_some());
        }

        #[test]
        fn an_ordinary_stop_after_text_carries_no_refusal() {
            let output = extract_chat_completions(&text_reply("end_turn")).unwrap();

            assert!(output.refusal.is_none());
        }
    }
}
