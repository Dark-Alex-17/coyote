use super::access_token::get_access_token;
use super::oauth;
use super::openai::*;
use super::structured_output::SchemaDialect;
use super::*;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client as ReqwestClient, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use oauth::OAuthConfig;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OpenAICompatibleConfig {
    pub name: Option<String>,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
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

impl OpenAICompatibleClient {
    config_get_fn!(api_base, get_api_base);
    config_get_fn!(api_key, get_api_key);

    create_client_config!([]);
}

#[async_trait::async_trait]
impl Client for OpenAICompatibleClient {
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
        let request_data = prepare_rerank(self, client, data).await?;
        let builder = self.request_builder(client, request_data);
        
        generic_rerank(builder, self.model()).await
    }
}

pub(super) async fn prepare_chat_completions(
    self_: &OpenAICompatibleClient,
    client: &ReqwestClient,
    data: ChatCompletionsData,
) -> Result<(RequestData, WireApi)> {
    let wire = resolve_wire_api(self_.config.wire_api, false, false)?;
    let api_base = get_api_base_ext(self_)?;
    let url = match wire {
        WireApi::Responses => format!("{api_base}/responses"),
        WireApi::Chat => format!("{api_base}/chat/completions"),
    };
    let body = match wire {
        WireApi::Responses => openai_build_responses_body(data, &self_.model),
        WireApi::Chat => openai_build_chat_completions_body(data, &self_.model),
    };
    let mut request_data = RequestData::new(url, body).wire(wire);

    apply_auth(self_, client, &mut request_data).await?;

    Ok((request_data, wire))
}

async fn prepare_embeddings(
    self_: &OpenAICompatibleClient,
    client: &ReqwestClient,
    data: &EmbeddingsData,
) -> Result<RequestData> {
    let api_base = get_api_base_ext(self_)?;
    let url = format!("{api_base}/embeddings");
    let body = openai_build_embeddings_body(data, &self_.model);
    let mut request_data = RequestData::new(url, body);
    
    apply_auth(self_, client, &mut request_data).await?;
    
    Ok(request_data)
}

async fn prepare_rerank(
    self_: &OpenAICompatibleClient,
    client: &ReqwestClient,
    data: &RerankData,
) -> Result<RequestData> {
    let api_base = get_api_base_ext(self_)?;
    let url = if self_.name().starts_with("ernie") {
        format!("{api_base}/rerankers")
    } else {
        format!("{api_base}/rerank")
    };
    let body = generic_build_rerank_body(data, &self_.model);
    let mut request_data = RequestData::new(url, body);
    
    apply_auth(self_, client, &mut request_data).await?;
    
    Ok(request_data)
}

async fn apply_auth(
    self_: &OpenAICompatibleClient,
    client: &ReqwestClient,
    request_data: &mut RequestData,
) -> Result<()> {
    if self_.config.auth.as_deref() == Some("oauth") {
        let client_name = self_.name();
        let app_config = self_.app_config();
        let cc = app_config
            .clients
            .iter()
            .find(|cc| {
                matches!(
                    cc,
                    ClientConfig::OpenAICompatibleConfig(c)
                    if c.name.as_deref().unwrap_or("openai-compatible") == client_name
                )
            })
            .ok_or_else(|| {
                anyhow!("Could not locate ClientConfig entry for '{}'", client_name)
            })?;
        let provider = oauth::get_oauth_provider_for_client(cc, &ALL_PROVIDER_MODELS)
            .ok_or_else(|| {
                anyhow!(
                    "OAuth configured for '{}' but no oauth block resolved (missing from both models.yaml and user config)",
                    client_name
                )
            })?;
        
        let ready = oauth::prepare_oauth_access_token(client, &*provider, client_name).await?;
        if !ready {
            bail!(
                "OAuth configured for '{}' but no tokens found. Run: 'coyote --authenticate {}' or '.authenticate' in the REPL",
                client_name,
                client_name
            );
        }
        
        let token = get_access_token(client_name)?;
        request_data.bearer_auth(token);
        
        for (key, value) in provider.extra_request_headers() {
            request_data.header(key, value);
        }
    } else if let Ok(api_key) = self_.get_api_key() {
        request_data.bearer_auth(api_key);
    }
    Ok(())
}

fn get_api_base_ext(self_: &OpenAICompatibleClient) -> Result<String> {
    let api_base = match self_.get_api_base() {
        Ok(v) => v,
        Err(err) => {
            match OPENAI_COMPATIBLE_PROVIDERS
                .into_iter()
                .find_map(|(name, api_base)| {
                    if name == self_.model.client_name() {
                        Some(api_base.to_string())
                    } else {
                        None
                    }
                }) {
                Some(v) => v,
                None => return Err(err),
            }
        }
    };
    Ok(api_base.trim_end_matches('/').to_string())
}

