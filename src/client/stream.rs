use super::{
    ApiStatusError, ChatCompletionsOutput, ProviderRefusal, ThinkingBlock, TokenUsage, ToolCall,
    catch_error_with_headers, retry_after_from,
};
use crate::events::{Event, Origin, bus};
use crate::utils::{AbortSignal, estimate_token_length};

use anyhow::{Context, Result, anyhow, bail};
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::{Stream, StreamExt};
use reqwest::{RequestBuilder, header};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

pub struct SseHandler {
    sender: UnboundedSender<SseEvent>,
    abort_signal: AbortSignal,
    buffer: String,
    tool_calls: Vec<ToolCall>,
    thinking: Vec<ThinkingBlock>,
    usage: Option<TokenUsage>,
    last_tool_calls: Vec<ToolCall>,
    max_call_repeats: usize,
    call_repeat_chain_len: usize,
    silent: bool,
    call_loop_detection: bool,
    origin: Origin,
    thinking_open: bool,
    display_thinking: String,
    display_thinking_tokens: u64,
    refused_after_output: bool,
}

impl SseHandler {
    pub fn new(sender: UnboundedSender<SseEvent>, abort_signal: AbortSignal) -> Self {
        Self {
            sender,
            abort_signal,
            buffer: String::new(),
            tool_calls: Vec::new(),
            thinking: Vec::new(),
            usage: None,
            last_tool_calls: Vec::new(),
            max_call_repeats: 2,
            call_repeat_chain_len: 3,
            silent: false,
            call_loop_detection: true,
            origin: Origin::detached(),
            thinking_open: false,
            display_thinking: String::new(),
            display_thinking_tokens: 0,
            refused_after_output: false,
        }
    }

    pub fn set_silent(&mut self, silent: bool) {
        self.silent = silent;
    }

    /// Stamped on the thinking events so the UI can tell the root's
    /// reasoning from a child agent's.
    pub fn set_origin(&mut self, origin: Origin) {
        self.origin = origin;
    }

    /// Loop detection guards an interactive stream; the non-streaming
    /// transport never had it, so callers that must match that transport's
    /// tool-call handling turn it off.
    pub fn set_call_loop_detection(&mut self, enabled: bool) {
        self.call_loop_detection = enabled;
    }

    pub fn text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.buffer.push_str(text);

        if self.silent {
            return Ok(());
        }

