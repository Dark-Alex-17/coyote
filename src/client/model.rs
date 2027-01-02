use super::{
    ApiPatch, MessageContentToolCalls, RequestPatch,
    catalog::{ALL_QUIRKS, apply_rules, quirks_for},
    client_provider, list_all_models, list_client_names,
    message::{Message, MessageContent, MessageContentPart},
    vertexai::ModelCategory,
};

use crate::config::AppConfig;
use crate::function::ToolResult;
use crate::utils::{IMAGE_TOKEN_ESTIMATE, estimate_token_length, strip_think_tag};

use super::oauth::OAuthConfig;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Display;
use std::str::FromStr;

const PER_MESSAGES_TOKENS: usize = 5;
const BASIS_TOKENS: usize = 2;

#[derive(Debug, Clone)]
pub struct Model {
    client_name: String,
    provider: String,
    data: ModelData,
}

impl Default for Model {
    fn default() -> Self {
        Model::new("", "")
    }
}

impl Model {
    pub fn new(client_name: &str, name: &str) -> Self {
        Self {
            client_name: client_name.into(),
            provider: client_name.into(),
            data: ModelData::new(name),
        }
    }

    #[cfg(test)]
    pub fn from_config(client_name: &str, models: &[ModelData]) -> Vec<Self> {
        Self::from_provider_config(client_name, client_name, models)
    }

