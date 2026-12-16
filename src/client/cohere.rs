use super::openai::*;
use super::openai_compatible::*;
use super::*;

use anyhow::{Context, Result, bail};
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

const API_BASE: &str = "https://api.cohere.ai/v2";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CohereConfig {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelData>,
    #[serde(default)]
    pub extend_models: bool,
    pub patch: Option<RequestPatch>,
    pub extra: Option<ExtraConfig>,
}

impl CohereClient {
    config_get_fn!(api_key, get_api_key);
    config_get_fn!(api_base, get_api_base);

    create_client_config!([("api_key", "API Key", None, true)]);
}

impl_client_trait!(
    CohereClient,
    (
        prepare_chat_completions,
        chat_completions,
        chat_completions_streaming
    ),
    (prepare_embeddings, embeddings),
    (prepare_rerank, generic_rerank),
);

pub(super) fn prepare_chat_completions(
    self_: &CohereClient,
    data: ChatCompletionsData,
) -> Result<RequestData> {
    let api_key = self_.get_api_key()?;
    let api_base = self_
        .get_api_base()
        .unwrap_or_else(|_| API_BASE.to_string());

    let url = format!("{}/chat", api_base.trim_end_matches('/'));
    let mut body = openai_build_chat_completions_body(data, &self_.model);
    if let Some(obj) = body.as_object_mut()
        && let Some(top_p) = obj.remove("top_p")
    {
        obj.insert("p".to_string(), top_p);
    }
    if body["tool_choice"] == "none" {
        body["tool_choice"] = "NONE".into();
    }

    let mut request_data = RequestData::new(url, body);

    request_data.bearer_auth(api_key);

    Ok(request_data)
}

fn prepare_embeddings(self_: &CohereClient, data: &EmbeddingsData) -> Result<RequestData> {
    let api_key = self_.get_api_key()?;
    let api_base = self_
        .get_api_base()
        .unwrap_or_else(|_| API_BASE.to_string());

    let url = format!("{}/embed", api_base.trim_end_matches('/'));

    let input_type = match data.query {
        true => "search_query",
        false => "search_document",
    };

    let body = json!({
        "model": self_.model.real_name(),
        "texts": data.texts,
        "input_type": input_type,
        "embedding_types": ["float"],
    });

    let mut request_data = RequestData::new(url, body);

    request_data.bearer_auth(api_key);

    Ok(request_data)
}

fn prepare_rerank(self_: &CohereClient, data: &RerankData) -> Result<RequestData> {
    let api_key = self_.get_api_key()?;
    let api_base = self_
        .get_api_base()
        .unwrap_or_else(|_| API_BASE.to_string());

    let url = format!("{}/rerank", api_base.trim_end_matches('/'));
    let body = generic_build_rerank_body(data, &self_.model);

    let mut request_data = RequestData::new(url, body);

    request_data.bearer_auth(api_key);

    Ok(request_data)
}

async fn chat_completions(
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
    extract_chat_completions(&data)
}

