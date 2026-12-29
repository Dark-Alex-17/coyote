use super::types::{METHOD_NOT_FOUND, PARSE_ERROR, Request, Response};
use crate::config::{Input, RenderMode, RequestContext, publish_mesh_snapshot};
use crate::graph::llm::{CompletionFuture, CompletionRunner};
use crate::mesh::snapshot::TurnState;
use crate::turn::{TurnDriver, TurnMode};
use crate::utils;
use crate::utils::AbortSignal;
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub(crate) struct AcpServerState {
    ctx: Option<RequestContext>,
    abort: AbortSignal,
    session_active: bool,
    runner: Box<CompletionRunner<'static>>,
}

pub async fn run_acp_server(ctx: RequestContext, abort: AbortSignal) -> Result<()> {
    publish_mesh_snapshot(&ctx, TurnState::idle_now());
    let state = AcpServerState {
        ctx: Some(ctx),
        abort,
        session_active: false,
        runner: Box::new(acp_completion_runner()),
    };

    run_acp_server_with_state(tokio::io::stdin(), tokio::io::stdout(), state).await
}

#[cfg(test)]
pub(crate) async fn run_acp_server_on<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use crate::utils::{create_abort_signal, drain_acp_permissions};

    drain_acp_permissions();
    let state = AcpServerState {
        ctx: None,
        abort: create_abort_signal(),
        session_active: false,
        runner: Box::new(acp_completion_runner()),
    };

    run_acp_server_with_state(reader, writer, state).await
}

#[cfg(all(test, unix))]
pub(crate) async fn run_acp_server_with_runner<R, W>(
    ctx: RequestContext,
    runner: Box<CompletionRunner<'static>>,
    reader: R,
    writer: W,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use crate::utils::{create_abort_signal, drain_acp_permissions};

    drain_acp_permissions();
    let state = AcpServerState {
        ctx: Some(ctx),
        abort: create_abort_signal(),
        session_active: false,
        runner,
    };

    run_acp_server_with_state(reader, writer, state).await
}

async fn run_acp_server_with_state<R, W>(
    reader: R,
    mut writer: W,
    mut state: AcpServerState,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let reader = BufReader::new(reader);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        if let Some(response) = dispatch(&line, &mut state).await {
            for params in utils::drain_acp_permissions() {
                emit_notification(&mut writer, "session/request_permission", params).await?;
            }

            emit(&mut writer, &response).await?;
        }
    }

    Ok(())
}

async fn dispatch(raw: &str, state: &mut AcpServerState) -> Option<Response> {
    let req: Request = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(_) => return Some(Response::err(None, PARSE_ERROR, "Parse error")),
    };

    // session/cancel is a notification. Handle it regardless of whether an id is present.
    if req.method == "session/cancel" {
        handle_session_cancel(state);
        return if req.id.is_some() {
            Some(Response::ok(req.id, json!({})))
        } else {
            None
        };
    }

    req.id.as_ref()?;

    Some(match req.method.as_str() {
        "initialize" => handle_initialize(req),
        "session/new" => handle_session_new(req, state).await,
        "session/load" => handle_session_load(req, state).await,
        "session/prompt" => handle_session_prompt(req, state).await,
        _ => Response::err(
            req.id,
            METHOD_NOT_FOUND,
            format!("Method not found: {}", req.method),
        ),
    })
}

fn handle_initialize(req: Request) -> Response {
    Response::ok(
        req.id,
        json!({
            "name": "coyote",
            "version": env!("CARGO_PKG_VERSION"),
            "protocolVersion": 1,
        }),
    )
}

async fn handle_session_new(req: Request, state: &mut AcpServerState) -> Response {
    if state.session_active {
        return Response::err(
            req.id,
            -32000,
            "Session already active; this server supports one session per process",
        );
    }

    let ctx = match state.ctx.as_mut() {
        Some(c) => c,
        None => {
            state.session_active = true;
            return Response::ok(req.id, json!({ "sessionId": "default" }));
        }
    };

    let app = Arc::clone(&ctx.app.config);
    let abort = state.abort.clone();
    match ctx.use_session(app.as_ref(), None, abort).await {
        Ok(_) => {
            state.session_active = true;
            ctx.render_mode = RenderMode::Silent;
            Response::ok(req.id, json!({ "sessionId": "default" }))
        }
        Err(e) => Response::err(req.id, -32000, format!("Failed to create session: {e}")),
    }
}

