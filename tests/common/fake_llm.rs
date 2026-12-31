use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

/// How long a `WaitFor` chunk holds the stream open before the fake gives
/// up; a test that expects the release to come sooner asserts against it.
pub const HOLD_LIMIT: Duration = Duration::from_secs(8);

/// In a tool call's arguments, `{spawned:<name>}` stands for the id of
/// the agent `<name>` that the request names (`agent_<name>_<suffix>`),
/// so a script can collect an agent whose id it cannot know.
const SPAWNED_OPEN: &str = "{spawned:";

pub enum Reply {
    ToolCall {
        name: String,
        arguments: String,
    },
    Text(String),
    /// Text and a tool call in the same response, after an optional
    /// `reasoning_content`: streamed as one frame each, or as one message
    /// carrying all of them.
    TextAndToolCall {
        reasoning: Option<String>,
        text: String,
        name: String,
        arguments: String,
    },
    /// A paced streamed reply: each chunk is one SSE frame, written and
    /// flushed on its own; a `WaitFor` chunk holds the stream open until
    /// the named file exists (eight seconds at most), so a test can look
    /// at the screen between two deltas. A non-streaming request gets the
    /// text chunks joined into one message.
    Streamed(Vec<Chunk>),
    /// `reply`, answered only once `gate` exists (at most [`AFTER_LIMIT`]),
    /// in whichever form the request asks for: the hold for a client whose
    /// requests do not stream, such as a spawned child agent.
    After {
        gate: PathBuf,
        reply: Box<Reply>,
    },
    /// `reply` with a chat-completions `usage` object: on the message of a
    /// non-streamed reply, or on a chunk of its own after the reply's deltas
    /// of a streamed one, the way a provider that reports usage sends it.
    WithUsage {
        reply: Box<Reply>,
        usage: Value,
    },
}

/// How long an [`Reply::After`] waits for its gate. A case opens the gate
/// itself, so the cap only bounds a case that never does; a loaded host
/// can take well past half a minute to get there.
pub const AFTER_LIMIT: Duration = Duration::from_secs(120);

pub enum Chunk {
    /// A `delta.content` frame.
    Text(String),
    /// A `delta.reasoning_content` frame: the model "thinking" out loud
    /// before its answer, the shape a reasoning model streams.
    Reasoning(String),
    /// Hold the stream until this path exists.
    WaitFor(PathBuf),
}

/// An OpenAI chat-completions endpoint that answers the N-th POST with the
/// N-th scripted reply, in whichever form (`stream` or not) the request asks for.
/// A POST to `/messages` gets the reply in the Anthropic Messages shape
/// instead, with any reasoning as a signed thinking block.
pub struct FakeLlm {
    port: u16,
    served: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeLlm {
    pub fn start(replies: Vec<Reply>) -> FakeLlm {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let served = Arc::clone(&served);
            let bodies = Arc::clone(&bodies);
            let stop = Arc::clone(&stop);
            move || serve(listener, &replies, &served, &bodies, &stop)
        });
        FakeLlm {
            port,
            served,
            bodies,
            stop,
            thread: Some(thread),
        }
    }

    pub fn api_base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    pub fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }

    /// The JSON body of every request answered so far, in arrival order.
    pub fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

