use super::Model;

use crate::{
    function::ToolResult,
    mesh::steering::handoff::is_stored_handoff,
    multiline_text,
    supervisor::notification::FORCED_REPLY_RESUME_TEXT,
    utils::{dimmed_text, image_marker},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Text(String::new()),
        }
    }
}

impl Message {
    pub fn new(role: MessageRole, content: MessageContent) -> Self {
        Self { role, content }
    }

    pub fn merge_system(&mut self, system: MessageContent) {
        match (&mut self.content, system) {
            (MessageContent::Text(text), MessageContent::Text(system_text)) => {
                self.content = MessageContent::Array(vec![
                    MessageContentPart::Text { text: system_text },
                    MessageContentPart::Text {
                        text: text.to_string(),
                    },
                ])
            }
            (MessageContent::Array(list), MessageContent::Text(system_text)) => {
                list.insert(0, MessageContentPart::Text { text: system_text })
            }
            (MessageContent::Text(text), MessageContent::Array(mut system_list)) => {
                system_list.push(MessageContentPart::Text {
                    text: text.to_string(),
                });
                self.content = MessageContent::Array(system_list);
            }
            (MessageContent::Array(list), MessageContent::Array(mut system_list)) => {
                system_list.append(list);
                self.content = MessageContent::Array(system_list);
            }
            _ => {}
        }
    }