        let ret = self
            .sender
            .send(SseEvent::Text(text.to_string()))
            .with_context(|| "Failed to send SseEvent:Text");
        if let Err(err) = ret {
            if self.abort_signal.aborted() {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn done(&mut self) {
        self.thinking_stopped();
        let ret = self.sender.send(SseEvent::Done);
        if ret.is_err() {
            if self.abort_signal.aborted() {
                return;
            }
            warn!("Failed to send SseEvent:Done");
        }
    }

    pub fn tool_call(&mut self, call: ToolCall) -> Result<()> {
        if self.call_loop_detection && self.is_call_loop(&call) {
            let loop_message = self.create_loop_detection_message(&call);
            return Err(anyhow!(loop_message));
        }

        if self.last_tool_calls.len() == self.call_repeat_chain_len * self.max_call_repeats {
            self.last_tool_calls.remove(0);
        }
        self.last_tool_calls.push(call.clone());

        self.tool_calls.push(call);

        Ok(())
    }

    fn is_call_loop(&self, new_call: &ToolCall) -> bool {
        if self.last_tool_calls.len() < self.call_repeat_chain_len {
            return false;
        }

        if let Some(last_call) = self.last_tool_calls.last()
            && self.calls_match(last_call, new_call)
        {
            let mut repeat_count = 1;
            for i in (0..self.last_tool_calls.len()).rev() {
                if i == 0 {
                    break;
                }
                if self.calls_match(&self.last_tool_calls[i - 1], &self.last_tool_calls[i]) {
                    repeat_count += 1;
                    if repeat_count >= self.max_call_repeats {
                        return true;
                    }
                } else {
                    break;
                }
            }
        }

        let chain_start = self
            .last_tool_calls
            .len()
            .saturating_sub(self.call_repeat_chain_len);
        let chain = &self.last_tool_calls[chain_start..];

        if chain.len() == self.call_repeat_chain_len {
            let mut is_repeating = true;
            for i in 0..chain.len() - 1 {
                if !self.calls_match(&chain[i], &chain[i + 1]) {
                    is_repeating = false;
                    break;
                }
            }
            if is_repeating && self.calls_match(&chain[chain.len() - 1], new_call) {
                return true;
            }
        }

        false
    }

    fn calls_match(&self, call1: &ToolCall, call2: &ToolCall) -> bool {
        call1.name == call2.name && call1.arguments == call2.arguments
    }

    fn create_loop_detection_message(&self, new_call: &ToolCall) -> String {
        let mut message = String::from("⚠️ Call loop detected! ⚠️");

        message.push_str(&format!(
            "The call '{}' with arguments '{}' is repeating.\n",
            new_call.name, new_call.arguments
        ));

        if self.last_tool_calls.len() >= self.call_repeat_chain_len {
            let chain_start = self
                .last_tool_calls
                .len()
                .saturating_sub(self.call_repeat_chain_len);
            let chain = &self.last_tool_calls[chain_start..];

            message.push_str("The following sequence of calls is repeating:\n");
            for (i, call) in chain.iter().enumerate() {
                message.push_str(&format!(
                    "  {}. {} with arguments {}\n",
                    i + 1,
                    call.name,
                    call.arguments
                ));
            }
        }

        message.push_str("\nPlease move on to the next task in your sequence using the last output you got from the call or chain you are trying to re-execute. ");
        message.push_str(
            "Consider using different parameters or a different approach to avoid this loop.",
        );

        message
    }

    /// Opens the thinking phase on the bus. Idempotent: an adapter calls it
    /// from both a block-start frame and the first reasoning delta, since
    /// some providers skip the start frame. A silent handler publishes
    /// nothing, like it does for text.
    pub fn thinking_started(&mut self) {
        if self.silent || self.thinking_open {
            return;
        }
        bus().publish(Event::ThinkingStarted {
            origin: self.origin.clone(),
        });
        self.thinking_open = true;
    }

    /// Closes a thinking phase opened by `thinking_started`; a no-op when
    /// none is open, so adapters can call it on every transition out of
    /// reasoning and `done` can call it unconditionally. Text gathered by
    /// `thinking_text` is published as the phase closes.
    pub fn thinking_stopped(&mut self) {
        if !self.thinking_open {
            return;
        }
        publish_display_thinking(&std::mem::take(&mut self.display_thinking), &self.origin);
        bus().publish(Event::ThinkingStopped {
            origin: self.origin.clone(),
        });
        self.thinking_open = false;
    }

    /// Gathers reasoning a provider streams without a block to replay
    /// (Gemini thought parts, Cohere thinking content). It is shown only:
    /// it never joins the reply text or the kept thinking blocks, so it
    /// stays out of history and the next request. It is billed as output
    /// whether shown or not, so it is counted even by a silent handler.
    pub fn thinking_text(&mut self, text: &str) {
        self.display_thinking_tokens = self
            .display_thinking_tokens
            .saturating_add(estimate_token_length(text) as u64);
        if self.silent || text.is_empty() {
            return;
        }
        self.thinking_started();
        self.display_thinking.push_str(text);
    }

    /// Keeps a completed thinking block. An adapter that could not announce
    /// the block's start earlier still gets a started/stopped pair around
    /// its arrival, and readable thinking is published for display.
    pub fn thinking_block(&mut self, block: ThinkingBlock) {
        self.thinking_started();
        if !self.silent {
            publish_thinking_text(&block, &self.origin);
        }
        self.thinking.push(block);
        self.thinking_stopped();
    }

    /// Merges a usage update into the accumulator; later non-None fields win.
    /// Claude's `message_start` carries input/cache counts while
    /// `message_delta` carries the output count, so a single event never has
    /// the full picture.
    pub fn usage(&mut self, update: TokenUsage) {
        let usage = self.usage.get_or_insert_with(TokenUsage::default);
        if update.input_tokens.is_some() {
            usage.input_tokens = update.input_tokens;
        }
        if update.output_tokens.is_some() {
            usage.output_tokens = update.output_tokens;
        }
        if update.cache_creation_input_tokens.is_some() {
            usage.cache_creation_input_tokens = update.cache_creation_input_tokens;
        }
        if update.cache_read_input_tokens.is_some() {
            usage.cache_read_input_tokens = update.cache_read_input_tokens;
        }
        if update.cache_creation_1h_input_tokens.is_some() {
            usage.cache_creation_1h_input_tokens = update.cache_creation_1h_input_tokens;
        }
    }

    /// Whether any output (text, tool calls, thinking blocks or display-only
    /// reasoning) has been accumulated. `Client::chat_completions_streaming`
    /// gates its 401 retry on this: content already streamed to the user
    /// would be rendered a second time by a retry, so partial responses are
    /// never retried. An interrupted call with no reported usage is
    /// estimated only when this holds.
    pub fn has_received_content(&self) -> bool {
        !self.buffer.is_empty()
            || !self.tool_calls.is_empty()
            || !self.thinking.is_empty()
            || self.display_thinking_tokens > 0
    }

    /// Whether visible output (text or tool calls) has been accumulated.
    /// Unlike [`Self::has_received_content`], thinking blocks do not count:
    /// a stream truncated before any visible output is still an empty
    /// response to the caller.
    pub fn has_received_visible_output(&self) -> bool {
        !self.buffer.is_empty() || !self.tool_calls.is_empty()
    }

    /// A refusal the stream ended on is the call's error while nothing visible has
    /// streamed; after visible output the partial reply stands and the refusal is
    /// only noted, for [`Self::refused_after_output`].
    pub fn refusal(&mut self, refusal: ProviderRefusal) -> Result<()> {
        if !self.has_received_visible_output() {
            return Err(refusal.into());
        }
        debug!("stream ended with a provider refusal after partial output");
        self.refused_after_output = true;
        Ok(())
    }

    /// Whether the stream ended on a provider refusal after visible output. The
    /// streaming callers record it with `RunUsage::record_refusal`.
    pub fn refused_after_output(&self) -> bool {
        self.refused_after_output
    }

    /// What the reply streamed so far would cost in output tokens, for a
    /// call the provider reported no output count for.
    pub fn output_token_estimate(&self) -> u64 {
        estimate_output_tokens(&self.buffer, &self.thinking, &self.tool_calls)
            .saturating_add(self.display_thinking_tokens)
    }

    pub fn abort(&self) -> AbortSignal {
        self.abort_signal.clone()
    }

    #[cfg(test)]
    pub fn last_tool_calls(&self) -> &[ToolCall] {
        &self.last_tool_calls
    }

    pub fn take(
        self,
    ) -> (
        String,
        Vec<ToolCall>,
        Vec<ThinkingBlock>,
        Option<TokenUsage>,
    ) {
        let Self {
            buffer,
            tool_calls,
            thinking,
            usage,
            ..
        } = self;
        (buffer, tool_calls, thinking, usage)
    }
}

/// Publishes the readable text of a thinking block. Redacted blocks and
/// blocks whose thinking was omitted have none to show.
pub(crate) fn publish_thinking_text(block: &ThinkingBlock, origin: &Origin) {
    if let Some(text) = block.readable_text() {
        publish_display_thinking(&text, origin);
    }
}

pub(crate) fn publish_display_thinking(text: &str, origin: &Origin) {
    if text.trim().is_empty() {
        return;
    }
    bus().publish(Event::ThinkingText {
        text: text.to_string(),
        origin: origin.clone(),
    });
}

/// Which buckets of a call's usage were estimated rather than reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageEstimate {
    pub prompt: bool,
    pub output: bool,
}

impl UsageEstimate {
    pub fn any(self) -> bool {
        self.prompt || self.output
    }
}

/// A chars/4 estimate of the output tokens a reply generated: its text, its
/// readable thinking and its tool calls. Redacted thinking has no readable
/// text to measure and is left out.
pub fn estimate_output_tokens(
    text: &str,
    thinking: &[ThinkingBlock],
    tool_calls: &[ToolCall],
) -> u64 {
    let thinking = thinking
        .iter()
        .filter_map(ThinkingBlock::readable_text)
        .map(|text| estimate_token_length(&text));
    let tool_calls = tool_calls.iter().map(|call| {
        estimate_token_length(&call.name) + estimate_token_length(&call.arguments.to_string())
    });
    std::iter::once(estimate_token_length(text))
        .chain(thinking)
        .chain(tool_calls)
        .map(|tokens| tokens as u64)
        .fold(0, u64::saturating_add)
}

/// [`estimate_output_tokens`] for a whole non-streamed reply, its
/// display-only reasoning included.
pub fn estimate_reply_output_tokens(reply: &ChatCompletionsOutput) -> u64 {
    reply
        .display_thinking
        .iter()
        .map(|text| estimate_token_length(text) as u64)
        .fold(
            estimate_output_tokens(&reply.text, &reply.thinking, &reply.tool_calls),
            u64::saturating_add,
        )
}

/// Fills the buckets the provider left unreported with estimates, and says
/// which ones it filled. `billable` is evidence the provider accepted the
/// request; without it and without usage nothing is charged. A prompt is
/// only estimated when no prompt bucket (fresh input, cache read, cache
/// write) was reported.
pub fn fill_missing_usage(
    usage: Option<TokenUsage>,
    billable: bool,
    prompt_tokens: impl FnOnce() -> u64,
    output_tokens: u64,
) -> (Option<TokenUsage>, UsageEstimate) {
    let mut usage = match usage {
        Some(usage) => usage,
        None if billable => TokenUsage::default(),
        None => return (None, UsageEstimate::default()),
    };
    let mut estimate = UsageEstimate::default();
    if usage.input_tokens.is_none()
        && usage.cache_read_input_tokens.is_none()
        && usage.cache_creation_input_tokens.is_none()
    {
        usage.input_tokens = Some(prompt_tokens());
        estimate.prompt = true;
    }
    if usage.output_tokens.is_none() {
        usage.output_tokens = Some(output_tokens);
        estimate.output = true;
    }
    (Some(usage), estimate)
}

#[derive(Debug)]
pub enum SseEvent {
    Text(String),
    Done,
}

#[derive(Debug)]
pub struct SseMessage {
    #[allow(unused)]
    pub event: String,
    pub data: String,
}

pub async fn sse_stream<F>(builder: RequestBuilder, mut handle: F) -> Result<()>
where
    F: FnMut(SseMessage) -> Result<bool>,
{
    let res = builder
        .header(header::ACCEPT, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .send()
        .await?;
    let status = res.status();
    if !status.is_success() {
        let headers = res.headers().clone();
        let text = res.text().await?;
        let data: Value = match text.parse() {
            Ok(data) => data,
            Err(_) => {
                return Err(ApiStatusError {
                    status: status.as_u16(),
                    message: format!(
                        "Invalid response data: {text} (status: {})",
                        status.as_u16()
                    ),
                    retry_after: retry_after_from(&headers),
                }
                .into());
            }
        };
        catch_error_with_headers(&data, status.as_u16(), &headers)?;
        return Ok(());
    }

    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let is_event_stream = content_type
        .as_deref()
        .map(|ct| ct.is_empty() || ct.starts_with("text/event-stream"))
        .unwrap_or(true);
    if !is_event_stream {
        let header_value = content_type.unwrap_or_default();
        let text = res.text().await?;
        bail!("Invalid response event-stream. content-type: {header_value}, data: {text}");
    }

    let mut es = res.bytes_stream().boxed().eventsource();
    while let Some(event) = es.next().await {
        match event {
            Ok(message) => {
                let message = SseMessage {
                    event: message.event,
                    data: message.data,
                };
                if handle(message)? {
                    break;
                }
            }
            // Keep the typed reqwest error in the chain: a read_timeout stall
            // is only recognised as transient via `reqwest::Error::is_timeout`.
            Err(EventStreamError::Transport(err)) => {
                return Err(err).context("Transport error");
            }
            Err(err) => {
                bail!("{err}");
            }
        }
    }
    Ok(())
}

pub async fn json_stream<S, F, E>(mut stream: S, mut handle: F) -> Result<()>
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    F: FnMut(&str) -> Result<()>,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut parser = JsonStreamParser::default();
    let mut unparsed_bytes = vec![];
    while let Some(chunk_bytes) = stream.next().await {
        let chunk_bytes = chunk_bytes.context("Failed to read json stream")?;
        unparsed_bytes.extend(chunk_bytes);
        match std::str::from_utf8(&unparsed_bytes) {
            Ok(text) => {
                parser.process(text, &mut handle)?;
                unparsed_bytes.clear();
            }
            Err(_) => {
                continue;
            }
        }
    }
    if !unparsed_bytes.is_empty() {
        let text = std::str::from_utf8(&unparsed_bytes)?;
        parser.process(text, &mut handle)?;
    }

    Ok(())
}

#[derive(Debug, Default)]
struct JsonStreamParser {
    buffer: Vec<char>,
    cursor: usize,
    start: Option<usize>,
    balances: Vec<char>,
    quoting: bool,
    escape: bool,
}

impl JsonStreamParser {
    fn process<F>(&mut self, text: &str, handle: &mut F) -> Result<()>
    where
        F: FnMut(&str) -> Result<()>,
    {
        self.buffer.extend(text.chars());

        for i in self.cursor..self.buffer.len() {
            let ch = self.buffer[i];
            if self.quoting {
                if ch == '\\' {
                    self.escape = !self.escape;
                } else {
                    if !self.escape && ch == '"' {
                        self.quoting = false;
                    }
                    self.escape = false;
                }
                continue;
            }
            match ch {
                '"' => {
                    self.quoting = true;
                    self.escape = false;
                }
                '{' => {
                    if self.balances.is_empty() {
                        self.start = Some(i);
                    }
                    self.balances.push(ch);
                }
                '[' if self.start.is_some() => {
                    self.balances.push(ch);
                }
                '}' => {
                    self.balances.pop();
                    if self.balances.is_empty()
                        && let Some(start) = self.start.take()
                    {
                        let value: String = self.buffer[start..=i].iter().collect();
                        handle(&value)?;
                    }
                }
                ']' => {
                    self.balances.pop();
                }
                _ => {}
            }
        }
        self.cursor = self.buffer.len();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{SseEvent, SseHandler};
    use crate::events::{Event, EventSink, Origin, SubscriptionId, bus};

    use std::sync::{Arc, Mutex};
    use std::thread::{self, ThreadId};

    pub(crate) fn new_handler() -> (SseHandler, tokio::sync::mpsc::UnboundedReceiver<SseEvent>) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        (SseHandler::new(sender, abort_signal), receiver)
    }