async fn chat_completions_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
    _model: &Model,
) -> Result<()> {
    let mut function_name = String::new();
    let mut function_arguments = String::new();
    let mut function_id = String::new();
    let handle = |message: SseMessage| -> Result<bool> {
        if message.data == "[DONE]" {
            return Ok(true);
        }
        let data: Value = serde_json::from_str(&message.data)?;
        debug!("stream-data: {data}");
        if let Some(typ) = data["type"].as_str() {
            match typ {
                "content-delta" => {
                    let content = &data["delta"]["message"]["content"];
                    if let Some(thinking) = content["thinking"].as_str() {
                        handler.thinking_text(thinking);
                    } else if let Some(text) = content["text"].as_str() {
                        handler.thinking_stopped();
                        handler.text(text)?;
                    }
                }
                "tool-plan-delta" => {
                    if let Some(text) = data["delta"]["message"]["tool_plan"].as_str() {
                        handler.thinking_stopped();
                        handler.text(text)?;
                    }
                }
                "tool-call-start" => {
                    handler.thinking_stopped();
                    if let (Some(function), Some(id)) = (
                        data["delta"]["message"]["tool_calls"]["function"].as_object(),
                        data["delta"]["message"]["tool_calls"]["id"].as_str(),
                    ) {
                        if let Some(name) = function.get("name").and_then(|v| v.as_str()) {
                            function_name = name.to_string();
                        }
                        function_id = id.to_string();
                    }
                }
                "tool-call-delta" => {
                    if let Some(text) =
                        data["delta"]["message"]["tool_calls"]["function"]["arguments"].as_str()
                    {
                        function_arguments.push_str(text);
                    }
                }
                "tool-call-end" => {
                    if !function_name.is_empty() {
                        let arguments: Value = function_arguments.parse().with_context(|| {
                            format!("Tool call '{function_name}' has non-JSON arguments '{function_arguments}'")
                        })?;
                        handler.tool_call(ToolCall::new(
                            function_name.clone(),
                            arguments,
                            Some(function_id.clone()),
                        ))?;
                    }
                    function_name.clear();
                    function_arguments.clear();
                    function_id.clear();
                }
                "message-end" => {
                    if let Some(usage) = cohere_usage(&data["delta"]["usage"]) {
                        handler.usage(usage);
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    };

    sse_stream(builder, handle).await
}

async fn embeddings(builder: RequestBuilder, _model: &Model) -> Result<EmbeddingsResponse> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;
    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }
    parse_embeddings(data)
}

fn parse_embeddings(data: Value) -> Result<EmbeddingsResponse> {
    let usage = data["meta"]["billed_units"]["input_tokens"]
        .as_u64()
        .map(|input| TokenUsage {
            input_tokens: Some(input),
            ..Default::default()
        });
    let res_body: EmbeddingsResBody =
        serde_json::from_value(data).context("Invalid embeddings data")?;
    Ok(EmbeddingsResponse {
        vectors: res_body.embeddings.float,
        usage,
    })
}

#[derive(Deserialize)]
struct EmbeddingsResBody {
    embeddings: EmbeddingsResBodyEmbeddings,
}

#[derive(Deserialize)]
struct EmbeddingsResBodyEmbeddings {
    float: Vec<Vec<f32>>,
}

/// Cohere charges for `billed_units`; the raw `tokens` count is only the
/// fallback when billing is absent.
fn cohere_usage(usage: &Value) -> Option<TokenUsage> {
    let count = |field: &str| {
        usage["billed_units"][field]
            .as_u64()
            .or_else(|| usage["tokens"][field].as_u64())
    };
    let usage = TokenUsage {
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
        ..Default::default()
    };
    (!usage.is_empty()).then_some(usage)
}

fn extract_chat_completions(data: &Value) -> Result<ChatCompletionsOutput> {
    let mut text = String::new();
    let mut display_thinking = vec![];
    for block in data["message"]["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("thinking") => {
                if let Some(thinking) = block["thinking"].as_str() {
                    display_thinking.push(thinking.to_string());
                }
            }
            _ if text.is_empty() => {
                if let Some(block_text) = block["text"].as_str() {
                    text = block_text.to_string();
                }
            }
            _ => {}
        }
    }

    let mut tool_calls = vec![];
    if let Some(calls) = data["message"]["tool_calls"].as_array() {
        if text.is_empty()
            && let Some(tool_plain) = data["message"]["tool_plan"].as_str()
        {
            text = tool_plain.to_string();
        }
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
    }

    if text.is_empty() && tool_calls.is_empty() {
        bail!("Invalid response data: {data}");
    }
    let output = ChatCompletionsOutput {
        text,
        tool_calls,
        display_thinking,
        usage: cohere_usage(&data["usage"]),
        ..Default::default()
    };
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use std::sync::Arc;

    #[test]
    fn a_thinking_block_is_shown_apart_from_the_reply() {
        let data = json!({"message": {"content": [
            {"type": "thinking", "thinking": "pondering"},
            {"type": "text", "text": "answer"}
        ]}});

        let output = extract_chat_completions(&data).unwrap();

        assert_eq!(output.text, "answer");
        assert_eq!(output.display_thinking, ["pondering"]);
        assert!(output.thinking.is_empty());
    }

    #[test]
    fn chat_usage_prefers_billed_units_over_raw_tokens() {
        let data = json!({
            "message": {"content": [{"type": "text", "text": "answer"}]},
            "usage": {
                "billed_units": {"input_tokens": 5, "output_tokens": 3},
                "tokens": {"input_tokens": 70, "output_tokens": 4},
            },
        });

        let usage = extract_chat_completions(&data).unwrap().usage.unwrap();

        assert_eq!(usage.input_tokens, Some(5));
        assert_eq!(usage.output_tokens, Some(3));
    }

    #[test]
    fn chat_usage_falls_back_to_raw_tokens_and_is_none_when_absent() {
        let with_tokens = json!({
            "message": {"content": [{"type": "text", "text": "answer"}]},
            "usage": {"tokens": {"input_tokens": 70, "output_tokens": 4}},
        });
        let usage = extract_chat_completions(&with_tokens).unwrap().usage.unwrap();
        assert_eq!(usage.input_tokens, Some(70));
        assert_eq!(usage.output_tokens, Some(4));

        let without = json!({"message": {"content": [{"type": "text", "text": "answer"}]}});
        assert_eq!(extract_chat_completions(&without).unwrap().usage, None);
    }

    #[test]
    fn embeddings_parse_billed_input_tokens() {
        let resp = parse_embeddings(json!({
            "embeddings": {"float": [[0.25]]},
            "meta": {"billed_units": {"input_tokens": 11}},
        }))
        .unwrap();
        assert_eq!(resp.vectors, vec![vec![0.25]]);
        assert_eq!(resp.usage.unwrap().input_tokens, Some(11));

        let unreported = parse_embeddings(json!({"embeddings": {"float": [[0.25]]}})).unwrap();
        assert_eq!(unreported.usage, None);
    }

    #[tokio::test]
    async fn stream_message_end_reports_usage() {
        use crate::client::stream::test_support::new_handler;

        let body: String = [
            json!({"type": "content-delta", "delta": {"message": {"content": {"text": "answer"}}}}),
            json!({"type": "message-end", "delta": {"finish_reason": "COMPLETE", "usage": {
                "billed_units": {"input_tokens": 9, "output_tokens": 2},
                "tokens": {"input_tokens": 80, "output_tokens": 2},
            }}}),
        ]
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
        let url = test_server::serve_once("text/event-stream", body).await;
        let (mut handler, _rx) = new_handler();

        chat_completions_streaming(
            test_server::client().post(url),
            &mut handler,
            &Model::new("cohere-test", "command-test"),
        )
        .await
        .unwrap();

        let (text, _, _, usage) = handler.take();
        assert_eq!(text, "answer");
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(9));
        assert_eq!(usage.output_tokens, Some(2));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn streamed_thinking_is_shown_once_and_kept_out_of_the_text() {
        use crate::client::stream::test_support::{
            ThisThreadRecording, detached_pair_with_text, new_handler,
        };

        let body: String = [
            json!({"type": "content-delta", "delta": {"message": {"content": {"thinking": "pon"}}}}),
            json!({"type": "content-delta", "delta": {"message": {"content": {"thinking": "dering"}}}}),
            json!({"type": "content-delta", "delta": {"message": {"content": {"text": "answer"}}}}),
        ]
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
        let url = test_server::serve_once("text/event-stream", body).await;
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();

        chat_completions_streaming(
            test_server::client().post(url),
            &mut handler,
            &Model::new("cohere-test", "command-test"),
        )
        .await
        .unwrap();

        assert_eq!(recording.events(), detached_pair_with_text("pondering"));
        let (text, _, thinking, _) = handler.take();
        assert_eq!(text, "answer");
        assert!(thinking.is_empty());
    }

    #[test]
    fn native_structured_output_dialect_is_none() {
        let client = CohereClient {
            app_config: Arc::new(AppConfig::default()),
            config: CohereConfig::default(),
            model: Model::new("cohere-test", "command-test"),
        };

        assert_eq!(client.native_structured_output_dialect(), None);
    }

    #[test]
    fn chat_bodies_omit_stream_options() {
        let client = CohereClient {
            app_config: Arc::new(AppConfig::default()),
            config: CohereConfig {
                name: Some("cohere-test".into()),
                api_key: Some("co-key".into()),
                ..Default::default()
            },
            model: Model::new("cohere-test", "command-test"),
        };

        for stream in [true, false] {
            let request_data = prepare_chat_completions(&client, plain_data(stream)).unwrap();

            assert!(
                request_data.body.get("stream_options").is_none(),
                "body: {}",
                request_data.body
            );
        }
    }

    #[test]
    fn a_text_only_request_sends_cohere_tool_choice_none() {
        let client = CohereClient {
            app_config: Arc::new(AppConfig::default()),
            config: CohereConfig {
                name: Some("cohere-test".into()),
                api_key: Some("co-key".into()),
                ..Default::default()
            },
            model: Model::new("cohere-test", "command-test"),
        };

        let body = prepare_chat_completions(&client, tools_data(true)).unwrap().body;
        assert_eq!(body["tool_choice"], "NONE", "body: {body}");
        assert!(body["tools"].is_array(), "body: {body}");

        let body = prepare_chat_completions(&client, tools_data(false)).unwrap().body;
        assert!(body.get("tool_choice").is_none(), "body: {body}");
    }
}