    pub fn from_provider_config(
        client_name: &str,
        provider: &str,
        models: &[ModelData],
    ) -> Vec<Self> {
        models
            .iter()
            .map(|v| Model {
                client_name: client_name.to_string(),
                provider: provider.to_string(),
                data: v.clone(),
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn refusing_user_after_tool(client_name: &str, name: &str) -> Self {
        let mut model = Self::new(client_name, name);
        model.data.no_user_after_tool = true;
        model
    }

    pub fn retrieve_model(
        config: &AppConfig,
        model_id: &str,
        model_type: ModelType,
    ) -> Result<Self> {
        let models = list_all_models(config);
        let (client_name, model_name) = match model_id.split_once(':') {
            Some((client_name, model_name)) => {
                if model_name.is_empty() {
                    (client_name, None)
                } else {
                    (client_name, Some(model_name))
                }
            }
            None => (model_id, None),
        };
        match model_name {
            Some(model_name) => {
                // Ids are not unique across types (e.g. a model that is both
                // an embedder and a reranker), so match on id AND type.
                if let Some(model) = models
                    .iter()
                    .find(|v| v.id() == model_id && v.model_type() == model_type)
                {
                    return Ok((*model).clone());
                }
                if models.iter().any(|v| v.id() == model_id) {
                    bail!("Model '{model_id}' is not a {model_type} model")
                }
                if list_client_names(config)
                    .into_iter()
                    .any(|v| *v == client_name)
                    && model_type.can_create_from_name()
                {
                    let mut new_model = Self::new(client_name, model_name);
                    if let Some(provider) = client_provider(config, client_name) {
                        new_model.provider = provider.to_string();
                    }
                    new_model.data.model_type = model_type.to_string();
                    if let Some(quirks) = quirks_for(&ALL_QUIRKS, client_name) {
                        apply_rules(quirks, &mut new_model.data);
                    }
                    return Ok(new_model);
                }
            }
            None => {
                if let Some(found) = models
                    .iter()
                    .find(|v| v.client_name == client_name && v.model_type() == model_type)
                {
                    return Ok((*found).clone());
                }
            }
        };
        bail!("Unknown {model_type} model '{model_id}'")
    }

    pub fn id(&self) -> String {
        if self.data.name.is_empty() {
            self.client_name.to_string()
        } else {
            format!("{}:{}", self.client_name, self.data.name)
        }
    }

    pub fn client_name(&self) -> &str {
        &self.client_name
    }

    /// The provider the catalog resolved this model's client to; unlike the
    /// client name, renaming the client does not change it.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn name(&self) -> &str {
        &self.data.name
    }

    pub fn real_name(&self) -> &str {
        self.data.real_name.as_deref().unwrap_or(&self.data.name)
    }

    pub fn model_type(&self) -> ModelType {
        if self.data.model_type.starts_with("embed") {
            ModelType::Embedding
        } else if self.data.model_type.starts_with("rerank") {
            ModelType::Reranker
        } else {
            ModelType::Chat
        }
    }

    pub fn description(&self) -> String {
        match self.model_type() {
            ModelType::Chat => {
                let ModelData {
                    max_input_tokens,
                    max_output_tokens,
                    input_price,
                    output_price,
                    ..
                } = &self.data;
                let max_input_tokens = stringify_option_value(max_input_tokens);
                let max_output_tokens = stringify_option_value(max_output_tokens);
                let input_price = stringify_option_value(input_price);
                let output_price = stringify_option_value(output_price);
                let mut capabilities = self.capability_glyphs();
                if !capabilities.is_empty() {
                    capabilities.push(' ');
                }
                format!(
                    "{max_input_tokens:>8} / {max_output_tokens:>8}  |  {input_price:>6} / {output_price:>6}  {capabilities:>6}"
                )
            }
            ModelType::Embedding => {
                let ModelData {
                    input_price,
                    max_tokens_per_chunk,
                    max_batch_size,
                    ..
                } = &self.data;
                let max_tokens = stringify_option_value(max_tokens_per_chunk);
                let max_batch = stringify_option_value(max_batch_size);
                let price = stringify_option_value(input_price);
                format!("max-tokens:{max_tokens};max-batch:{max_batch};price:{price}")
            }
            ModelType::Reranker => String::new(),
        }
    }

    /// What the model can take or do, space-separated: an eye for images,
    /// hammer and pick for tool calls, a brain for reasoning.
    pub fn capability_glyphs(&self) -> String {
        let ModelData {
            supports_vision,
            supports_function_calling,
            reasoning_levels,
            ..
        } = &self.data;
        let mut glyphs = vec![];
        if *supports_vision {
            glyphs.push('👁');
        }
        if *supports_function_calling {
            glyphs.push('⚒');
        }
        if !reasoning_levels.is_empty() {
            glyphs.push('🧠');
        }
        glyphs
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn patch(&self) -> Option<&Value> {
        self.data.patch.as_ref()
    }

    pub fn max_input_tokens(&self) -> Option<usize> {
        self.data.max_input_tokens
    }

    pub fn max_output_tokens(&self) -> Option<isize> {
        self.data.max_output_tokens
    }

    /// The prices a request with `prompt_tokens` prompt-side tokens is billed
    /// at: the highest tier whose threshold it exceeds moves the whole request
    /// to that tier, and a price the tier leaves `None` inherits the base price.
    pub fn prices_for(&self, prompt_tokens: u64) -> ModelPrices {
        let base = ModelPrices {
            input: self.data.input_price,
            output: self.data.output_price,
            cache_read: self.data.cache_read_price,
            cache_write: self.data.cache_write_price,
        };
        let Some(tier) = self
            .data
            .price_tiers
            .iter()
            .filter(|tier| prompt_tokens > tier.above_input_tokens)
            .max_by_key(|tier| tier.above_input_tokens)
        else {
            return base;
        };
        ModelPrices {
            input: tier.input_price.or(base.input),
            output: tier.output_price.or(base.output),
            cache_read: tier.cache_read_price.or(base.cache_read),
            cache_write: tier.cache_write_price.or(base.cache_write),
        }
    }

    pub fn supports_function_calling(&self) -> bool {
        self.data.supports_function_calling
    }

    pub fn supports_structured_output(&self) -> bool {
        self.data.supports_structured_output
    }

    pub fn supports_vision(&self) -> bool {
        self.data.supports_vision
    }

    pub fn no_stream(&self) -> bool {
        self.data.no_stream
    }

    pub fn no_system_message(&self) -> bool {
        self.data.no_system_message
    }

    /// Whether the API accepts a user message (or text block) right after tool results.
    /// The rule covers any user content there, images included: a refusing
    /// model gets the mid-turn text only as the copy in the tool output, and
    /// on the chat-completions and Gemini paths, which carry images in that
    /// trailing user message, it loses the images attached to tool results
    /// and gets a note in their place. Only hosts that proxy Mistral's API
    /// refuse (the mistral provider, OpenRouter's `mistralai/` names, the models
    /// Vertex AI routes to Mistral, `mistral.` models on Bedrock, region-prefixed
    /// inference profiles included), plus models flagged `no_user_after_tool`;
    /// Mistral weights behind any other host, `mistralai/` names included, are
    /// accepted. The match is on the provider, so a renamed client keeps it.
    pub fn accepts_user_after_tool(&self) -> bool {
        if self.data.no_user_after_tool {
            return false;
        }
        let real_name = self.real_name();
        let name = real_name.to_ascii_lowercase();
        // The Mistral API rejects a user turn after a tool turn whatever model
        // it serves, so every model on the mistral provider refuses.
        match self.provider() {
            "mistral" => false,
            "openrouter" => !name.starts_with("mistralai/"),
            "vertexai" => ModelCategory::from_str(real_name).ok() != Some(ModelCategory::Mistral),
            "bedrock" => !name.contains("mistral."),
            _ => true,
        }
    }

    /// Whether a message typed mid-turn is answered by a request that forbids
    /// tool calls for one response (tool_choice none) while tools stay
    /// declared. Only Claude through Anthropic's Messages API (the claude
    /// provider and Vertex AI's Claude models), which often answers such a
    /// message only in hidden thinking.
    pub fn forces_mid_turn_reply(&self) -> bool {
        match self.provider() {
            "claude" => true,
            "vertexai" => {
                ModelCategory::from_str(self.real_name()).ok() == Some(ModelCategory::Claude)
            }
            _ => false,
        }
    }

    /// Whether a message typed mid-turn that the model left unanswered is
    /// repeated to it on the next rounds. Only Claude on Bedrock, which shares
    /// the hidden-thinking habit but whose Converse API cannot forbid tool
    /// calls for one response.
    pub fn reminds_unanswered_mid_turn_messages(&self) -> bool {
        self.provider() == "bedrock" && super::bedrock::is_anthropic_model(self)
    }

    pub fn system_prompt_prefix(&self) -> Option<&str> {
        self.data.system_prompt_prefix.as_deref()
    }

    pub fn max_tokens_per_chunk(&self) -> Option<usize> {
        self.data.max_tokens_per_chunk
    }

    pub fn default_chunk_size(&self) -> usize {
        self.data.default_chunk_size.unwrap_or(1000)
    }

    pub fn max_batch_size(&self) -> Option<usize> {
        self.data.max_batch_size
    }

    pub fn max_tokens_param(&self) -> Option<isize> {
        if self.data.require_max_tokens {
            self.data.max_output_tokens
        } else {
            None
        }
    }

    pub fn set_max_tokens(
        &mut self,
        max_output_tokens: Option<isize>,
        require_max_tokens: bool,
    ) -> &mut Self {
        match max_output_tokens {
            None | Some(0) => self.data.max_output_tokens = None,
            _ => self.data.max_output_tokens = max_output_tokens,
        }
        self.data.require_max_tokens = require_max_tokens;
        self
    }

    pub fn messages_tokens(&self, messages: &[Message]) -> usize {
        let messages_len = messages.len();
        messages
            .iter()
            .enumerate()
            .map(|(i, v)| match &v.content {
                MessageContent::Text(text) => {
                    if v.role.is_assistant() && i != messages_len - 1 {
                        estimate_token_length(&strip_think_tag(text))
                    } else {
                        estimate_token_length(text)
                    }
                }
                MessageContent::Array(list) => list
                    .iter()
                    .map(|v| match v {
                        MessageContentPart::Text { text } => estimate_token_length(text),
                        MessageContentPart::ImageUrl { .. } => IMAGE_TOKEN_ESTIMATE,
                    })
                    .sum(),
                MessageContent::ToolCalls(tool_calls) => self.tool_calls_tokens(tool_calls),
            })
            .sum()
    }

    pub fn tool_calls_tokens(&self, tool_calls: &MessageContentToolCalls) -> usize {
        let MessageContentToolCalls {
            tool_results, text, ..
        } = tool_calls;
        estimate_token_length(text) + tool_results.iter().map(tool_result_tokens).sum::<usize>()
    }

    pub fn total_tokens(&self, messages: &[Message]) -> usize {
        if messages.is_empty() {
            return 0;
        }
        let num_messages = messages.len();
        let message_tokens = self.messages_tokens(messages);
        if messages[num_messages - 1].role.is_user() {
            num_messages * PER_MESSAGES_TOKENS + message_tokens
        } else {
            (num_messages - 1) * PER_MESSAGES_TOKENS + message_tokens
        }
    }

    pub fn guard_max_input_tokens(&self, messages: &[Message]) -> Result<()> {
        let total_tokens = self.total_tokens(messages) + BASIS_TOKENS;
        if let Some(max_input_tokens) = self.data.max_input_tokens
            && total_tokens >= max_input_tokens
        {
            bail!("Exceed max_input_tokens limit")
        }
        Ok(())
    }

    pub fn reasoning_levels(&self) -> &[String] {
        &self.data.reasoning_levels
    }

    pub fn default_reasoning_effort(&self) -> Option<&str> {
        self.data.default_reasoning_effort.as_deref()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelData {
    pub name: String,
    #[serde(default = "default_model_type", rename = "type")]
    pub model_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_tiers: Vec<PriceTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<Value>,

    // chat-only properties
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<isize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_max_tokens: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_vision: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_function_calling: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_structured_output: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(
        alias = "default_reasoning_level",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) no_stream: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) no_system_message: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) no_user_after_tool: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) system_prompt_prefix: Option<String>,

    // embedding-only properties
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_chunk: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_chunk_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_batch_size: Option<usize>,
}

impl ModelData {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            model_type: default_model_type(),
            ..Default::default()
        }
    }
}