pub async fn generic_rerank(builder: RequestBuilder, _model: &Model) -> Result<RerankResponse> {
    let res = builder.send().await?;
    let status = res.status();
    let headers = res.headers().clone();
    let data: Value = res.json().await?;
    if !status.is_success() {
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
    }
    parse_generic_rerank(data)
}

fn parse_generic_rerank(mut data: Value) -> Result<RerankResponse> {
    let usage = data["usage"]["total_tokens"]
        .as_u64()
        .map(|input| TokenUsage {
            input_tokens: Some(input),
            ..Default::default()
        });
    if data.get("results").is_none()
        && data.get("data").is_some()
        && let Some(data_obj) = data.as_object_mut()
        && let Some(value) = data_obj.remove("data")
    {
        data_obj.insert("results".to_string(), value);
    }
    let res_body: GenericRerankResBody =
        serde_json::from_value(data).context("Invalid rerank data")?;
    Ok(RerankResponse {
        results: res_body.results,
        usage,
    })
}

#[derive(Deserialize)]
pub struct GenericRerankResBody {
    pub results: RerankOutput,
}

pub fn generic_build_rerank_body(data: &RerankData, model: &Model) -> Value {
    let RerankData {
        query,
        documents,
        top_n,
    } = data;

    let mut body = json!({
        "model": model.real_name(),
        "query": query,
        "documents": documents,
    });
    if model.client_name().starts_with("voyageai") {
        body["top_k"] = (*top_n).into()
    } else {
        body["top_n"] = (*top_n).into()
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::function::{ImageAttachment, ToolResult};
    use std::sync::Arc;

    fn compat_config(wire_api: Option<WireApi>) -> OpenAICompatibleConfig {
        OpenAICompatibleConfig {
            name: Some("compat-test".into()),
            api_base: Some("https://compat.example/v1".into()),
            api_key: Some("sk-test".into()),
            wire_api,
            ..Default::default()
        }
    }

    fn make_client(config: OpenAICompatibleConfig) -> OpenAICompatibleClient {
        OpenAICompatibleClient {
            app_config: Arc::new(AppConfig::default()),
            config,
            model: Model::new("compat-test", "gpt-test"),
        }
    }

    #[test]
    fn rerank_parse_reported_usage() {
        let voyage = parse_generic_rerank(json!({
            "data": [{ "index": 1 }, { "index": 0 }],
            "usage": { "total_tokens": 42 },
        }))
        .unwrap();
        let indexes: Vec<usize> = voyage.results.iter().map(|r| r.index).collect();
        assert_eq!(indexes, vec![1, 0]);
        assert_eq!(voyage.usage.unwrap().input_tokens, Some(42));

        let cohere = parse_generic_rerank(json!({
            "results": [{ "index": 0 }],
            "meta": { "billed_units": { "search_units": 1 } },
        }))
        .unwrap();
        assert_eq!(cohere.results.len(), 1);
        assert_eq!(cohere.usage, None);
    }

    #[test]
    fn native_structured_output_dialect_is_openai_strict() {
        let client = make_client(OpenAICompatibleConfig::default());

        assert_eq!(
            client.native_structured_output_dialect(),
            Some(SchemaDialect::OpenAiStrict)
        );
    }

    fn prepare(
        client: &OpenAICompatibleClient,
        stream: bool,
    ) -> Result<(RequestData, WireApi)> {
        prepare_messages(
            client,
            vec![Message::new(
                MessageRole::User,
                MessageContent::Text("hello".to_string()),
            )],
            stream,
        )
    }

    fn prepare_messages(
        client: &OpenAICompatibleClient,
        messages: Vec<Message>,
        stream: bool,
    ) -> Result<(RequestData, WireApi)> {
        let data = ChatCompletionsData {
            messages,
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            functions: None,
            stream,
            prompt_cache_ttl: None,
            structured_output: None,
            cache_leading_user_block: false,
            history_uses_default_ttl: false,
            forbid_tool_calls: false,
        };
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
    fn wire_api_deserializes_on_openai_compatible_config() {
        let config: OpenAICompatibleConfig = serde_yaml::from_str("wire_api: responses").unwrap();
        assert_eq!(config.wire_api, Some(WireApi::Responses));

        let config: OpenAICompatibleConfig = serde_yaml::from_str("wire_api: chat").unwrap();
        assert_eq!(config.wire_api, Some(WireApi::Chat));
    }

    #[test]
    fn forbid_tool_calls_leaves_both_wire_bodies_unchanged() {
        for wire in [WireApi::Chat, WireApi::Responses] {
            let client = make_client(compat_config(Some(wire)));
            let body = |forbid| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(prepare_chat_completions(
                        &client,
                        &ReqwestClient::new(),
                        tools_data(forbid),
                    ))
                    .unwrap()
                    .0
                    .body
            };

            let forced = body(true);
            assert_eq!(forced, body(false), "{wire:?}");
            assert!(forced.get("tool_choice").is_none(), "{forced}");
            assert!(forced["tools"].is_array(), "{forced}");
        }
    }

    #[test]
    fn bogus_wire_api_is_a_config_error() {
        let err = serde_yaml::from_str::<OpenAICompatibleConfig>("wire_api: bogus")
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("responses") && err.contains("chat"),
            "unexpected error: {err}"
        );
    }

    /// A compatible server may be a gateway that rejects unknown keys, so
    /// no request asks for a usage chunk; a model patch opts in.
    #[test]
    fn no_chat_request_asks_for_a_usage_chunk() {
        let client = make_client(compat_config(None));
        for stream in [true, false] {
            let (request, _) = prepare(&client, stream).unwrap();
            assert!(request.body.get("stream_options").is_none(), "{}", request.body);
        }
    }

    #[test]
    fn default_wire_is_chat() {
        let client = make_client(compat_config(None));

        let (request_data, wire) = prepare(&client, false).unwrap();

        assert_eq!(wire, WireApi::Chat);
        assert_eq!(
            request_data.url,
            "https://compat.example/v1/chat/completions"
        );
        assert!(
            request_data.body.get("messages").is_some(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn explicit_responses_wire_posts_a_responses_body_to_the_responses_endpoint() {
        let client = make_client(compat_config(Some(WireApi::Responses)));

        let (request_data, wire) = prepare(&client, false).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, "https://compat.example/v1/responses");
        assert_eq!(request_data.body["store"], json!(false));
        assert!(
            request_data.body.get("input").is_some() && request_data.body.get("messages").is_none(),
            "body: {}",
            request_data.body
        );
    }

    #[test]
    fn explicit_responses_wire_forks_the_streaming_path_too() {
        let client = make_client(compat_config(Some(WireApi::Responses)));

        let (request_data, wire) = prepare(&client, true).unwrap();

        assert_eq!(wire, WireApi::Responses);
        assert_eq!(request_data.url, "https://compat.example/v1/responses");
        assert_eq!(request_data.body["stream"], json!(true));
    }

    #[test]
    fn explicit_chat_wire_keeps_the_chat_endpoint() {
        let client = make_client(compat_config(Some(WireApi::Chat)));

        let (request_data, wire) = prepare(&client, false).unwrap();

        assert_eq!(wire, WireApi::Chat);
        assert_eq!(
            request_data.url,
            "https://compat.example/v1/chat/completions"
        );
    }

    #[test]
    fn chat_wire_sends_tool_images_in_a_user_message_after_the_tool_message() {
        let client = make_client(compat_config(Some(WireApi::Chat)));
        let result = ToolResult::new(
            ToolCall::new("fs_read".into(), json!({"path": "x"}), Some("call_A".into())),
            json!("ok"),
        )
        .with_attachments(vec![ImageAttachment {
            source: "/tmp/a.png".into(),
            mime_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }]);
        let messages = vec![
            Message::new(
                MessageRole::User,
                MessageContent::Text("hello".to_string()),
            ),
            Message::new(
                MessageRole::Assistant,
                MessageContent::ToolCalls(MessageContentToolCalls {
                    tool_results: vec![result],
                    text: String::new(),
                    sequence: false,
                    round_starts: vec![],
                }),
            ),
        ];

        let (request_data, _) = prepare_messages(&client, messages, false).unwrap();

        let messages = request_data.body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "user"]);
        assert_eq!(messages[3]["content"][1]["type"], "image_url");
        assert_eq!(
            messages[3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
    }

    #[test]
    fn chat_bodies_omit_stream_options() {
        let client = make_client(compat_config(Some(WireApi::Chat)));

        for stream in [true, false] {
            let (request_data, _) = prepare(&client, stream).unwrap();

            assert!(
                request_data.body.get("stream_options").is_none(),
                "body: {}",
                request_data.body
            );
        }
    }
}