    /// Records only what this thread publishes: the bus is shared with
    /// every other test handing over thinking blocks at the same time, and
    /// `publish` runs each sink on the publishing thread. Unsubscribes on
    /// drop so a failed assertion leaves no sink behind on the bus.
    struct ThisThreadSink {
        thread: ThreadId,
        events: Mutex<Vec<Event>>,
    }

    impl EventSink for ThisThreadSink {
        fn on_event(&self, event: &Event) {
            if thread::current().id() == self.thread {
                self.events.lock().unwrap().push(event.clone());
            }
        }
    }

    pub(crate) struct ThisThreadRecording {
        sink: Arc<ThisThreadSink>,
        subscription: SubscriptionId,
    }

    impl ThisThreadRecording {
        /// Subscribes to the process-wide bus, so it runs under
        /// `#[serial]`: the bus's own `sink_count` pins in `events::tests`
        /// must not see a second subscriber.
        pub(crate) fn install() -> Self {
            let sink = Arc::new(ThisThreadSink {
                thread: thread::current().id(),
                events: Mutex::new(Vec::new()),
            });
            let subscription = bus().subscribe(Arc::clone(&sink) as Arc<dyn EventSink>);
            Self { sink, subscription }
        }

        pub(crate) fn events(&self) -> Vec<Event> {
            self.sink.events.lock().unwrap().clone()
        }
    }