/// Long-context pricing: a request whose prompt-side tokens exceed
/// `above_input_tokens` is billed entirely at this tier's prices. A price left
/// `None` inherits the model's base price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceTier {
    pub above_input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_price: Option<f64>,
}

/// USD per 1M tokens for each bucket, as resolved by [`Model::prices_for`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModels {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthConfig>,
    pub models: Vec<ModelData>,
}

pub fn tool_result_tokens(result: &ToolResult) -> usize {
    // Attachments are sent as image blocks, not text, so each is charged a
    // flat image estimate instead of the length of its base64. The user's
    // mid-turn text rides in the output's notification copy and, for most
    // models, again in the user turn after the round, so it is charged once
    // more on top of the output.
    let without_attachments = ToolResult {
        call: result.call.clone(),
        output: result.output.clone(),
        text: result.text.clone(),
        thinking: result.thinking.clone(),
        attachments: vec![],
        user_messages: vec![],
        user_images: vec![],
        user_message_images: vec![],
        forced_reply: result.forced_reply.clone(),
        unanswered_user_messages: vec![],
    };
    let text_tokens = serde_json::to_string(&without_attachments)
        .map(|v| estimate_token_length(&v))
        .unwrap_or_default();
    let user_turn_tokens = result
        .user_turn_text()
        .map_or(0, |text| estimate_token_length(&text));
    text_tokens + user_turn_tokens + IMAGE_TOKEN_ESTIMATE * result.attachments.len()
}

