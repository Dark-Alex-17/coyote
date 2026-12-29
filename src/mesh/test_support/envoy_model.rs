//! A loopback chat-completions server the real envoy runs against, and the owner's
//! session around it, for steering tests that drive a proposal end to end.

use crate::client::{ClientConfig, Model, ModelData};
use crate::config::{AppConfig, AppState};

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// The question the envoy model puts to the owner for every proposal.
pub(crate) const ENVOY_QUESTION: &str = "The peer proposes a change; may it go ahead?";

/// Answers a request whose last message is not a tool result by escalating through
/// `user__input`, and one whose last message is by a short closing line, so every peer
/// message is escalated.
pub(crate) struct EnvoyModel {
    port: u16,
}

impl EnvoyModel {
    pub(crate) fn serving() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(body) = request_body(&mut stream) else {
                    continue;
                };
                let reply = if ends_with_tool_result(&body) {
                    text_completion("The question has gone to the owner.")
                } else {
                    escalating_completion()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self { port }
    }

    /// App state whose envoy model is this server and whose sessions take autonomous
    /// turns. The client takes the name the test process seeds, so `test-seeded:<model>`
    /// ids resolve to this server through the create-from-name fallback.
    pub(crate) fn owner_app(&self) -> Arc<AppState> {
        let client: ClientConfig = serde_yaml::from_str(&format!(
            "type: openai-compatible\nname: test-seeded\nauth: none\napi_key: unused\n\
             api_base: http://127.0.0.1:{}/v1\nwire_api: chat\nmodels:\n  - name: stub-model\n\
             \x20   supports_function_calling: true\n",
            self.port
        ))
        .unwrap();
        let mut config = AppConfig {
            clients: vec![client],
            model_id: "test-seeded:stub-model".to_string(),
            function_calling_support: true,
            memory: Some(false),
            workspace_instructions: Some(false),
            ..Default::default()
        };
        config.mesh.steering.autonomous_turns = true;
        Arc::new(AppState {
            config: Arc::new(config),
            ..AppState::test_default()
        })
    }
}

fn ends_with_tool_result(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|request| {
        request["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .is_some_and(|last| last["role"] == "tool")
    })
}

fn request_body(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (header_end, length) = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (pos + 4, length);
        }
    };
    while raw.len() < header_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
    Some(String::from_utf8_lossy(&raw[header_end..]).into_owned())
}

fn text_completion(content: &str) -> String {
    json!({
        "id": "stub", "object": "chat.completion", "created": 0, "model": "stub-model",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string()
}

fn escalating_completion() -> String {
    json!({
        "id": "stub", "object": "chat.completion", "created": 0, "model": "stub-model",
        "choices": [{"index": 0, "finish_reason": "tool_calls",
            "message": {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call-1", "type": "function",
                "function": {
                    "name": "user__input",
                    "arguments": json!({"question": ENVOY_QUESTION}).to_string(),
                }
            }]}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string()
}

pub(crate) fn function_calling_model() -> Model {
    let mut data = ModelData::new("stub-model");
    data.supports_function_calling = true;
    Model::from_config("test-seeded", &[data]).remove(0)
}

/// The owner's interactive session on `app`: a REPL context whose model calls
/// functions and whose catalogue declares the mesh tools. A macro, because the mesh
/// module names no REPL context type, so the context's type is only ever inferred.
macro_rules! owner_context {
    ($app:expr) => {{
        let mut ctx = $crate::config::create_test_ctx();
        ctx.app = ::std::sync::Arc::clone($app);
        ctx.working_mode = $crate::config::WorkingMode::Repl;
        ctx.ui = ::std::sync::Arc::new($crate::turn::SilentSink);
        ctx.model = $crate::mesh::test_support::envoy_model::function_calling_model();
        ctx.tool_scope.functions.append_mesh_functions();
        ctx
    }};
}
pub(crate) use owner_context;