    impl Drop for ThisThreadRecording {
        fn drop(&mut self) {
            bus().unsubscribe(self.subscription);
        }
    }

    pub(crate) fn detached_pair() -> Vec<Event> {
        vec![
            Event::ThinkingStarted {
                origin: Origin::detached(),
            },
            Event::ThinkingStopped {
                origin: Origin::detached(),
            },
        ]
    }

    /// The pair a block with readable thinking publishes: its text between.
    pub(crate) fn detached_pair_with_text(text: &str) -> Vec<Event> {
        let [started, stopped]: [Event; 2] = detached_pair().try_into().unwrap();
        vec![
            started,
            Event::ThinkingText {
                text: text.to_string(),
                origin: Origin::detached(),
            },
            stopped,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        ThisThreadRecording, detached_pair, detached_pair_with_text, new_handler,
    };
    use super::*;

    use bytes::Bytes;
    use futures_util::stream;
    use rand::random_range;
    use serde_json::json;

    #[test]
    fn test_last_tool_calls_ring_buffer() {
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);

        for i in 0..15 {
            let call = ToolCall::new(format!("test_function_{}", i), json!({"param": i}), None);
            handler.tool_call(call.clone()).unwrap();
        }
        let lt_len = handler.call_repeat_chain_len * handler.max_call_repeats;
        assert_eq!(handler.last_tool_calls().len(), lt_len);

        assert_eq!(
            handler.last_tool_calls()[lt_len - 1].name,
            "test_function_14"
        );

        assert_eq!(
            handler.last_tool_calls()[0].name,
            format!("test_function_{}", 14 - lt_len + 1)
        );
    }