/// Logs the trailing user message a serializer leaves out because `model`
/// refuses user content after tool results.
pub fn log_dropped_user_turn(model: &Model, tool_results: &[ToolResult]) {
    let images: usize = tool_results.iter().map(|r| r.attachments.len()).sum();
    let user_text = tool_results
        .iter()
        .any(|r| !r.user_messages.is_empty() || !r.unanswered_user_messages.is_empty());
    if images > 0 || user_text {
        debug!(
            "dropping trailing user message for '{}': {images} image(s), user text: {user_text}",
            model.id()
        );
    }
}

/// What a serializer appends to a tool result whose images it leaves out
/// along with the trailing user message, so the model knows they existed.
pub fn dropped_images_note(result: &ToolResult) -> Option<String> {
    let images = result.attachments.len();
    (images > 0).then(|| {
        format!("[{images} image(s) from this tool result could not be sent to this model.]")
    })
}

fn default_model_type() -> String {
    "chat".into()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelType {
    Chat,
    Embedding,
    Reranker,
}

impl Display for ModelType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelType::Chat => write!(f, "chat"),
            ModelType::Embedding => write!(f, "embedding"),
            ModelType::Reranker => write!(f, "reranker"),
        }
    }
}

impl ModelType {
    pub fn can_create_from_name(self) -> bool {
        match self {
            ModelType::Chat => true,
            ModelType::Embedding => false,
            ModelType::Reranker => true,
        }
    }

    pub fn api_name(self) -> &'static str {
        match self {
            ModelType::Chat => "chat_completions",
            ModelType::Embedding => "embeddings",
            ModelType::Reranker => "rerank",
        }
    }

    pub fn extract_patch(self, patch: &RequestPatch) -> Option<&ApiPatch> {
        match self {
            ModelType::Chat => patch.chat_completions.as_ref(),
            ModelType::Embedding => patch.embeddings.as_ref(),
            ModelType::Reranker => patch.rerank.as_ref(),
        }
    }
}