async fn handle_session_prompt(req: Request, state: &mut AcpServerState) -> Response {
    if !state.session_active {
        return Response::err(req.id, -32000, "No active session; call session/new first");
    }

    let params = req.params.as_ref();
    let from_content_blocks: Option<String> = params
        .and_then(|p| p.get("prompt"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|s| !s.is_empty());
    let from_text: Option<String> = params
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let text = match from_content_blocks.or(from_text) {
        Some(t) => t,
        None => {
            return Response::err(
                req.id,
                -32602,
                "Missing params: expected prompt (ContentBlock array) or text",
            );
        }
    };

    let ctx = match state.ctx.as_mut() {
        Some(c) => c,
        None => return Response::err(req.id, -32000, "Server not configured with a context"),
    };

    let abort = state.abort.clone();
    let runner = state.runner.as_mut();
    publish_mesh_snapshot(ctx, TurnState::working_now());
    let outcome = run_prompt_turn(ctx, &text, abort, runner).await;
    publish_mesh_snapshot(ctx, TurnState::idle_now());
    match outcome {
        Ok(output) => Response::ok(
            req.id,
            json!({ "output": output, "stopReason": "end_turn" }),
        ),
        Err(e) => Response::err(req.id, -32000, format!("Prompt failed: {e}")),
    }
}

async fn run_prompt_turn(
    ctx: &mut RequestContext,
    text: &str,
    abort: AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> Result<String> {
    ctx.render_mode = RenderMode::Silent;
    let input = Input::from_str(ctx, text, None)?;
    let mut driver = TurnDriver {
        runner,
        mode: TurnMode::Headless,
    };
    driver.run_turn(ctx, abort, input, false, None).await?;
    // The turn's final reply, chat or graph, is the last message it recorded.
    Ok(ctx
        .last_message
        .as_ref()
        .map(|message| message.output.clone())
        .unwrap_or_default())
}

/// One model call as ACP makes it. It always streams, whatever the input's
/// `stream` setting, so the reply goes only to the silent sink and never to
/// stdout, which carries nothing but JSON-RPC.
fn acp_completion_runner()
-> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
{
    |input, ctx, abort| {
        Box::pin(async move {
            ctx.before_chat_completion(input)?;
            let client = input.create_client()?;
            crate::client::call_chat_completions_streaming(input, client.as_ref(), ctx, abort).await
        })
    }
}

fn handle_session_cancel(state: &mut AcpServerState) {
    state.abort.set_ctrlc();
}

async fn handle_session_load(req: Request, state: &mut AcpServerState) -> Response {
    if state.session_active {
        return Response::err(req.id, -32000, "Session already active");
    }

    let session_name = match req
        .params
        .as_ref()
        .and_then(|p| p.get("sessionId"))
        .and_then(Value::as_str)
    {
        Some(n) => n.to_string(),
        None => return Response::err(req.id, -32602, "Missing params.sessionId"),
    };

    let ctx = match state.ctx.as_mut() {
        Some(c) => c,
        None => return Response::err(req.id, -32000, "Server not configured with a context"),
    };

    let app = Arc::clone(&ctx.app.config);
    let abort = state.abort.clone();
    match ctx
        .use_session(app.as_ref(), Some(&session_name), abort)
        .await
    {
        Ok(_) => {
            state.session_active = true;
            ctx.render_mode = RenderMode::Silent;
            Response::ok(req.id, json!({ "sessionId": session_name }))
        }
        Err(e) => Response::err(req.id, -32000, format!("Failed to load session: {e}")),
    }
}

async fn emit<W: AsyncWrite + Unpin>(writer: &mut W, response: &Response) -> Result<()> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;

    Ok(())
}

async fn emit_notification<W: AsyncWrite + Unpin>(
    writer: &mut W,
    method: &str,
    params: Value,
) -> Result<()> {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    let mut line = serde_json::to_string(&frame)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str;

    #[tokio::test]
    async fn all_stdout_is_valid_json_rpc() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"name":"test","version":"0.1.0"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        for line in output.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let s = str::from_utf8(line).expect("non-UTF8 in ACP stdout");
            let _: Value = serde_json::from_str(s)
                .unwrap_or_else(|_| panic!("ACP stdout not valid JSON: {s}"));
        }
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":2,"method":"nonexistent","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(v["id"], 2);
    }

    #[tokio::test]
    async fn invalid_json_returns_parse_error() {
        let input = "not json\n";
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["error"]["code"], PARSE_ERROR);
    }

    #[tokio::test]
    async fn notification_without_id_produces_no_output() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();

        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn initialize_returns_server_info() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"name":"test","version":"0.1.0"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 1);
        assert_eq!(v["result"]["name"], "coyote");
        assert!(v["result"]["version"].is_string());
    }

    #[tokio::test]
    async fn session_new_returns_session_id() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":10,"method":"session/new","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 10);
        assert_eq!(v["result"]["sessionId"], "default");
    }

    #[tokio::test]
    async fn session_new_twice_errors() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());

        let first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert!(first["result"]["sessionId"].is_string());
        assert_eq!(second["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn session_prompt_without_session_errors() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"text":"hello"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 3);
        assert_eq!(v["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn session_prompt_with_no_context_returns_error() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"text":"hello"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());

        let first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(first["result"]["sessionId"], "default");
        assert_eq!(second["id"], 2);
        assert!(
            second["error"].is_object(),
            "expected error response when no ctx"
        );
    }

    #[tokio::test]
    async fn session_cancel_notification_produces_no_output() {
        let input = concat!(r#"{"jsonrpc":"2.0","method":"session/cancel"}"#, "\n",);
        let mut output = Vec::new();

        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn session_cancel_request_returns_ok() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":99,"method":"session/cancel"}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 99);
        assert!(v["result"].is_object());
    }

    #[tokio::test]
    async fn session_load_missing_session_id_errors() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":5,"method":"session/load","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 5);
        assert_eq!(v["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn session_load_after_session_new_errors() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"abc"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());

        let _first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(second["id"], 2);
        assert_eq!(second["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn session_load_with_no_context_returns_error() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":6,"method":"session/load","params":{"sessionId":"my-session"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["id"], 6);
        assert!(v["error"].is_object());
    }

    #[tokio::test]
    async fn emit_notification_produces_valid_json_rpc_frame() {
        let mut output = Vec::new();
        emit_notification(
            &mut output,
            "session/request_permission",
            json!({"action": "confirm", "question": "Proceed?"}),
        )
        .await
        .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["method"], "session/request_permission");
        assert!(v["params"]["action"].is_string());
        assert!(!v.as_object().unwrap().contains_key("id"));
    }

    #[tokio::test]
    async fn initialize_protocol_version_is_number() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let v: Value = serde_json::from_str(s.trim()).unwrap();

        assert!(
            v["result"]["protocolVersion"].is_number(),
            "protocolVersion must be a JSON number, got: {:?}",
            v["result"]["protocolVersion"]
        );
        assert_eq!(v["result"]["protocolVersion"], 1);
    }

    #[tokio::test]
    async fn session_prompt_spec_content_blocks_not_rejected() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"default","prompt":[{"type":"text","text":"hello"}]}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());
        let _first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();

        assert_eq!(second["id"], 2);
        let code = second["error"]["code"].as_i64().unwrap_or(0);
        assert_ne!(
            code, -32602,
            "spec-shaped ContentBlock prompt must not get a params error"
        );
    }

    #[tokio::test]
    async fn session_prompt_non_text_blocks_ignored() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"image","data":"abc"},{"type":"text","text":"hello"}]}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());
        let _first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();

        assert_eq!(second["id"], 2);
        let code = second["error"]["code"].as_i64().unwrap_or(0);
        assert_ne!(code, -32602, "non-text blocks must be silently ignored");
    }

    #[tokio::test]
    async fn session_prompt_missing_both_text_and_prompt_errors() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"default"}}"#,
            "\n",
        );
        let mut output = Vec::new();
        run_acp_server_on(input.as_bytes(), &mut output)
            .await
            .unwrap();

        let s = String::from_utf8(output).unwrap();
        let mut lines = s.lines().filter(|l| !l.is_empty());
        let _first: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let second: Value = serde_json::from_str(lines.next().unwrap()).unwrap();

        assert_eq!(second["id"], 2);
        assert_eq!(second["error"]["code"], -32602);
    }

    /// A prompt turn on a context over a live node that a trusted peer,
    /// granted steering, may steer.
    #[cfg(unix)]
    mod steering {
        use super::*;
        use crate::config::{AppConfig, AppState, WorkingMode};
        use crate::function::{ToolCall, eval_tool_calls};
        use crate::graph::llm::test_support::{boxed_completion, completion_runner};
        use crate::mesh::Rfc3339;
        use crate::mesh::pending::{InboundRecord, SteerProposal};
        use crate::mesh::steering::answer;
        use crate::mesh::test_support::envoy_model::function_calling_model;
        use crate::mesh::test_support::{PeerStub, started_runtime_on_with};
        use crate::mesh::trust::TrustOptions;
        use crate::testing::{AtomicFlagGuard, TestConfigDirGuard};
        use crate::turn::SilentSink;
        use crate::utils::{ACP_SERVER, HEADLESS};
        use parking_lot::Mutex;
        use rns_transport::iface::tcp_server::TcpServer;
        use serial_test::serial;
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, SystemTime};

        fn file_steer(ctx: &RequestContext, identity: &str, destination: &str) {
            let now = SystemTime::now();
            let record = InboundRecord {
                received_at: Rfc3339::at(now),
                ..InboundRecord::steer_fixture(identity, destination, "s1").with_proposal(
                    SteerProposal {
                        title: Some("Steer s1".to_string()),
                        content: "acp-steer-probe".to_string(),
                        fields: None,
                        parts: Vec::new(),
                        files_withheld: 0,
                    },
                )
            };
            ctx.app
                .mesh
                .inbound_store()
                .unwrap()
                .upsert(record, now)
                .unwrap();
        }

        /// One round calling a tool nobody declares, so the turn goes back to the model.
        fn unknown_tool_round(ctx: &mut RequestContext) -> CompletionFuture<'_> {
            boxed_completion(async move {
                let call =
                    ToolCall::new("unknown_tool".to_string(), json!({}), Some("id-1".into()));
                let results = eval_tool_calls(ctx, vec![call]).await?;
                Ok((String::new(), results))
            })
        }

        /// The steer entries on the newest tool round's notifications.
        fn delivered_steers(input: &Input) -> Vec<String> {
            let rounds = input
                .tool_calls()
                .as_ref()
                .expect("the input carries the tool rounds");
            let newest = rounds.tool_results.last().unwrap();
            newest.output["system_notifications"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|note| note["event"] == "steer")
                .map(|note| note["text"].as_str().unwrap().to_string())
                .collect()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_steer_filed_mid_prompt_is_handed_to_the_model_at_the_next_request() {
            let tag = "acp-prompt-steer";
            let _config = TestConfigDirGuard::new(tag);
            let _headless = AtomicFlagGuard::set(&HEADLESS, true);
            let _acp = AtomicFlagGuard::set(&ACP_SERVER, true);
            let peer =
                PeerStub::listen(&format!("{tag}-peer"), TcpServer::DEFAULT_CLIENT_MTU).await;
            let started = started_runtime_on_with(tag, peer.port(), |config| {
                config.steering.enabled = true;
            })
            .await;
            let runtime = started.runtime.clone();
            let mut config = AppConfig {
                function_calling_support: true,
                ..Default::default()
            };
            config.mesh.enabled = true;
            let app = AppState {
                config: Arc::new(config),
                ..AppState::test_default()
            };
            let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
            ctx.ui = Arc::new(SilentSink);
            ctx.model = function_calling_model();
            ctx.app.mesh.install(runtime.clone()).unwrap();
            peer.trust(&runtime.current_destination_hash(), runtime.fingerprint());
            peer.announce(Some("Peer")).await;
            let destination = peer.destination_hex();
            peer.wait_to_be_filed(&runtime.peers(), &destination).await;
            runtime
                .trust()
                .trust_destination(
                    ctx.app.mesh.as_ref(),
                    &destination,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
            peer.wait_until_reachable(&runtime).await;
            let identity = peer.identity_hex();
            runtime
                .trust()
                .grant_steering(&identity, None, SystemTime::now())
                .unwrap();
            let app = Arc::clone(&ctx.app);

            let calls = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&calls);
            let seen: Arc<Mutex<(HashSet<String>, Vec<String>)>> = Arc::default();
            let kept = Arc::clone(&seen);
            let runner = completion_runner(move |input, ctx, _abort| {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    file_steer(ctx, &identity, &destination);
                    return unknown_tool_round(ctx);
                }
                *kept.lock() = (input.declared_function_names(), delivered_steers(input));
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            });
            let lines = concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"text":"hi"}}"#,
                "\n",
            );
            let mut output = Vec::new();

            tokio::time::timeout(
                Duration::from_secs(10),
                run_acp_server_with_runner(ctx, Box::new(runner), lines.as_bytes(), &mut output),
            )
            .await
            .expect("the prompt turn did not finish within 10s")
            .unwrap();

            let s = String::from_utf8(output).unwrap();
            let responses: Vec<Value> = s
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(responses.len(), 2, "{s}");
            assert_eq!(responses[1]["id"], 2, "{s}");
            assert_eq!(responses[1]["result"]["stopReason"], "end_turn", "{s}");
            assert_eq!(responses[1]["result"]["output"], "done", "{s}");
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            let (declared, steers) = seen.lock().clone();
            assert!(
                declared.contains(&answer::declaration().name),
                "{declared:?}"
            );
            assert_eq!(steers.len(), 1, "{steers:?}");
            assert!(steers[0].contains("acp-steer-probe"), "{}", steers[0]);
            assert!(app.mesh.stop().await.unwrap());
            peer.stop().await;
            started.relay_handle.abort();
        }
    }
}