    #[test]
    fn test_call_loop_detection() {
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let abort_signal = crate::utils::create_abort_signal();
        let mut handler = SseHandler::new(sender, abort_signal);

        handler.max_call_repeats = 2;
        handler.call_repeat_chain_len = 3;

        let call = ToolCall::new("test_function_loop".to_string(), json!({"param": 1}), None);

        for _ in 0..3 {
            handler.tool_call(call.clone()).unwrap();
        }

        let result = handler.tool_call(call.clone());
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("Call loop detected!"));
        assert!(error_message.contains("test_function_loop"));
    }

    /// With detection off, repeated identical calls all accumulate — the
    /// non-streaming transport's behaviour, which the quiet transport mirrors.
    #[test]
    fn test_call_loop_detection_can_be_disabled() {
        let (mut handler, _rx) = new_handler();
        handler.set_call_loop_detection(false);
        let call = ToolCall::new("test_function_loop".to_string(), json!({"param": 1}), None);

        for _ in 0..5 {
            handler.tool_call(call.clone()).unwrap();
        }

        let (_, calls, _, _) = handler.take();
        assert_eq!(calls.len(), 5);
    }

    /// A transport failure keeps its typed error in the chain so callers can
    /// classify it (a stall is only recognised as transient via the type).
    #[tokio::test]
    async fn json_stream_keeps_the_typed_transport_error() {
        let stalled = std::io::Error::new(std::io::ErrorKind::TimedOut, "stall");
        let mut source = stream::iter(vec![Err::<Bytes, std::io::Error>(stalled)]);

        let err = json_stream(&mut source, |_| Ok(()))
            .await
            .expect_err("a failed read must fail the stream");

        assert!(err.chain().any(|c| {
            c.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
        }));
        assert!(format!("{err:#}").starts_with("Failed to read json stream"));
    }