fn stringify_option_value<T>(value: &Option<T>) -> String
where
    T: Display,
{
    match value {
        Some(value) => value.to_string(),
        None => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ClientConfig;

    #[test]
    fn created_from_name_inherits_family_rules() {
        // The model registries are process-wide caches seeded by a ctor (see
        // the request_context tests) that registers a "claude" client; the
        // config below documents the shape a real lookup would use.
        let claude: ClientConfig = serde_yaml::from_str(
            "type: claude\nmodels:\n  - name: test-claude-embedder\n    type: embedding\n",
        )
        .unwrap();
        let config = AppConfig {
            clients: vec![claude],
            ..AppConfig::default()
        };
        let model = Model::retrieve_model(
            &config,
            "claude:claude-definitely-not-a-real-model",
            ModelType::Chat,
        )
        .unwrap();
        assert_eq!(model.name(), "claude-definitely-not-a-real-model");
        assert_eq!(model.model_type(), ModelType::Chat);
        assert!(model.data.require_max_tokens);
    }

    #[test]
    fn duplicate_id_across_types_resolves_by_requested_type() {
        // Mirrors jina:jina-colbert-v2, which is both an embedder and a
        // reranker under the same id.
        let claude: ClientConfig = serde_yaml::from_str(
            "type: claude\nmodels:\n  - name: test-dual-model\n    type: embedding\n  - name: test-dual-model\n    type: reranker\n",
        )
        .unwrap();
        let config = AppConfig {
            clients: vec![claude],
            ..AppConfig::default()
        };

        let embedder =
            Model::retrieve_model(&config, "claude:test-dual-model", ModelType::Embedding).unwrap();
        assert_eq!(embedder.model_type(), ModelType::Embedding);

        let reranker =
            Model::retrieve_model(&config, "claude:test-dual-model", ModelType::Reranker).unwrap();
        assert_eq!(reranker.model_type(), ModelType::Reranker);

        // An id that exists only under other types still teaches instead of
        // silently creating a chat model from the name.
        let err = Model::retrieve_model(&config, "claude:test-dual-model", ModelType::Chat)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a chat model"), "got: {err}");
    }

    #[test]
    fn description_shows_brain_glyph() {
        let mut model = Model::new("claude", "some-model");
        model.data.reasoning_levels = vec!["low".to_string(), "high".to_string()];
        assert!(model.description().contains('🧠'));

        model.data.reasoning_levels.clear();
        assert!(!model.description().contains('🧠'));
    }

    #[test]
    fn chat_description_lists_limits_prices_and_capabilities() {
        let mut model = Model::new("gemini", "gemini-2.5-flash");
        model.data.max_input_tokens = Some(1_048_576);
        model.data.max_output_tokens = Some(65_536);
        model.data.input_price = Some(0.3);
        model.data.output_price = Some(2.5);
        model.data.supports_vision = true;
        model.data.supports_function_calling = true;
        model.data.reasoning_levels = vec!["low".to_string(), "high".to_string()];
        assert_eq!(
            model.description(),
            " 1048576 /    65536  |     0.3 /    2.5  👁 ⚒ 🧠 "
        );

        let bare = Model::new("gemini", "gemini-unknown");
        assert_eq!(
            bare.description(),
            "       - /        -  |       - /      -        "
        );
    }

    #[test]
    fn model_data_accepts_default_reasoning_level_alias() {
        let yaml = r#"
name: gpt-5.6-luna
default_reasoning_level: none
reasoning_levels: [none, low, medium, high]
"#;

        let data: ModelData = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(data.default_reasoning_effort.as_deref(), Some("none"));
    }

    #[test]
    fn only_hosts_proxying_the_mistral_api_refuse_a_user_turn_after_tool_results() {
        for (client, name, accepts) in [
            ("mistral", "deepseek-v3", false),
            ("mistral", "mistral-large-latest", false),
            ("openrouter", "mistralai/devstral-small", false),
            ("openrouter", "MistralAI/Mistral-Large", false),
            ("openai-compatible", "MistralAI/Mistral-Large", true),
            (
                "deepinfra",
                "mistralai/Mistral-Small-3.2-24B-Instruct-2506",
                true,
            ),
            ("vertexai", "mistral-large", false),
            ("vertexai", "codestral-2501", false),
            ("vertexai", "gemini-2.5-pro", true),
            ("bedrock", "mistral.mistral-large-2407-v1:0", false),
            ("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0", true),
            ("bedrock", "us.mistral.pixtral-large-2502-v1:0", false),
            (
                "bedrock",
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                true,
            ),
            ("openai-compatible", "pixtral-12b", true),
            ("openai", "mistral-large-latest", true),
            ("ollama", "devstral", true),
            ("deepseek", "deepseek-v3", true),
            ("openai", "gpt-4o", true),
        ] {
            assert_eq!(
                Model::new(client, name).accepts_user_after_tool(),
                accepts,
                "{client}:{name}"
            );
        }

        assert!(!Model::refusing_user_after_tool("openai", "gpt-4o").accepts_user_after_tool());
    }

    fn listed_model(yaml: &str) -> Model {
        let models = match serde_yaml::from_str::<ClientConfig>(yaml).unwrap() {
            ClientConfig::VertexAIConfig(c) => crate::client::VertexAIClient::list_models(&c),
            ClientConfig::BedrockConfig(c) => crate::client::BedrockClient::list_models(&c),
            ClientConfig::OpenAICompatibleConfig(c) => {
                crate::client::OpenAICompatibleClient::list_models(&c)
            }
            other => panic!("unexpected client config: {other:?}"),
        };
        models.into_iter().next().unwrap()
    }

    #[test]
    fn a_renamed_client_keeps_its_providers_user_after_tool_rule() {
        for (yaml, provider, accepts) in [
            (
                "type: vertexai\nname: vertex-eu\nmodels:\n  - name: mistral-large\n",
                "vertexai",
                false,
            ),
            (
                "type: openai-compatible\nname: mistral-eu\nmodels:\n  - name: deepseek-v3\n",
                "mistral",
                false,
            ),
            (
                "type: bedrock\nname: bedrock-us\nmodels:\n  - name: mistral.mistral-large-2407-v1:0\n",
                "bedrock",
                false,
            ),
            (
                "type: openai-compatible\nname: my-host\nmodels:\n  - name: pixtral-12b\n",
                "my-host",
                true,
            ),
        ] {
            let model = listed_model(yaml);
            assert_eq!(model.provider(), provider, "{yaml}");
            assert_eq!(model.accepts_user_after_tool(), accepts, "{yaml}");
        }
    }

    #[test]
    fn client_provider_resolves_a_configured_client_by_name() {
        let clients: Vec<ClientConfig> = serde_yaml::from_str(
            "- type: vertexai\n  name: vertex-eu\n- type: openai-compatible\n  name: mistral-eu\n",
        )
        .unwrap();
        let config = AppConfig {
            clients,
            ..AppConfig::default()
        };
        assert_eq!(client_provider(&config, "vertex-eu"), Some("vertexai"));
        assert_eq!(client_provider(&config, "mistral-eu"), Some("mistral"));
        assert_eq!(client_provider(&config, "unknown"), None);
    }

    #[test]
    fn dropped_images_note_counts_the_results_images() {
        use crate::function::{ImageAttachment, ToolCall};
        use serde_json::json;

        let result = ToolResult::new(
            ToolCall::new("t".into(), json!({}), Some("id-1".into())),
            json!("done"),
        );
        assert_eq!(dropped_images_note(&result), None);

        let image = || ImageAttachment {
            source: "/tmp/a.png".into(),
            mime_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let with_images = result.with_attachments(vec![image(), image()]);
        assert_eq!(
            dropped_images_note(&with_images).as_deref(),
            Some("[2 image(s) from this tool result could not be sent to this model.]")
        );
    }

    #[test]
    fn model_data_reads_no_user_after_tool() {
        let data: ModelData = serde_yaml::from_str("name: x\nno_user_after_tool: true\n").unwrap();
        assert!(data.no_user_after_tool);
    }

    #[test]
    fn mid_turn_reply_is_forced_only_for_claude_through_anthropics_api() {
        assert!(Model::new("claude", "claude-sonnet-4-5").forces_mid_turn_reply());
        assert!(Model::new("vertexai", "claude-sonnet-4-5@20250929").forces_mid_turn_reply());
        assert!(!Model::new("vertexai", "gemini-2.5-pro").forces_mid_turn_reply());
        assert!(!Model::new("vertexai", "mistral-large").forces_mid_turn_reply());
        assert!(!Model::new("openai", "gpt-4o").forces_mid_turn_reply());
        assert!(!Model::new("openai-compatible", "claude-sonnet-4-5").forces_mid_turn_reply());
        assert!(!Model::new("gemini", "gemini-2.5-pro").forces_mid_turn_reply());
        assert!(!Model::new("cohere", "command-r").forces_mid_turn_reply());
        assert!(
            !Model::new("bedrock", "anthropic.claude-sonnet-4-5-20250929-v1:0")
                .forces_mid_turn_reply()
        );
    }

    #[test]
    fn unanswered_mid_turn_messages_are_repeated_only_to_claude_on_bedrock() {
        for name in [
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
        ] {
            assert!(Model::new("bedrock", name).reminds_unanswered_mid_turn_messages());
        }
        assert!(
            !Model::new("bedrock", "mistral.mistral-large-2402-v1:0")
                .reminds_unanswered_mid_turn_messages()
        );
        assert!(!Model::new("claude", "claude-sonnet-4-5").reminds_unanswered_mid_turn_messages());
        assert!(!Model::new("openai", "gpt-4o").reminds_unanswered_mid_turn_messages());
    }

    #[test]
    fn shipped_catalog_carries_no_credentials_and_only_intended_oauth_defaults() {
        assert!(
            !super::super::common::MODELS_YAML.contains("api_key"),
            "the shipped models.yaml must never carry an api key: the model catalog is credential-free by policy"
        );

        let bundled: Vec<ProviderModels> =
            serde_yaml::from_str(super::super::common::MODELS_YAML).unwrap();
        let with_oauth: Vec<&str> = bundled
            .iter()
            .filter(|p| p.oauth.is_some())
            .map(|p| p.provider.as_str())
            .collect();
        assert_eq!(
            with_oauth,
            ["xai"],
            "oauth blocks in the shipped models.yaml are limited to providers with no built-in stock oauth path (currently only xai's bundled defaults); adding one for claude/openai/gemini would silently swap stock oauth users onto a non-stock provider"
        );
    }

    #[test]
    fn config_models_replace_catalog_by_default() {
        let ClientConfig::ClaudeConfig(config) = serde_yaml::from_str::<ClientConfig>(
            "type: claude\nmodels:\n  - name: test-replace-model\n",
        )
        .unwrap() else {
            panic!("expected a claude config");
        };
        assert!(!config.extend_models);

        let models = crate::client::ClaudeClient::list_models(&config);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name(), "test-replace-model");
    }

    #[test]
    fn config_models_extend_catalog_when_flag_set() {
        let ClientConfig::ClaudeConfig(config) = serde_yaml::from_str::<ClientConfig>(
            "type: claude\nextend_models: true\nmodels:\n  - name: test-extra-model\n",
        )
        .unwrap() else {
            panic!("expected a claude config");
        };

        let catalog_len = crate::client::ALL_PROVIDER_MODELS
            .iter()
            .find(|v| v.provider == "claude")
            .map(|v| v.models.len())
            .unwrap();
        let models = crate::client::ClaudeClient::list_models(&config);
        assert_eq!(models.len(), catalog_len + 1);
        assert_eq!(models.last().unwrap().name(), "test-extra-model");
    }

    #[test]
    fn extend_models_with_empty_models_returns_catalog_exactly() {
        let ClientConfig::ClaudeConfig(config) =
            serde_yaml::from_str::<ClientConfig>("type: claude\nextend_models: true\n").unwrap()
        else {
            panic!("expected a claude config");
        };

        let catalog = crate::client::ALL_PROVIDER_MODELS
            .iter()
            .find(|v| v.provider == "claude")
            .unwrap();
        let models = crate::client::ClaudeClient::list_models(&config);
        assert_eq!(models.len(), catalog.models.len());
        for (model, catalog_model) in models.iter().zip(catalog.models.iter()) {
            assert_eq!(model.name(), catalog_model.name);
        }
    }

    #[test]
    fn extend_models_without_catalog_match_returns_config_models_only() {
        let ClientConfig::OpenAICompatibleConfig(config) = serde_yaml::from_str::<ClientConfig>(
            "type: openai-compatible\nname: no-such-provider-xyz\nextend_models: true\nmodels:\n  - name: test-only-model\n",
        )
        .unwrap() else {
            panic!("expected an openai-compatible config");
        };

        assert!(
            !crate::client::ALL_PROVIDER_MODELS
                .iter()
                .any(|v| "no-such-provider-xyz".starts_with(v.provider.as_str())),
            "test premise: the client name must not prefix-match any catalog provider"
        );
        let models = crate::client::OpenAICompatibleClient::list_models(&config);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name(), "test-only-model");
    }

    #[test]
    fn extend_models_extends_catalog_via_provider_name_prefix_match() {
        let ClientConfig::OpenAICompatibleConfig(config) = serde_yaml::from_str::<ClientConfig>(
            "type: openai-compatible\nname: openrouter-custom\nextend_models: true\nmodels:\n  - name: test-net-new-model\n",
        )
        .unwrap() else {
            panic!("expected an openai-compatible config");
        };

        let catalog_len = crate::client::ALL_PROVIDER_MODELS
            .iter()
            .find(|v| v.provider == "openrouter")
            .map(|v| v.models.len())
            .unwrap();
        let models = crate::client::OpenAICompatibleClient::list_models(&config);
        assert_eq!(models.len(), catalog_len + 1);
        assert_eq!(models.last().unwrap().name(), "test-net-new-model");
    }

    #[test]
    fn tool_calls_tokens_matches_messages_tokens_arm() {
        use crate::client::MessageRole;
        use crate::function::{ToolCall, ToolResult};
        use serde_json::json;

        let model = Model::new("openai", "test");
        let tool_calls = MessageContentToolCalls::new(
            (0..3)
                .map(|i| {
                    ToolResult::new(
                        ToolCall::new("t".into(), json!({"i": i}), Some(format!("id-{i}"))),
                        json!("x".repeat(300)),
                    )
                })
                .collect(),
            "narration".into(),
        );
        let message = Message::new(
            MessageRole::Tool,
            MessageContent::ToolCalls(tool_calls.clone()),
        );

        let tokens = model.tool_calls_tokens(&tool_calls);
        assert!(tokens > 200);
        assert_eq!(
            tokens,
            model.messages_tokens(std::slice::from_ref(&message))
        );
    }

    #[test]
    fn supports_vision_reflects_model_data() {
        let mut data = ModelData::new("vision");
        data.supports_vision = true;
        let models = Model::from_config("openai", &[data.clone()]);
        assert!(models[0].supports_vision());

        data.supports_vision = false;
        let models = Model::from_config("openai", &[data]);
        assert!(!models[0].supports_vision());
    }

    #[test]
    fn supports_structured_output_round_trips_through_yaml() {
        let mut data = ModelData::new("structured");
        let yaml = serde_yaml::to_string(&data).unwrap();
        assert!(!yaml.contains("supports_structured_output"));

        data.supports_structured_output = true;
        let yaml = serde_yaml::to_string(&data).unwrap();
        assert!(yaml.contains("supports_structured_output: true"));
        let parsed: ModelData = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed.supports_structured_output);

        let parsed: ModelData =
            serde_yaml::from_str("name: structured\nsupports_structured_output: true\n").unwrap();
        let models = Model::from_config("openai", &[parsed]);
        assert!(models[0].supports_structured_output());

        let parsed: ModelData = serde_yaml::from_str("name: plain\n").unwrap();
        let models = Model::from_config("openai", &[parsed]);
        assert!(!models[0].supports_structured_output());
    }

    #[test]
    fn messages_tokens_counts_each_image() {
        use crate::client::{ImageUrl, MessageRole};

        let model = Model::new("openai", "test");
        let text = "describe these two pictures";
        let image = || MessageContentPart::ImageUrl {
            image_url: ImageUrl {
                url: "data:image/png;base64,abc".into(),
            },
        };
        let message = Message::new(
            MessageRole::User,
            MessageContent::Array(vec![
                MessageContentPart::Text { text: text.into() },
                image(),
                image(),
            ]),
        );

        assert_eq!(
            model.messages_tokens(std::slice::from_ref(&message)),
            estimate_token_length(text) + 2 * IMAGE_TOKEN_ESTIMATE
        );
    }

    #[test]
    fn tool_result_tokens_charges_an_attachment_as_one_image() {
        use crate::function::{ImageAttachment, ToolCall};
        use serde_json::json;

        let result = ToolResult::new(
            ToolCall::new(
                "fs_read".into(),
                json!({"path": "a.png"}),
                Some("id-1".into()),
            ),
            json!("read a.png"),
        );
        let with_image = result.clone().with_attachments(vec![ImageAttachment {
            source: "/tmp/a.png".into(),
            mime_type: "image/png".into(),
            data: "A".repeat(1024 * 1024),
        }]);

        assert_eq!(
            tool_result_tokens(&with_image) - tool_result_tokens(&result),
            IMAGE_TOKEN_ESTIMATE
        );
    }

    #[test]
    fn tool_result_tokens_charges_the_user_turn_text() {
        use crate::function::ToolCall;
        use serde_json::json;

        let result = ToolResult::new(
            ToolCall::new("t".into(), json!({}), Some("id-1".into())),
            json!("done"),
        );
        let mut with_message = result.clone();
        with_message.user_messages = vec!["also check the tests".into()];

        assert_eq!(
            tool_result_tokens(&with_message) - tool_result_tokens(&result),
            estimate_token_length(&with_message.user_turn_text().unwrap())
        );
    }
}