    /// Drops Anthropic-protocol thinking blocks (`thinking` and
    /// `redacted_thinking`) from a tool-call message; other content is left
    /// as is.
    ///
    /// Those blocks are a signed proof the provider demands only for the
    /// tool-use turn in progress: the assistant messages since the last user
    /// text message, when the latest user message is a `tool_result`.
    /// Earlier turns may omit them. Once a message leaves the live window it
    /// can only ever be replayed as a completed, earlier turn, so the blocks
    /// are dead weight, and, being base64 signatures, by far the heaviest
    /// part of a long tool-loop session on disk.
    ///
    /// Responses-API `reasoning` items are kept: that protocol rejects a
    /// `function_call` replayed without the reasoning item it was paired
    /// with, however old the turn.
    pub fn drop_thinking_blocks(&mut self) {
        let MessageContent::ToolCalls(tool_calls) = &mut self.content else {
            return;
        };
        for result in &mut tool_calls.tool_results {
            result.thinking.retain(|block| {
                !matches!(
                    block,
                    ThinkingBlock::Thinking { .. } | ThinkingBlock::RedactedThinking { .. }
                )
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    Assistant,
    User,
    Tool,
}

#[allow(dead_code)]
impl MessageRole {
    pub fn is_system(&self) -> bool {
        matches!(self, MessageRole::System)
    }

    pub fn is_user(&self) -> bool {
        matches!(self, MessageRole::User)
    }

    pub fn is_assistant(&self) -> bool {
        matches!(self, MessageRole::Assistant)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Array(Vec<MessageContentPart>),
    // Note: This type is primarily for convenience and does not exist in OpenAI's API.
    ToolCalls(MessageContentToolCalls),
}

impl MessageContent {
    /// What the user put in a message: a stored steer handoff is shown neither in the
    /// transcript nor by `.info session`.
    pub fn render_input(
        &self,
        resolve_url_fn: impl Fn(&str) -> String,
        agent_info: &Option<(String, Vec<String>)>,
    ) -> String {
        match self {
            MessageContent::Text(text) => multiline_text(text),
            MessageContent::Array(list) => {
                let list: Vec<&MessageContentPart> = list
                    .iter()
                    .filter(|item| !item.is_steer_handoff())
                    .collect();
                if let [MessageContentPart::Text { text }] = list[..] {
                    return multiline_text(text);
                }
                // An image with text after it is shown by its marker where
                // it sits, as `render_image_slots` shows a slot. One after
                // all the text cannot be told from a `.file` attachment, so
                // it is only listed.
                let last_text = list
                    .iter()
                    .rposition(|item| matches!(item, MessageContentPart::Text { .. }));
                let (mut words, mut files) = (vec![], vec![]);
                for (index, item) in list.iter().enumerate() {
                    match item {
                        MessageContentPart::Text { text } => {
                            let text = text.trim();
                            if !text.is_empty() {
                                words.push(text.to_string());
                            }
                        }
                        MessageContentPart::ImageUrl { image_url } => {
                            files.push(resolve_url_fn(&image_url.url));
                            if last_text.is_some_and(|last| index < last) {
                                words.push(image_marker(files.len()));
                            }
                        }
                    }
                }
                let text = if words.is_empty() {
                    String::new()
                } else {
                    format!(" -- {}", multiline_text(&words.join(" ")))
                };
                format!(".file {}{}", files.join(" "), text)
            }
            MessageContent::ToolCalls(MessageContentToolCalls {
                tool_results, text, ..
            }) => {
                let mut lines = vec![];
                if !text.is_empty() {
                    lines.push(text.clone())
                }
                for tool_result in tool_results {
                    if let Some(round_text) = &tool_result.text {
                        lines.push(round_text.clone())
                    }
                    let mut parts = vec!["Call".to_string()];
                    if let Some((agent_name, functions)) = agent_info
                        && functions.contains(&tool_result.call.name)
                    {
                        parts.push(agent_name.clone())
                    }
                    parts.push(tool_result.call.name.clone());
                    parts.push(tool_result.call.arguments.to_string());
                    lines.push(dimmed_text(&parts.join(" ")));
                }
                lines.join("\n")
            }
        }
    }

    /// The text of a text-only message. A user message stored with a steer handoff
    /// counts as the text the user typed.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            MessageContent::Text(text) => Some(text),
            MessageContent::Array(list) => {
                let mut typed = list.iter().filter(|item| !item.is_steer_handoff());
                match (typed.next(), typed.next()) {
                    (Some(MessageContentPart::Text { text }), None) if list.len() > 1 => Some(text),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Wraps the content in a role `template` at its `placeholder`. Text
    /// before the placeholder leads the first part and text after it follows
    /// the last text part, so images stay where the user put them.
    pub fn merge_prompt(&mut self, template: &str, placeholder: &str) {
        match self {
            MessageContent::Text(text) => *text = template.replace(placeholder, text),
            MessageContent::Array(list) if list.is_empty() => list.push(MessageContentPart::Text {
                text: template.replace(placeholder, ""),
            }),
            MessageContent::Array(list) => {
                if let Some(text) = leading_text_before_images(list) {
                    *text = template.replace(placeholder, text);
                    return;
                }
                let (prefix, suffix) = template.split_once(placeholder).unwrap_or((template, ""));
                let suffix = suffix.replace(placeholder, "");
                let suffix = suffix.as_str();
                let last_text = list.iter_mut().rev().find_map(|item| match item {
                    MessageContentPart::Text { text } => Some(text),
                    MessageContentPart::ImageUrl { .. } => None,
                });
                match last_text {
                    Some(text) => text.push_str(suffix),
                    None if !suffix.is_empty() => list.push(MessageContentPart::Text {
                        text: suffix.to_string(),
                    }),
                    None => {}
                }
                match list.first_mut() {
                    Some(MessageContentPart::Text { text }) => text.insert_str(0, prefix),
                    _ if !prefix.is_empty() => list.insert(
                        0,
                        MessageContentPart::Text {
                            text: prefix.to_string(),
                        },
                    ),
                    _ => {}
                }
            }
            MessageContent::ToolCalls(_) => {}
        }
    }

    pub fn to_text(&self) -> String {
        match self {
            MessageContent::Text(text) => text.to_string(),
            MessageContent::Array(list) => {
                let mut parts = vec![];
                for item in list {
                    if let MessageContentPart::Text { text } = item {
                        parts.push(text.clone())
                    }
                }
                parts.join("\n\n")
            }
            MessageContent::ToolCalls(_) => String::new(),
        }
    }

    /// Every part on one line, each image as `IMAGE_PART_TEXT` in place, so
    /// a text-only reader still sees that an image was there and where.
    pub fn to_text_with_image_placeholders(&self) -> String {
        match self {
            MessageContent::Array(list) => list
                .iter()
                .map(|item| match item {
                    MessageContentPart::Text { text } => text.as_str(),
                    MessageContentPart::ImageUrl { .. } => IMAGE_PART_TEXT,
                })
                .collect::<Vec<_>>()
                .join(" "),
            content => content.to_text(),
        }
    }
}

pub const IMAGE_PART_TEXT: &str = "[image]";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

impl MessageContentPart {
    /// Whether this is the part a turn's steer handoff is stored in.
    pub(crate) fn is_steer_handoff(&self) -> bool {
        matches!(self, MessageContentPart::Text { text } if is_stored_handoff(text))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

/// An extended-thinking block returned by Anthropic-protocol models or an
/// OpenAI Responses reasoning item. Serialized to match each API's wire
/// format (`type: thinking` / `type: redacted_thinking` / `type: reasoning`)
/// so blocks can be replayed verbatim, signature intact, in subsequent
/// tool-loop rounds as the APIs require.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingBlock {
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    Reasoning {
        id: String,
        summary: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
}

impl ThinkingBlock {
    /// The reasoning a reader can see: a thinking block's text or a
    /// reasoning item's summary. `None` for redacted blocks and for blocks
    /// whose reasoning was omitted.
    pub fn readable_text(&self) -> Option<String> {
        let text = match self {
            ThinkingBlock::Thinking { thinking, .. } => thinking.clone(),
            ThinkingBlock::RedactedThinking { .. } => return None,
            ThinkingBlock::Reasoning { summary, .. } => summary
                .as_array()?
                .iter()
                .filter_map(|part| part["text"].as_str())
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        (!text.trim().is_empty()).then_some(text)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageContentToolCalls {
    pub tool_results: Vec<ToolResult>,
    pub text: String,
    pub sequence: bool,
    /// Indices into `tool_results` where a new tool-call round begins (the
    /// first round implicitly starts at index 0). Recorded by `merge()` on
    /// every merge, so serializers can emit one assistant/user pair per
    /// round even when the model produced no narration text for a round.
    /// Keeping each round in its own message pair makes the request history
    /// append-only across tool-loop iterations, which prefix-based prompt
    /// caches require to produce growing cache reads instead of rewriting
    /// the whole accumulated history on every request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub round_starts: Vec<usize>,
}

/// The text of a part list made of one text part followed only by images,
/// as a `.file` message with typed text is. `None` for any other layout.
fn leading_text_before_images(list: &mut [MessageContentPart]) -> Option<&mut String> {
    match list.split_first_mut()? {
        (MessageContentPart::Text { text }, rest)
            if rest
                .iter()
                .all(|item| matches!(item, MessageContentPart::ImageUrl { .. })) =>
        {
            Some(text)
        }
        _ => None,
    }
}

impl MessageContentToolCalls {
    pub fn new(tool_results: Vec<ToolResult>, text: String) -> Self {
        Self {
            tool_results,
            text,
            sequence: false,
            round_starts: vec![],
        }
    }

    pub fn merge(&mut self, mut tool_results: Vec<ToolResult>, text: String) {
        if !text.is_empty()
            && let Some(first) = tool_results.first_mut()
        {
            first.text = Some(text);
        }
        if !self.tool_results.is_empty() && !tool_results.is_empty() {
            self.round_starts.push(self.tool_results.len());
        }
        self.tool_results.extend(tool_results);
        self.sequence = true;
    }
}

pub fn patch_messages(messages: &mut Vec<Message>, model: &Model) {
    if messages.is_empty() {
        return;
    }
    if let Some(prefix) = model.system_prompt_prefix() {
        if messages[0].role.is_system() {
            messages[0].merge_system(MessageContent::Text(prefix.to_string()));
        } else {
            messages.insert(
                0,
                Message {
                    role: MessageRole::System,
                    content: MessageContent::Text(prefix.to_string()),
                },
            );
        }
    }
    if model.no_system_message() && messages[0].role.is_system() {
        let system_message = messages.remove(0);
        if let (Some(message), system) = (messages.get_mut(0), system_message.content) {
            message.merge_system(system);
        }
    }
}

/// Puts each forced reply (`ToolResult::forced_reply`) after its round as
/// an assistant text, followed by a transient user turn telling the model
/// to resume: the split ToolCalls keep their role; `round_starts` are
/// rebased; only the first piece keeps `text`. Request-only: never stored.
pub fn expand_forced_replies(messages: &mut Vec<Message>) {
    let has_reply = |tool_calls: &MessageContentToolCalls| {
        tool_calls
            .tool_results
            .iter()
            .any(|r| r.forced_reply.is_some())
    };
    if !messages.iter().any(|message| {
        matches!(&message.content, MessageContent::ToolCalls(tool_calls) if has_reply(tool_calls))
    }) {
        return;
    }
    let mut expanded = Vec::with_capacity(messages.len() + 3);
    for message in messages.drain(..) {
        let (role, tool_calls) = match message {
            Message {
                role,
                content: MessageContent::ToolCalls(tool_calls),
            } if has_reply(&tool_calls) => (role, tool_calls),
            other => {
                expanded.push(other);
                continue;
            }
        };
        let MessageContentToolCalls {
            tool_results,
            text,
            sequence,
            round_starts,
        } = tool_calls;
        let mut text = Some(text);
        let mut start = 0;
        let mut results = vec![];
        let mut piece = |results: Vec<ToolResult>, start: usize| {
            let end = start + results.len();
            let first = text.is_some();
            MessageContentToolCalls {
                tool_results: results,
                text: text.take().unwrap_or_default(),
                sequence: if first { sequence } else { true },
                round_starts: round_starts
                    .iter()
                    .filter(|&&round| start < round && round < end)
                    .map(|round| round - start)
                    .collect(),
            }
        };
        for (i, mut result) in tool_results.into_iter().enumerate() {
            let reply = result.forced_reply.take();
            results.push(result);
            if let Some(reply) = reply {
                let tool_calls = piece(std::mem::take(&mut results), start);
                expanded.push(Message::new(role, MessageContent::ToolCalls(tool_calls)));
                expanded.push(Message::new(
                    MessageRole::Assistant,
                    MessageContent::Text(reply),
                ));
                expanded.push(Message::new(
                    MessageRole::User,
                    MessageContent::Text(FORCED_REPLY_RESUME_TEXT.into()),
                ));
                start = i + 1;
            }
        }
        if !results.is_empty() {
            let tool_calls = piece(results, start);
            expanded.push(Message::new(role, MessageContent::ToolCalls(tool_calls)));
        }
    }
    *messages = expanded;
}

pub fn extract_system_message(messages: &mut Vec<Message>) -> Option<String> {
    if messages.is_empty() {
        return None;
    }

    if messages[0].role.is_system() {
        let system_message = messages.remove(0);
        return Some(system_message.content.to_text());
    }

    None
}

/// One user message alternating text and images, `QQ==` before `Qg==`, for
/// checking that request builders keep the part order.
#[cfg(test)]
pub(crate) fn interleaved_user_data() -> super::ChatCompletionsData {
    let image = |url: &str| MessageContentPart::ImageUrl {
        image_url: ImageUrl { url: url.into() },
    };
    let text = |text: &str| MessageContentPart::Text { text: text.into() };
    super::ChatCompletionsData {
        messages: vec![Message::new(
            MessageRole::User,
            MessageContent::Array(vec![
                text("before"),
                image("data:image/png;base64,QQ=="),
                text("after"),
                image("data:image/jpeg;base64,Qg=="),
            ]),
        )],
        ..plain_data(false)
    }
}

#[cfg(test)]
pub(crate) fn plain_data(stream: bool) -> super::ChatCompletionsData {
    super::ChatCompletionsData {
        messages: vec![Message::new(
            MessageRole::User,
            MessageContent::Text("hello".into()),
        )],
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
    }
}

/// A plain user turn with one tool declared, asking for a text-only response
/// when `forbid_tool_calls` is set.
#[cfg(test)]
pub(crate) fn tools_data(forbid_tool_calls: bool) -> super::ChatCompletionsData {
    super::ChatCompletionsData {
        functions: Some(vec![crate::function::FunctionDeclaration {
            name: "fs_ls".into(),
            description: "List a directory".into(),
            parameters: serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
            }))
            .unwrap(),
            agent: false,
        }]),
        forbid_tool_calls,
        ..plain_data(false)
    }
}

/// One plain user turn carrying a structured-output spec. The optional,
/// length-bounded `note` property is rewritten by OpenAI strict and Anthropic:
/// both move `minLength` into the description, and OpenAI strict also makes it
/// nullable and required. A builder that skips conversion differs from both.
#[cfg(test)]
pub(crate) fn structured_output_data() -> super::ChatCompletionsData {
    super::ChatCompletionsData {
        structured_output: Some(super::structured_output::StructuredOutputSpec {
            name: "answer".into(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "answer": { "type": "string" },
                    "note": { "type": "string", "minLength": 1 },
                },
                "required": ["answer"],
            }),
        }),
        ..plain_data(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn image(url: &str) -> MessageContentPart {
        MessageContentPart::ImageUrl {
            image_url: ImageUrl { url: url.into() },
        }
    }

    fn text(text: &str) -> MessageContentPart {
        MessageContentPart::Text { text: text.into() }
    }

    #[test]
    fn render_input_marks_images_that_text_follows() {
        let content = MessageContent::Array(vec![
            image("/a.png"),
            text("compare"),
            image("/b.png"),
            text("with"),
            image("/c.png"),
        ]);

        assert_eq!(
            content.render_input(|url| url.to_string(), &None),
            ".file /a.png /b.png /c.png -- [Image #1] compare [Image #2] with"
        );
    }

    #[test]
    fn render_input_keeps_trailing_images_unmarked() {
        let content = MessageContent::Array(vec![text("hi"), image("/a.png"), image("/b.png")]);

        assert_eq!(
            content.render_input(|url| url.to_string(), &None),
            ".file /a.png /b.png -- hi"
        );
    }

    #[test]
    fn old_session_thinking_blocks_still_deserialize() {
        let json = json!([
            { "type": "thinking", "thinking": "hmm", "signature": "sig123" },
            { "type": "redacted_thinking", "data": "b64data" },
        ]);

        let blocks: Vec<ThinkingBlock> = serde_json::from_value(json.clone()).unwrap();

        assert!(
            matches!(&blocks[0], ThinkingBlock::Thinking { thinking, signature } if thinking == "hmm" && signature == "sig123")
        );
        assert!(
            matches!(&blocks[1], ThinkingBlock::RedactedThinking { data } if data == "b64data")
        );
        assert_eq!(serde_json::to_value(&blocks).unwrap(), json);
    }

    #[test]
    fn reasoning_block_round_trips() {
        let json = json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{ "type": "summary_text", "text": "thinking about it" }],
            "encrypted_content": "enc123",
        });

        let block: ThinkingBlock = serde_json::from_value(json.clone()).unwrap();

        assert!(
            matches!(&block, ThinkingBlock::Reasoning { id, encrypted_content, .. } if id == "rs_1" && encrypted_content.as_deref() == Some("enc123"))
        );
        assert_eq!(serde_json::to_value(&block).unwrap(), json);
    }

    #[test]
    fn reasoning_block_without_encrypted_content_round_trips() {
        let json = json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
        });

        let block: ThinkingBlock = serde_json::from_value(json.clone()).unwrap();

        assert!(
            matches!(&block, ThinkingBlock::Reasoning { encrypted_content, .. } if encrypted_content.is_none())
        );
        assert_eq!(serde_json::to_value(&block).unwrap(), json);
    }

    #[test]
    fn thinking_blocks_round_trip_through_yaml() {
        let json = json!([
            { "type": "thinking", "thinking": "hmm", "signature": "sig123" },
            { "type": "redacted_thinking", "data": "b64data" },
            {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{ "type": "summary_text", "text": "thinking about it" }],
                "encrypted_content": "enc123",
            },
            {
                "type": "reasoning",
                "id": "rs_2",
                "summary": [],
            },
        ]);

        let blocks: Vec<ThinkingBlock> = serde_json::from_value(json.clone()).unwrap();

        let yaml = serde_yaml::to_string(&blocks).unwrap();
        assert!(!yaml.contains("encrypted_content: null"));

        let restored: Vec<ThinkingBlock> = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(serde_json::to_value(&restored).unwrap(), json);
    }

    /// Session files recorded before round tracking carry no `round_starts`
    /// key — they must deserialize to an empty default, and an empty
    /// `round_starts` must be skipped on serialize so new files keep the old
    /// shape until a merge actually records a round boundary.
    #[test]
    fn tool_calls_round_starts_defaults_and_skips_when_empty() {
        let json = json!({
            "tool_results": [],
            "text": "t",
            "sequence": true,
        });

        let parsed: MessageContentToolCalls = serde_json::from_value(json).unwrap();
        assert!(parsed.round_starts.is_empty());

        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(
            serialized.get("round_starts").is_none(),
            "serialized: {serialized}"
        );
    }

    #[test]
    fn tool_calls_round_starts_round_trip_through_yaml() {
        let mut tool_calls = MessageContentToolCalls::new(vec![], "t".to_string());
        tool_calls.round_starts = vec![1, 3];

        let yaml = serde_yaml::to_string(&tool_calls).unwrap();
        let restored: MessageContentToolCalls = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(restored.round_starts, vec![1, 3]);
    }

    /// Each `merge()` call is one tool-loop round: the boundary index must be
    /// recorded even when the model produced no narration text for the round.
    #[test]
    fn merge_records_round_start_per_call() {
        let tool_result = |id: &str| {
            crate::function::ToolResult::new(
                crate::function::ToolCall::new("t".into(), json!({}), Some(id.to_string())),
                json!("ok"),
            )
        };
        let mut tool_calls = MessageContentToolCalls::new(vec![tool_result("a")], String::new());

        tool_calls.merge(vec![tool_result("b"), tool_result("c")], String::new());
        tool_calls.merge(vec![tool_result("d")], String::new());

        assert!(tool_calls.sequence);
        assert_eq!(tool_calls.round_starts, vec![1, 3]);
    }

    fn result(id: &str, reply: Option<&str>) -> ToolResult {
        let mut result = ToolResult::new(
            crate::function::ToolCall::new("t".into(), json!({}), Some(id.to_string())),
            json!("ok"),
        );
        if reply.is_some() {
            result.user_messages = vec![format!("asked at {id}")];
        }
        result.forced_reply = reply.map(str::to_string);
        result
    }

    fn tool_message(
        role: MessageRole,
        results: Vec<ToolResult>,
        text: &str,
        round_starts: Vec<usize>,
    ) -> Message {
        let mut tool_calls = MessageContentToolCalls::new(results, text.to_string());
        tool_calls.sequence = !round_starts.is_empty();
        tool_calls.round_starts = round_starts;
        Message::new(role, MessageContent::ToolCalls(tool_calls))
    }

    /// Each message as (role, ids of its results or its text, round starts, text).
    fn shape(messages: &[Message]) -> Vec<(MessageRole, String, Vec<usize>, String)> {
        messages
            .iter()
            .map(|message| match &message.content {
                MessageContent::ToolCalls(tool_calls) => {
                    assert!(
                        tool_calls
                            .tool_results
                            .iter()
                            .all(|r| r.forced_reply.is_none()),
                        "a piece kept its forced reply"
                    );
                    let ids = tool_calls
                        .tool_results
                        .iter()
                        .map(|r| r.call.id.clone().unwrap())
                        .collect::<Vec<_>>()
                        .join(",");
                    (
                        message.role,
                        ids,
                        tool_calls.round_starts.clone(),
                        tool_calls.text.clone(),
                    )
                }
                MessageContent::Text(text) => (message.role, text.clone(), vec![], String::new()),
                MessageContent::Array(_) => unreachable!("no array content in these fixtures"),
            })
            .collect()
    }

    #[test]
    fn expand_forced_replies_leaves_messages_without_a_reply_untouched() {
        let mut messages = vec![
            Message::new(MessageRole::User, MessageContent::Text("go".into())),
            tool_message(
                MessageRole::Assistant,
                vec![result("a", None), result("b", None)],
                "narration",
                vec![1],
            ),
        ];
        let before = serde_json::to_value(&messages).unwrap();

        expand_forced_replies(&mut messages);

        assert_eq!(serde_json::to_value(&messages).unwrap(), before);
    }

    #[test]
    fn expand_forced_replies_keeps_other_messages_beside_a_reply() {
        let mut messages = vec![
            tool_message(MessageRole::Assistant, vec![], "empty round", vec![]),
            tool_message(MessageRole::Assistant, vec![result("a", None)], "", vec![]),
            tool_message(
                MessageRole::Assistant,
                vec![result("b", Some("the reply"))],
                "",
                vec![],
            ),
        ];

        expand_forced_replies(&mut messages);

        assert_eq!(
            shape(&messages),
            vec![
                (
                    MessageRole::Assistant,
                    String::new(),
                    vec![],
                    "empty round".into()
                ),
                (MessageRole::Assistant, "a".into(), vec![], String::new()),
                (MessageRole::Assistant, "b".into(), vec![], String::new()),
                (
                    MessageRole::Assistant,
                    "the reply".into(),
                    vec![],
                    String::new()
                ),
                (
                    MessageRole::User,
                    FORCED_REPLY_RESUME_TEXT.into(),
                    vec![],
                    String::new()
                ),
            ]
        );
    }

    #[test]
    fn expand_forced_replies_puts_a_last_result_reply_and_the_resume_prompt_after_the_round() {
        let mut messages = vec![tool_message(
            MessageRole::Assistant,
            vec![result("a", Some("the reply"))],
            "narration",
            vec![],
        )];

        expand_forced_replies(&mut messages);

        assert_eq!(
            shape(&messages),
            vec![
                (
                    MessageRole::Assistant,
                    "a".into(),
                    vec![],
                    "narration".into()
                ),
                (
                    MessageRole::Assistant,
                    "the reply".into(),
                    vec![],
                    String::new()
                ),
                (
                    MessageRole::User,
                    FORCED_REPLY_RESUME_TEXT.into(),
                    vec![],
                    String::new()
                ),
            ]
        );
    }

    #[test]
    fn expand_forced_replies_splits_mid_message_and_rebases_round_starts() {
        let mut messages = vec![tool_message(
            MessageRole::Tool,
            vec![
                result("a", None),
                result("b", None),
                result("c", Some("the reply")),
                result("d", None),
                result("e", None),
                result("f", None),
            ],
            "narration",
            vec![1, 3, 5],
        )];

        expand_forced_replies(&mut messages);

        assert_eq!(
            shape(&messages),
            vec![
                (
                    MessageRole::Tool,
                    "a,b,c".into(),
                    vec![1],
                    "narration".into()
                ),
                (
                    MessageRole::Assistant,
                    "the reply".into(),
                    vec![],
                    String::new()
                ),
                (
                    MessageRole::User,
                    FORCED_REPLY_RESUME_TEXT.into(),
                    vec![],
                    String::new()
                ),
                (MessageRole::Tool, "d,e,f".into(), vec![2], String::new()),
            ]
        );
        let MessageContent::ToolCalls(rest) = &messages[3].content else {
            unreachable!("the last piece holds tool calls");
        };
        assert!(rest.sequence);
    }

    #[test]
    fn expand_forced_replies_cuts_three_pieces_for_two_replies() {
        let mut messages = vec![tool_message(
            MessageRole::Assistant,
            vec![
                result("a", Some("first")),
                result("b", Some("second")),
                result("c", None),
            ],
            "",
            vec![1, 2],
        )];

        expand_forced_replies(&mut messages);

        let resume = || {
            (
                MessageRole::User,
                FORCED_REPLY_RESUME_TEXT.into(),
                vec![],
                String::new(),
            )
        };
        assert_eq!(
            shape(&messages),
            vec![
                (MessageRole::Assistant, "a".into(), vec![], String::new()),
                (
                    MessageRole::Assistant,
                    "first".into(),
                    vec![],
                    String::new()
                ),
                resume(),
                (MessageRole::Assistant, "b".into(), vec![], String::new()),
                (
                    MessageRole::Assistant,
                    "second".into(),
                    vec![],
                    String::new()
                ),
                resume(),
                (MessageRole::Assistant, "c".into(), vec![], String::new()),
            ]
        );
    }

    #[test]
    fn expand_forced_replies_is_deterministic() {
        let messages = vec![tool_message(
            MessageRole::Assistant,
            vec![
                result("a", None),
                result("b", Some("reply")),
                result("c", None),
            ],
            "narration",
            vec![1, 2],
        )];
        let expanded = || {
            let mut copy = messages.clone();
            expand_forced_replies(&mut copy);
            serde_json::to_string(&copy).unwrap()
        };

        assert_eq!(expanded(), expanded());
    }
}