    #[tokio::test]
    async fn sse_stream_carries_retry_after_from_a_429_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 7\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        });
        let builder = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{addr}/"));

        let err = sse_stream(builder, |_| Ok(false))
            .await
            .expect_err("a 429 must fail the stream");

        let api = err.downcast_ref::<ApiStatusError>().unwrap();
        assert_eq!(api.status, 429);
        assert_eq!(api.retry_after, Some(std::time::Duration::from_secs(7)));
    }

    #[test]
    fn test_has_received_content_text() {
        let (mut handler, _rx) = new_handler();
        assert!(!handler.has_received_content());

        handler.text("hello").unwrap();
        assert!(handler.has_received_content());
    }

    #[test]
    fn test_has_received_content_tool_call() {
        let (mut handler, _rx) = new_handler();
        assert!(!handler.has_received_content());

        let call = ToolCall::new("test_function".to_string(), json!({"param": 1}), None);
        handler.tool_call(call).unwrap();
        assert!(handler.has_received_content());
    }

    #[test]
    fn test_has_received_content_thinking() {
        let (mut handler, _rx) = new_handler();
        assert!(!handler.has_received_content());

        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        assert!(handler.has_received_content());
    }

    /// Pins the deliberate exclusion: thinking blocks count as received
    /// content but not as visible output, so a thinking-only stream is
    /// still an empty response to the caller.
    #[test]
    fn thinking_blocks_do_not_count_as_visible_output() {
        let (mut handler, _rx) = new_handler();
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        assert!(handler.has_received_content());
        assert!(!handler.has_received_visible_output());

        handler.text("hello").unwrap();
        assert!(handler.has_received_visible_output());
    }

    #[test]
    #[serial_test::serial]
    fn a_thinking_block_publishes_its_text_between_started_and_stopped() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        assert_eq!(recording.events(), detached_pair_with_text("hmm"));
    }

    #[test]
    #[serial_test::serial]
    fn redacted_or_omitted_thinking_publishes_no_text() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_block(ThinkingBlock::RedactedThinking {
            data: "b64".to_string(),
        });
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: String::new(),
            signature: "sig".to_string(),
        });
        assert_eq!(
            recording.events(),
            [detached_pair(), detached_pair()].concat()
        );
    }

    /// Every kind of block a provider replays goes through the same seam:
    /// what a reader can see is published, the rest publishes nothing.
    #[test]
    #[serial_test::serial]
    fn each_thinking_block_kind_publishes_its_readable_text() {
        let reasoning = |summary: Value| ThinkingBlock::Reasoning {
            id: "rs_1".to_string(),
            summary,
            encrypted_content: Some("enc".to_string()),
        };
        let cases = [
            (
                ThinkingBlock::Thinking {
                    thinking: "hmm".to_string(),
                    signature: "sig".to_string(),
                },
                Some("hmm"),
            ),
            (
                ThinkingBlock::Thinking {
                    thinking: " \n".to_string(),
                    signature: "sig".to_string(),
                },
                None,
            ),
            (
                ThinkingBlock::RedactedThinking {
                    data: "b64".to_string(),
                },
                None,
            ),
            (
                reasoning(serde_json::json!([
                    { "type": "summary_text", "text": "first" },
                    { "type": "summary_text", "text": "second" },
                ])),
                Some("first\n\nsecond"),
            ),
            (reasoning(serde_json::json!([])), None),
            (reasoning(Value::Null), None),
        ];
        for (block, text) in cases {
            let recording = ThisThreadRecording::install();
            let (mut handler, _rx) = new_handler();
            handler.thinking_block(block.clone());
            let expected = match text {
                Some(text) => detached_pair_with_text(text),
                None => detached_pair(),
            };
            assert_eq!(recording.events(), expected, "{block:?}");
        }
    }

    /// Display-only reasoning arrives in fragments and is published whole
    /// when the phase closes; it never reaches the text or the blocks.
    #[test]
    #[serial_test::serial]
    fn display_only_thinking_is_published_once_when_the_phase_closes() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_text("let me");
        handler.thinking_text(" think");
        handler.thinking_stopped();
        handler.text("answer").unwrap();
        assert_eq!(recording.events(), detached_pair_with_text("let me think"));
        let (text, _, thinking, _) = handler.take();
        assert_eq!(text, "answer");
        assert!(thinking.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn a_silent_handler_publishes_no_display_only_thinking() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.set_silent(true);
        handler.thinking_text("hmm");
        handler.done();
        assert!(recording.events().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn thinking_started_then_a_block_publishes_one_pair() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_started();
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        assert_eq!(recording.events(), detached_pair_with_text("hmm"));
    }

    #[test]
    #[serial_test::serial]
    fn a_stream_ending_inside_reasoning_publishes_stopped() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_started();
        handler.done();
        assert_eq!(recording.events(), detached_pair());
    }

    #[test]
    #[serial_test::serial]
    fn a_handler_with_an_origin_stamps_it_on_the_pair() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        let origin = Origin {
            agent_id: Some("agent_x".into()),
            depth: 1,
            node: None,
        };
        handler.set_origin(origin.clone());
        handler.thinking_started();
        handler.thinking_stopped();
        assert_eq!(
            recording.events(),
            vec![
                Event::ThinkingStarted {
                    origin: origin.clone()
                },
                Event::ThinkingStopped { origin },
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn thinking_started_twice_publishes_once() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.thinking_started();
        handler.thinking_started();
        handler.thinking_stopped();
        handler.thinking_stopped();
        assert_eq!(recording.events(), detached_pair());
    }

    #[test]
    #[serial_test::serial]
    fn a_silent_handler_keeps_a_thinking_block_without_publishing() {
        let recording = ThisThreadRecording::install();
        let (mut handler, _rx) = new_handler();
        handler.set_silent(true);
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        assert!(recording.events().is_empty());
        let (_, _, thinking, _) = handler.take();
        assert_eq!(thinking.len(), 1);
    }

    /// Claude splits usage across events: `message_start` carries the input
    /// and cache counts with a provisional output count, `message_delta`
    /// carries only the final output count. Later non-None fields must win.
    #[test]
    fn test_usage_merges_later_non_none_fields() {
        let (mut handler, _rx) = new_handler();

        handler.usage(TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(1),
            cache_creation_input_tokens: Some(200),
            cache_read_input_tokens: Some(300),
            cache_creation_1h_input_tokens: Some(150),
        });
        handler.usage(TokenUsage {
            output_tokens: Some(42),
            ..Default::default()
        });

        let (_, _, _, usage) = handler.take();
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(42));
        assert_eq!(usage.cache_creation_input_tokens, Some(200));
        assert_eq!(usage.cache_read_input_tokens, Some(300));
        assert_eq!(usage.cache_creation_1h_input_tokens, Some(150));
    }

    #[test]
    fn fill_missing_usage_estimates_only_the_unreported_buckets() {
        let reported = |input: Option<u64>, output: Option<u64>, read: Option<u64>| TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: read,
            ..Default::default()
        };
        let both = UsageEstimate {
            prompt: true,
            output: true,
        };
        let output_only = UsageEstimate {
            prompt: false,
            output: true,
        };
        let cases = [
            (None, false, None, UsageEstimate::default()),
            (None, true, Some(reported(Some(500), Some(20), None)), both),
            (
                Some(reported(Some(40), None, None)),
                true,
                Some(reported(Some(40), Some(20), None)),
                output_only,
            ),
            (
                Some(reported(None, None, Some(900))),
                false,
                Some(reported(None, Some(20), Some(900))),
                output_only,
            ),
            (
                Some(reported(None, Some(7), None)),
                true,
                Some(reported(Some(500), Some(7), None)),
                UsageEstimate {
                    prompt: true,
                    output: false,
                },
            ),
            (
                Some(reported(Some(40), Some(7), None)),
                true,
                Some(reported(Some(40), Some(7), None)),
                UsageEstimate::default(),
            ),
        ];
        for (usage, billable, expected, estimate) in cases {
            let label = format!("{usage:?} billable={billable}");
            assert_eq!(
                fill_missing_usage(usage, billable, || 500, 20),
                (expected, estimate),
                "{label}"
            );
        }
    }

    #[test]
    fn fill_missing_usage_skips_the_prompt_estimate_when_it_is_not_needed() {
        let usage = TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(1),
            ..Default::default()
        };
        fill_missing_usage(Some(usage), true, || panic!("prompt estimated"), 0);
        fill_missing_usage(None, false, || panic!("prompt estimated"), 0);
    }

    #[test]
    fn output_token_estimate_counts_text_thinking_tool_calls_and_silent_reasoning() {
        let (mut handler, _rx) = new_handler();
        handler.set_silent(true);
        handler.text("abcdefgh").unwrap();
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "abcd".to_string(),
            signature: "sig".to_string(),
        });
        handler.thinking_block(ThinkingBlock::RedactedThinking {
            data: "x".repeat(400),
        });
        handler
            .tool_call(ToolCall::new("abcd".to_string(), json!({"k": 1}), None))
            .unwrap();
        handler.thinking_text("abcdefghijkl");

        // text 2, thinking 1, redacted 0, tool name 1, `{"k":1}` 2, silent reasoning 3.
        assert_eq!(handler.output_token_estimate(), 9);
    }

    #[test]
    fn an_interrupted_reasoning_only_stream_is_billed_for_its_reasoning() {
        let (mut handler, _rx) = new_handler();
        handler.set_silent(true);
        handler.thinking_text("abcdefghijkl");
        assert!(handler.has_received_content());
        assert!(!handler.has_received_visible_output());

        let has_content = handler.has_received_content();
        let output = handler.output_token_estimate();
        let (_, _, _, usage) = handler.take();
        let (usage, estimate) = fill_missing_usage(usage, has_content, || 500, output);

        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(500));
        assert_eq!(usage.output_tokens, Some(3));
        assert!(estimate.prompt && estimate.output);
    }

    /// Claude reports the prompt in `message_start` and the output only in
    /// `message_delta`; a stream cut off between the two keeps the reported
    /// prompt and estimates the output it streamed.
    #[test]
    fn a_stream_cut_off_before_its_output_count_estimates_only_the_output() {
        let (mut handler, _rx) = new_handler();
        handler.usage(TokenUsage {
            input_tokens: Some(1_200),
            cache_read_input_tokens: Some(30_000),
            ..Default::default()
        });
        handler.text("partial answer").unwrap();
        let output = handler.output_token_estimate();
        let (_, _, _, usage) = handler.take();

        let (usage, estimate) = fill_missing_usage(usage, true, || unreachable!(), output);

        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(1_200));
        assert_eq!(usage.cache_read_input_tokens, Some(30_000));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(
            estimate,
            UsageEstimate {
                prompt: false,
                output: true
            }
        );
    }

    /// A silent handler is the quiet transport's whole output gate: text,
    /// tool calls, and thinking still accumulate for `take()`, but the
    /// receiver sees no `Text` events, only the trailing `Done`.
    #[test]
    fn test_silent_handler_accumulates_without_emitting_text() {
        let (mut handler, mut rx) = new_handler();
        handler.set_silent(true);

        handler.text("hel").unwrap();
        handler.text("lo").unwrap();
        handler.thinking_block(ThinkingBlock::Thinking {
            thinking: "hmm".to_string(),
            signature: "sig".to_string(),
        });
        handler
            .tool_call(ToolCall::new(
                "lookup".to_string(),
                json!({"q": 1}),
                Some("call-1".to_string()),
            ))
            .unwrap();
        handler.done();

        assert!(matches!(rx.try_recv(), Ok(SseEvent::Done)));
        assert!(rx.try_recv().is_err(), "no events beyond Done");

        let (text, calls, thinking, _) = handler.take();
        assert_eq!(text, "hello");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "lookup");
        assert_eq!(calls[0].id.as_deref(), Some("call-1"));
        assert_eq!(thinking.len(), 1);
        assert!(
            matches!(&thinking[0], ThinkingBlock::Thinking { thinking, .. } if thinking == "hmm")
        );
    }

    fn split_chunks(text: &str) -> Vec<Vec<u8>> {
        let len = text.len();
        let cut1 = random_range(1..len - 1);
        let cut2 = random_range(cut1 + 1..len);
        let chunk1 = text.as_bytes()[..cut1].to_vec();
        let chunk2 = text.as_bytes()[cut1..cut2].to_vec();
        let chunk3 = text.as_bytes()[cut2..].to_vec();
        vec![chunk1, chunk2, chunk3]
    }

    macro_rules! assert_json_stream {
        ($input:expr, $output:expr) => {
            let chunks: Vec<_> = split_chunks($input)
                .into_iter()
                .map(|chunk| Ok::<_, std::convert::Infallible>(Bytes::from(chunk)))
                .collect();
            let stream = stream::iter(chunks);
            let mut output = vec![];
            let ret = json_stream(stream, |data| {
                output.push(data.to_string());
                Ok(())
            })
            .await;
            assert!(ret.is_ok());
            assert_eq!($output.replace("\r\n", "\n"), output.join("\n"))
        };
    }

    #[tokio::test]
    async fn test_json_stream_ndjson() {
        let data = r#"{"key": "value"}
{"key": "value2"}
{"key": "value3"}"#;
        assert_json_stream!(data, data);
    }

    #[tokio::test]
    async fn test_json_stream_array() {
        let input = r#"[
{"key": "value"},
{"key": "value2"},
{"key": "value3"},"#;
        let output = r#"{"key": "value"}
{"key": "value2"}
{"key": "value3"}"#;
        assert_json_stream!(input, output);
    }
}