impl Drop for FakeLlm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A connection is the only thing that returns from a blocking accept.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(
    listener: TcpListener,
    replies: &[Reply],
    served: &AtomicUsize,
    bodies: &Mutex<Vec<String>>,
    stop: &AtomicBool,
) {
    let fallback = Reply::Text("fake llm: no reply scripted".to_string());
    for conn in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut stream = match conn {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("fake llm: accept failed: {err}");
                continue;
            }
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let response = match read_request(&mut stream) {
            Ok((wire, body)) => {
                bodies.lock().unwrap().push(body.to_string());
                let n = served.fetch_add(1, Ordering::SeqCst);
                let scripted = replies.get(n).unwrap_or(&fallback);
                let named = with_spawned_ids(scripted, &body.to_string());
                let mut reply = named.as_ref().unwrap_or(scripted);
                if let Reply::After { gate, reply: inner } = reply {
                    let deadline = std::time::Instant::now() + AFTER_LIMIT;
                    while !gate.exists()
                        && std::time::Instant::now() < deadline
                        && !stop.load(Ordering::SeqCst)
                    {
                        thread::sleep(Duration::from_millis(50));
                    }
                    reply = inner;
                }
                if wire == Wire::Messages {
                    let response = if body["stream"] == Value::Bool(true) {
                        messages_sse_response(reply, n)
                    } else {
                        messages_json_response(reply, n)
                    };
                    let _ = stream.write_all(&response);
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                if let Reply::WithUsage {
                    reply: inner,
                    usage,
                } = reply
                {
                    let response = if body["stream"] == Value::Bool(true) {
                        sse_response_with(inner, Some(usage))
                    } else {
                        json_response_with(inner, Some(usage))
                    };
                    let _ = stream.write_all(&response);
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                match (reply, body["stream"] == Value::Bool(true)) {
                    (Reply::Streamed(chunks), true) => {
                        paced_sse_response(&mut stream, chunks, stop);
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    (_, true) => sse_response(reply),
                    (_, false) => json_response(reply),
                }
            }
            Err(err) => {
                eprintln!("fake llm: rejecting request: {err}");
                http_response(400, "text/plain", err.to_string().as_bytes())
            }
        };
        let _ = stream.write_all(&response);
        let _ = stream.shutdown(Shutdown::Both);
    }
}

#[derive(PartialEq)]
enum Wire {
    ChatCompletions,
    Messages,
}

/// Reads one HTTP request and returns its JSON body if it is a POST to
/// the chat-completions or the Anthropic messages path.
fn read_request(stream: &mut TcpStream) -> io::Result<(Wire, Value)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(invalid("connection closed before the request head ended"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let wire = match (method, path) {
        ("POST", path) if path.ends_with("/chat/completions") => Wire::ChatCompletions,
        ("POST", path) if path.ends_with("/messages") => Wire::Messages,
        _ => return Err(invalid(format!("unexpected request line {request_line:?}"))),
    };
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .ok_or_else(|| invalid("missing Content-Length"))?;
    let mut body = buf[head_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(invalid("connection closed before the body ended"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    let body =
        serde_json::from_slice(&body).map_err(|err| invalid(format!("body is not JSON: {err}")))?;
    Ok((wire, body))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// `reply` with each `{spawned:<name>}` in its tool call's arguments put
/// in place by the agent id `body` names; None when the reply has no
/// placeholder. Panics on a placeholder `body` names no agent for, so a
/// script that went wrong fails at the request rather than collecting a
/// made-up id.
fn with_spawned_ids(reply: &Reply, body: &str) -> Option<Reply> {
    match reply {
        Reply::After { gate, reply } => Some(Reply::After {
            gate: gate.clone(),
            reply: Box::new(with_spawned_ids(reply, body)?),
        }),
        Reply::WithUsage { reply, usage } => Some(Reply::WithUsage {
            reply: Box::new(with_spawned_ids(reply, body)?),
            usage: usage.clone(),
        }),
        Reply::ToolCall { name, arguments } if arguments.contains(SPAWNED_OPEN) => {
            Some(Reply::ToolCall {
                name: name.clone(),
                arguments: spawned_ids_in(arguments, body),
            })
        }
        Reply::TextAndToolCall {
            reasoning,
            text,
            name,
            arguments,
        } if arguments.contains(SPAWNED_OPEN) => Some(Reply::TextAndToolCall {
            reasoning: reasoning.clone(),
            text: text.clone(),
            name: name.clone(),
            arguments: spawned_ids_in(arguments, body),
        }),
        _ => None,
    }
}

fn spawned_ids_in(arguments: &str, body: &str) -> String {
    let mut arguments = arguments.to_string();
    while let Some(open) = arguments.find(SPAWNED_OPEN) {
        let close = open
            + arguments[open..]
                .find('}')
                .unwrap_or_else(|| panic!("fake llm: unclosed placeholder in {arguments}"));
        let name = &arguments[open + SPAWNED_OPEN.len()..close];
        let id = spawned_id(body, name).unwrap_or_else(|| {
            let excerpt: String = body.chars().take(2000).collect();
            panic!(
                "fake llm: {{spawned:{name}}} names no agent_{name}_ id in the request: {excerpt}"
            )
        });
        arguments.replace_range(open..=close, &id);
    }
    arguments
}

/// The first `agent_<name>_<suffix>` id in `body` that starts at an
/// identifier boundary, so `kid` does not match inside `graph_agent_kid_`.
fn spawned_id(body: &str, name: &str) -> Option<String> {
    let prefix = format!("agent_{name}_");
    body.match_indices(&prefix)
        .find(|(at, _)| !body[..*at].ends_with(is_id_char))
        .map(|(at, _)| body[at..].chars().take_while(|c| is_id_char(*c)).collect())
}

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn joined_text(chunks: &[Chunk]) -> String {
    chunks
        .iter()
        .filter_map(|c| match c {
            Chunk::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

fn json_response(reply: &Reply) -> Vec<u8> {
    json_response_with(reply, None)
}

fn json_response_with(reply: &Reply, usage: Option<&Value>) -> Vec<u8> {
    let body = chat_completion_with(reply, usage);
    http_response(200, "application/json", body.to_string().as_bytes())
}

/// The body a non-streaming chat-completions request gets for `reply`, for a server
/// that replays the script where a `FakeLlm` cannot be reached.
pub fn chat_completion(reply: &Reply) -> Value {
    match reply {
        Reply::WithUsage { reply, usage } => chat_completion_with(reply, Some(usage)),
        _ => chat_completion_with(reply, None),
    }
}

fn chat_completion_with(reply: &Reply, usage: Option<&Value>) -> Value {
    let (message, finish_reason) = match reply {
        Reply::After { reply, .. } | Reply::WithUsage { reply, .. } => {
            return chat_completion_with(reply, usage);
        }
        Reply::Text(text) => (json!({"role": "assistant", "content": text}), "stop"),
        Reply::Streamed(chunks) => (
            json!({"role": "assistant", "content": joined_text(chunks)}),
            "stop",
        ),
        Reply::ToolCall { name, arguments } => (
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            }),
            "tool_calls",
        ),
        Reply::TextAndToolCall {
            reasoning,
            text,
            name,
            arguments,
        } => {
            let mut message = json!({
                "role": "assistant",
                "content": text,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            });
            if let Some(reasoning) = reasoning {
                message["reasoning_content"] = json!(reasoning);
            }
            (message, "tool_calls")
        }
    };
    let mut body = json!({
        "id": "fake",
        "object": "chat.completion",
        "model": "fake-model",
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
    });
    if let Some(usage) = usage {
        body["usage"] = usage.clone();
    }
    body
}

fn sse_response(reply: &Reply) -> Vec<u8> {
    sse_response_with(reply, None)
}

fn sse_response_with(reply: &Reply, usage: Option<&Value>) -> Vec<u8> {
    let deltas = match reply {
        Reply::After { reply, .. } | Reply::WithUsage { reply, .. } => {
            return sse_response_with(reply, usage);
        }
        Reply::Text(text) => vec![json!({"content": text})],
        Reply::Streamed(chunks) => vec![json!({"content": joined_text(chunks)})],
        Reply::ToolCall { name, arguments } => vec![tool_call_delta(name, arguments)],
        Reply::TextAndToolCall {
            reasoning,
            text,
            name,
            arguments,
        } => reasoning
            .iter()
            .map(|reasoning| json!({"reasoning_content": reasoning}))
            .chain([json!({"content": text}), tool_call_delta(name, arguments)])
            .collect(),
    };
    let mut payload = String::new();
    for delta in deltas {
        let frame = json!({"choices": [{"index": 0, "delta": delta}]});
        payload.push_str(&format!("data: {frame}\n\n"));
    }
    if let Some(usage) = usage {
        let frame = json!({"choices": [], "usage": usage});
        payload.push_str(&format!("data: {frame}\n\n"));
    }
    payload.push_str("data: [DONE]\n\n");
    http_response(200, "text/event-stream", payload.as_bytes())
}

fn tool_call_delta(name: &str, arguments: &str) -> Value {
    json!({
        "tool_calls": [{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }],
    })
}

/// The content blocks of `reply` as an Anthropic message carries them.
/// The tool-use id is unique to the `n`-th response, as Anthropic's are.
/// A paced stream and a chat-completions `usage` have no Messages form
/// here, so a script that sends either to this wire fails loudly.
fn message_blocks(reply: &Reply, n: usize) -> Vec<Value> {
    let tool_use = |name: &str, arguments: &str| {
        let input = serde_json::from_str::<Value>(arguments).unwrap_or_else(|err| {
            panic!(
                "fake llm: the arguments scripted for `{name}` are not JSON ({err}): {arguments}"
            )
        });
        json!({
            "type": "tool_use",
            "id": format!("toolu_{n}"),
            "name": name,
            "input": input,
        })
    };
    match reply {
        Reply::After { reply, .. } => message_blocks(reply, n),
        Reply::WithUsage { .. } => {
            panic!("fake llm: Reply::WithUsage is not supported on the Anthropic Messages wire")
        }
        Reply::Streamed(_) => {
            panic!("fake llm: Reply::Streamed is not supported on the Anthropic Messages wire")
        }
        Reply::Text(text) => vec![json!({"type": "text", "text": text})],
        Reply::ToolCall { name, arguments } => vec![tool_use(name, arguments)],
        Reply::TextAndToolCall {
            reasoning,
            text,
            name,
            arguments,
        } => reasoning
            .iter()
            .map(|reasoning| json!({"type": "thinking", "thinking": reasoning, "signature": "sig"}))
            .chain([
                json!({"type": "text", "text": text}),
                tool_use(name, arguments),
            ])
            .collect(),
    }
}

fn message_stop_reason(blocks: &[Value]) -> &'static str {
    if blocks.iter().any(|block| block["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    }
}

fn messages_json_response(reply: &Reply, n: usize) -> Vec<u8> {
    let blocks = message_blocks(reply, n);
    let body = json!({
        "id": format!("msg_{n}"),
        "type": "message",
        "role": "assistant",
        "model": "fake-model",
        "stop_reason": message_stop_reason(&blocks),
        "content": blocks,
        "usage": {"input_tokens": 10, "output_tokens": 10},
    });
    http_response(200, "application/json", body.to_string().as_bytes())
}

/// Each block of the reply streamed the way Anthropic streams it: a start
/// frame with the block empty, its deltas (a text block one line per
/// delta), then a stop frame.
fn messages_sse_response(reply: &Reply, n: usize) -> Vec<u8> {
    let blocks = message_blocks(reply, n);
    let mut frames = vec![json!({
        "type": "message_start",
        "message": {
            "id": format!("msg_{n}"),
            "type": "message",
            "role": "assistant",
            "model": "fake-model",
            "content": [],
            "usage": {"input_tokens": 10, "output_tokens": 1},
        },
    })];
    for (index, block) in blocks.iter().enumerate() {
        let (start, deltas) = match block["type"].as_str() {
            Some("thinking") => (
                json!({"type": "thinking", "thinking": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": block["thinking"]}),
                    json!({"type": "signature_delta", "signature": block["signature"]}),
                ],
            ),
            Some("text") => (
                json!({"type": "text", "text": ""}),
                block["text"]
                    .as_str()
                    .unwrap_or_default()
                    .split_inclusive('\n')
                    .map(|line| json!({"type": "text_delta", "text": line}))
                    .collect(),
            ),
            _ => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                vec![
                    json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
                ],
            ),
        };
        frames.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        frames.extend(
            deltas.into_iter().map(
                |delta| json!({"type": "content_block_delta", "index": index, "delta": delta}),
            ),
        );
        frames.push(json!({"type": "content_block_stop", "index": index}));
    }
    frames.push(json!({
        "type": "message_delta",
        "delta": {"stop_reason": message_stop_reason(&blocks)},
        "usage": {"output_tokens": 10},
    }));
    frames.push(json!({"type": "message_stop"}));
    let payload: String = frames
        .iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {frame}\n\n",
                frame["type"].as_str().unwrap()
            )
        })
        .collect();
    http_response(200, "text/event-stream", payload.as_bytes())
}

/// Writes the chunks of a [`Reply::Streamed`] one SSE frame at a time on
/// a close-delimited response (no Content-Length), flushing after each so
/// the client sees every delta as soon as it is written. A `WaitFor`
/// gives up when the server is told to stop, so a test that ends before
/// the file appears does not hold the drop up.
fn paced_sse_response(stream: &mut TcpStream, chunks: &[Chunk], stop: &AtomicBool) {
    let head = "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Connection: close\r\n\
         \r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = stream.flush();
    for chunk in chunks {
        let delta = match chunk {
            Chunk::Text(text) => json!({"content": text}),
            Chunk::Reasoning(text) => json!({"reasoning_content": text}),
            Chunk::WaitFor(path) => {
                let deadline = std::time::Instant::now() + HOLD_LIMIT;
                while !path.exists()
                    && !stop.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
        };
        let frame = json!({"choices": [{"index": 0, "delta": delta}]});
        if stream
            .write_all(format!("data: {frame}\n\n").as_bytes())
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
    }
    let _ = stream.write_all(b"data: [DONE]\n\n");
    let _ = stream.flush();
}

fn http_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        _ => "Bad Request",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

#[cfg(test)]
mod spawned_placeholder {
    use super::*;

    fn collect(arguments: &str) -> Reply {
        Reply::ToolCall {
            name: "agent__collect".to_string(),
            arguments: arguments.to_string(),
        }
    }

    #[test]
    fn an_id_inside_a_longer_identifier_is_skipped() {
        let body = r#"{"seen":"graph_agent_kid_x","spawned":"agent_kid_abc"}"#;
        assert_eq!(spawned_id(body, "kid").as_deref(), Some("agent_kid_abc"));
    }

    #[test]
    fn a_hyphenated_id_is_taken_whole() {
        let body = r#"{"id":"agent_domain-reviewer_ab12"}"#;
        assert_eq!(
            spawned_id(body, "domain-reviewer").as_deref(),
            Some("agent_domain-reviewer_ab12")
        );
    }

    #[test]
    fn the_placeholder_is_replaced_inside_after_and_with_usage() {
        let reply = Reply::After {
            gate: PathBuf::from("gate"),
            reply: Box::new(Reply::WithUsage {
                reply: Box::new(collect(r#"{"id":"{spawned:kid}"}"#)),
                usage: json!({"total_tokens": 1}),
            }),
        };
        let body = r#"{"spawned":"agent_kid_abc"}"#;
        let Some(Reply::After { reply, .. }) = with_spawned_ids(&reply, body) else {
            panic!("an After reply with a placeholder should be rewritten");
        };
        let Reply::WithUsage { reply, .. } = *reply else {
            panic!("the WithUsage layer should be kept");
        };
        let Reply::ToolCall { arguments, .. } = *reply else {
            panic!("the tool call should be kept");
        };
        assert_eq!(arguments, r#"{"id":"agent_kid_abc"}"#);
    }

    #[test]
    #[should_panic(expected = "{spawned:kid}")]
    fn a_body_naming_no_such_agent_panics() {
        with_spawned_ids(
            &collect(r#"{"id":"{spawned:kid}"}"#),
            r#"{"spawned":"agent_other_abc"}"#,
        );
    }

    #[test]
    #[should_panic(expected = "unclosed placeholder")]
    fn an_unclosed_placeholder_panics() {
        with_spawned_ids(&collect("{spawned:kid"), r#"{"spawned":"agent_kid_abc"}"#);
    }
}
