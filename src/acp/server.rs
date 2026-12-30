use super::types::{METHOD_NOT_FOUND, PARSE_ERROR, Request, Response};
use crate::config::headless_mesh::{HeadlessMesh, StopCause};
use crate::config::{Input, RenderMode, RequestContext, publish_mesh_snapshot};
use crate::graph::llm::{CompletionFuture, CompletionRunner};
use crate::mesh::snapshot::TurnState;
use crate::turn::{TurnDriver, TurnMode};
use crate::utils;
use crate::utils::AbortSignal;
use crate::utils::termination::Termination;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::mpsc;

#[cfg(test)]
static AFTER_TURN_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bytes the stdin thread reads at a time.
const STDIN_CHUNK_BYTES: usize = 8192;

/// Chunks the stdin thread may read ahead of the server: about 128 KiB, room for any
/// burst of requests while a turn runs, after which the pipe pushes back on the client.
const STDIN_CHUNKS_AHEAD: usize = 16;

pub(crate) struct AcpServerState {
    ctx: Option<RequestContext>,
    abort: AbortSignal,
    session_active: bool,
    runner: Box<CompletionRunner<'static>>,
    mesh: Option<HeadlessMesh>,
}

pub async fn run_acp_server(ctx: RequestContext, abort: AbortSignal) -> Result<()> {
    publish_mesh_snapshot(&ctx, TurnState::idle_now());
    let state = AcpServerState {
        ctx: Some(ctx),
        abort,
        session_active: false,
        runner: Box::new(acp_completion_runner()),
        mesh: None,
    };
    let termination = match Termination::arm() {
        Ok(termination) => Some(termination),
        Err(err) => {
            eprintln!("Could not arm termination signals, running without them: {err}");
            None
        }
    };
    let stop = async move {
        match termination {
            Some(mut termination) => termination.recv().await,
            None => std::future::pending().await,
        }
    };

    run_acp_server_with_state(spawn_stdin_reader()?, tokio::io::stdout(), state, stop).await
}

/// Stdin, read on a detached thread. A read pending on `tokio::io::stdin()` holds up
/// runtime shutdown, so a signal would end the server but not the process for as long
/// as the client keeps stdin open. A thread waiting on a full channel is let go when
/// the server drops its reader.
fn spawn_stdin_reader() -> Result<ChannelReader> {
    let (chunks, received) = mpsc::channel(STDIN_CHUNKS_AHEAD);
    std::thread::Builder::new()
        .name("acp-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = vec![0; STDIN_CHUNK_BYTES];
            loop {
                let chunk = match stdin.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => Err(err),
                };
                let failed = chunk.is_err();
                if chunks.blocking_send(chunk).is_err() || failed {
                    return;
                }
            }
        })?;

    Ok(ChannelReader {
        chunks: received,
        pending: Vec::new(),
    })
}

/// The read half of a channel of byte chunks; the channel closing is end of file.
struct ChannelReader {
    chunks: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    pending: Vec<u8>,
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pending.is_empty() {
            match ready!(self.chunks.poll_recv(cx)) {
                Some(Ok(chunk)) => self.pending = chunk,
                Some(Err(err)) => return Poll::Ready(Err(err)),
                None => return Poll::Ready(Ok(())),
            }
        }
        let n = self.pending.len().min(buf.remaining());
        buf.put_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Poll::Ready(Ok(()))
    }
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
        mesh: None,
    };

    run_acp_server_with_state(reader, writer, state, std::future::pending()).await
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
    run_acp_server_with_stop(ctx, runner, reader, writer, std::future::pending()).await
}

/// `run_acp_server_with_runner` with `stop` standing in for a termination signal.
#[cfg(all(test, unix))]
pub(crate) async fn run_acp_server_with_stop<R, W, S>(
    ctx: RequestContext,
    runner: Box<CompletionRunner<'static>>,
    reader: R,
    writer: W,
    stop: S,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: Future<Output = ()>,
{
    use crate::utils::{create_abort_signal, drain_acp_permissions};

    drain_acp_permissions();
    let state = AcpServerState {
        ctx: Some(ctx),
        abort: create_abort_signal(),
        session_active: false,
        runner,
        mesh: None,
    };

    run_acp_server_with_state(reader, writer, state, stop).await
}

/// Serves requests until stdin ends, a read or write fails, or `stop` resolves, then
/// stops the session's mesh, if it joined, before returning.
async fn run_acp_server_with_state<R, W, S>(
    reader: R,
    mut writer: W,
    mut state: AcpServerState,
    stop: S,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: Future<Output = ()>,
{
    let (outcome, cause) = serve_lines(reader, &mut writer, &mut state, stop).await;
    if let (Some(mesh), Some(ctx)) = (state.mesh.take(), state.ctx.as_mut()) {
        mesh.finish(ctx, cause).await;
    }
    outcome
}

/// The read loop, with why it ended. A stop that lands mid-request aborts the turn
/// rather than dropping it, so the request still gets its response before the loop
/// ends.
async fn serve_lines<R, W, S>(
    reader: R,
    writer: &mut W,
    state: &mut AcpServerState,
    stop: S,
) -> (Result<()>, StopCause)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: Future<Output = ()>,
{
    let mut lines = BufReader::new(reader).lines();
    let mut stop = std::pin::pin!(stop);

    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            () = &mut stop => return (Ok(()), StopCause::Signal),
        };
        let line = match line {
            Ok(Some(line)) => line,
            Ok(None) => return (Ok(()), StopCause::EndOfRun),
            Err(err) => return (Err(err.into()), StopCause::EndOfRun),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let abort = state.abort.clone();
        let mut dispatching = std::pin::pin!(dispatch(line, state));
        let (response, cause) = tokio::select! {
            response = &mut dispatching => (response, StopCause::EndOfRun),
            () = &mut stop => {
                abort.set_ctrlc();
                (dispatching.await, StopCause::Signal)
            }
        };
        if let Some(response) = response
            && let Err(err) = emit_dispatched(writer, &response).await
        {
            return (Err(err), cause);
        }
        if cause == StopCause::Signal {
            return (Ok(()), cause);
        }
    }
}

async fn emit_dispatched<W: AsyncWrite + Unpin>(writer: &mut W, response: &Response) -> Result<()> {
    for params in utils::drain_acp_permissions() {
        emit_notification(writer, "session/request_permission", params).await?;
    }

    emit(writer, response).await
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
            state.mesh = HeadlessMesh::begin(ctx);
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
    if let Some(mesh) = &state.mesh {
        #[cfg(test)]
        AFTER_TURN_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        mesh.after_turn(ctx);
    }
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
            state.mesh = HeadlessMesh::begin(ctx);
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

    #[tokio::test]
    async fn channel_reader_joins_chunks_into_one_stream_until_the_channel_closes() {
        let (chunks, received) = mpsc::channel(STDIN_CHUNKS_AHEAD);
        chunks.send(Ok(b"{\"a\":".to_vec())).await.unwrap();
        chunks.send(Ok(b"1}\nsecond\n".to_vec())).await.unwrap();
        drop(chunks);
        let reader = ChannelReader {
            chunks: received,
            pending: Vec::new(),
        };
        let mut lines = BufReader::with_capacity(4, reader).lines();

        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("second"));
        assert_eq!(lines.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn channel_reader_passes_a_read_error_on() {
        let (chunks, received) = mpsc::channel(STDIN_CHUNKS_AHEAD);
        chunks
            .send(Err(std::io::Error::other("stdin went away")))
            .await
            .unwrap();
        let reader = ChannelReader {
            chunks: received,
            pending: Vec::new(),
        };

        let err = BufReader::new(reader)
            .lines()
            .next_line()
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "stdin went away");
    }

    /// The stdin thread blocks once it is a full channel ahead of the server, and a
    /// server that drops its reader lets it go, so it never outlives the server stuck.
    #[tokio::test]
    async fn a_stdin_thread_a_full_channel_ahead_waits_until_the_reader_is_dropped() {
        let (chunks, received) = mpsc::channel(STDIN_CHUNKS_AHEAD);
        let (sent, counted) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let mut n = 0;
            loop {
                if chunks.blocking_send(Ok(vec![0])).is_err() {
                    return n;
                }
                sent.send(n).unwrap();
                n += 1;
            }
        });
        for _ in 0..STDIN_CHUNKS_AHEAD {
            counted
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        assert!(
            counted
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the thread read past a full channel"
        );
        let reader = ChannelReader {
            chunks: received,
            pending: Vec::new(),
        };

        drop(reader);

        let written = tokio::task::spawn_blocking(move || writer.join().unwrap())
            .await
            .unwrap();
        assert_eq!(written, STDIN_CHUNKS_AHEAD);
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

    /// The mesh a session joins through config.yaml, around a server fed over pipes.
    #[cfg(unix)]
    mod mesh {
        use super::*;
        use crate::config::{AppConfig, AppState, MeshConfig, WorkingMode};
        use crate::graph::llm::test_support::{boxed_completion, completion_runner};
        use crate::hooks::{HookDef, HooksMap, test_sink};
        use crate::mesh::test_support::envoy_model::function_calling_model;
        use crate::mesh::test_support::{loopback_relay, rnsd_config};
        use crate::repl::mesh::capture;
        use crate::testing::{AtomicFlagGuard, TestConfigDirGuard};
        use crate::turn::SilentSink;
        use crate::utils::{ACP_SERVER, HEADLESS};
        use serial_test::serial;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;
        use tokio::io::{DuplexStream, Lines, duplex};
        use tokio::sync::oneshot;

        const RUN_WAIT: Duration = Duration::from_secs(30);
        const STARTED_HOOK: &str = "t_acp_mesh_started";
        const STOPPED_HOOK: &str = "t_acp_mesh_stopped";

        /// The process-wide state a mesh test holds for its run.
        struct Guards {
            _config: TestConfigDirGuard,
            _headless: AtomicFlagGuard,
            _acp: AtomicFlagGuard,
            _capture: capture::CaptureGuard,
            _sink: test_sink::SinkGuard,
            relay: tokio::task::JoinHandle<()>,
        }

        impl Drop for Guards {
            fn drop(&mut self) {
                self.relay.abort();
            }
        }

        /// A context whose config.yaml turns the mesh on against a loopback relay, with
        /// a hook on each of the node's start and stop.
        async fn fixture(tag: &str) -> (Guards, RequestContext) {
            let config = TestConfigDirGuard::new(tag);
            let headless = AtomicFlagGuard::set(&HEADLESS, true);
            let acp = AtomicFlagGuard::set(&ACP_SERVER, true);
            let capture = capture::install();
            let sink = test_sink::install();
            test_sink::drain();
            let (addr, relay, _) = loopback_relay().await;
            let hook = |name: &str| {
                vec![HookDef {
                    name: name.to_string(),
                    command: "true".to_string(),
                }]
            };
            let app_config = AppConfig {
                function_calling_support: true,
                mesh: MeshConfig {
                    enabled: true,
                    ..rnsd_config(addr.port())
                },
                hooks: HooksMap::from([
                    ("mesh.started".to_string(), hook(STARTED_HOOK)),
                    ("mesh.stopped".to_string(), hook(STOPPED_HOOK)),
                ]),
                ..Default::default()
            };
            let app = AppState {
                config: Arc::new(app_config),
                ..AppState::test_default()
            };
            let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
            ctx.ui = Arc::new(SilentSink);
            ctx.model = function_calling_model();
            let guards = Guards {
                _config: config,
                _headless: headless,
                _acp: acp,
                _capture: capture,
                _sink: sink,
                relay,
            };
            (guards, ctx)
        }

        /// The mesh hooks fired so far, in order.
        fn mesh_hooks_fired() -> Vec<String> {
            test_sink::snapshot()
                .into_iter()
                .map(|capture| capture.hook_name)
                .filter(|name| name == STARTED_HOOK || name == STOPPED_HOOK)
                .collect()
        }

        fn done_runner() -> Box<CompletionRunner<'static>> {
            Box::new(completion_runner(|_, _, _| {
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            }))
        }

        /// The client's ends of the server's stdin and stdout.
        struct Client {
            stdin: DuplexStream,
            stdout: Lines<BufReader<DuplexStream>>,
        }

        impl Client {
            async fn send(&mut self, line: &str) {
                self.stdin.write_all(line.as_bytes()).await.unwrap();
                self.stdin.write_all(b"\n").await.unwrap();
            }

            /// The next stdout line, which must be a JSON-RPC 2.0 frame.
            async fn next_frame(&mut self) -> Option<Value> {
                let line = self.stdout.next_line().await.unwrap()?;
                let frame: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|err| panic!("not JSON on stdout: {line:?}: {err}"));
                assert_eq!(frame["jsonrpc"], "2.0", "{line}");
                Some(frame)
            }

            async fn request(&mut self, line: &str) -> Value {
                self.send(line).await;
                self.next_frame()
                    .await
                    .expect("the server closed stdout before answering")
            }
        }

        /// Pipes for a server; the server's halves go to `run_acp_server_with_stop`.
        fn pipes() -> (Client, DuplexStream, DuplexStream) {
            let (stdin, server_in) = duplex(64 * 1024);
            let (server_out, stdout) = duplex(64 * 1024);
            let client = Client {
                stdin,
                stdout: BufReader::new(stdout).lines(),
            };
            (client, server_in, server_out)
        }

        const SESSION_NEW: &str = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#;

        /// Opens a session with `request`, waits for the node to come up, then closes
        /// stdin; the mesh must have started by then and stopped by the time the server
        /// returns. Hands back the reply to `request`.
        async fn session_starts_the_mesh_and_eof_stops_it(tag: &str, request: &str) -> Value {
            let (_guards, ctx) = fixture(tag).await;
            let slot = Arc::clone(&ctx.app.mesh);
            let (mut client, server_in, server_out) = pipes();
            let server = Box::pin(run_acp_server_with_runner(
                ctx,
                done_runner(),
                server_in,
                server_out,
            ));
            let drive = async {
                let reply = client.request(request).await;
                slot.await_join(RUN_WAIT).await;
                assert!(slot.get().is_some(), "the join never brought the node up");
                assert_eq!(mesh_hooks_fired(), [STARTED_HOOK]);
                client.stdin.shutdown().await.unwrap();
                assert!(client.next_frame().await.is_none());
                reply
            };

            let (result, reply) =
                tokio::time::timeout(RUN_WAIT, async { tokio::join!(server, drive) })
                    .await
                    .expect("the server did not finish");

            result.unwrap();
            assert_eq!(mesh_hooks_fired(), [STARTED_HOOK, STOPPED_HOOK]);
            assert!(slot.get().is_none());
            assert!(capture::stdout_lines().is_empty());
            reply
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn session_new_starts_the_mesh_and_stdin_eof_stops_it_before_returning() {
            let reply =
                session_starts_the_mesh_and_eof_stops_it("acp-mesh-session-new", SESSION_NEW).await;

            assert_eq!(reply["result"]["sessionId"], "default", "{reply}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn session_load_starts_the_mesh() {
            let reply = session_starts_the_mesh_and_eof_stops_it(
                "acp-mesh-session-load",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":"acp-mesh-load"}}"#,
            )
            .await;

            assert_eq!(reply["result"]["sessionId"], "acp-mesh-load", "{reply}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_stop_while_waiting_for_a_line_ends_the_server_and_stops_the_mesh() {
            let (_guards, ctx) = fixture("acp-mesh-stop-idle").await;
            let slot = Arc::clone(&ctx.app.mesh);
            let (mut client, server_in, server_out) = pipes();
            let (signal, signalled) = oneshot::channel::<()>();
            let server =
                run_acp_server_with_stop(ctx, done_runner(), server_in, server_out, async {
                    let _ = signalled.await;
                });
            let drive = async {
                client.request(SESSION_NEW).await;
                slot.await_join(RUN_WAIT).await;
                signal.send(()).unwrap();
                while client.next_frame().await.is_some() {}
                client
            };

            let (result, _client) =
                tokio::time::timeout(RUN_WAIT, async { tokio::join!(server, drive) })
                    .await
                    .expect("the stop did not end the server");

            result.unwrap();
            assert_eq!(mesh_hooks_fired(), [STARTED_HOOK, STOPPED_HOOK]);
            assert!(slot.get().is_none());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_stop_during_a_prompt_aborts_the_turn_answers_it_then_stops_the_mesh() {
            let (_guards, ctx) = fixture("acp-mesh-stop-prompt").await;
            let slot = Arc::clone(&ctx.app.mesh);
            let (mut client, server_in, server_out) = pipes();
            let (signal, signalled) = oneshot::channel::<()>();
            let signal = Arc::new(parking_lot::Mutex::new(Some(signal)));
            let runner = completion_runner(move |_, _, abort| {
                let signal = signal.lock().take();
                boxed_completion(async move {
                    if let Some(signal) = signal {
                        signal.send(()).unwrap();
                    }
                    tokio::time::timeout(RUN_WAIT, async {
                        while !abort.aborted_ctrlc() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("the stop never aborted the turn");
                    anyhow::bail!("interrupted")
                })
            });
            let server =
                run_acp_server_with_stop(ctx, Box::new(runner), server_in, server_out, async {
                    let _ = signalled.await;
                });
            let drive = async {
                client.request(SESSION_NEW).await;
                slot.await_join(RUN_WAIT).await;
                let reply = client
                    .request(
                        r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"text":"hi"}}"#,
                    )
                    .await;
                assert!(client.next_frame().await.is_none());
                (client, reply)
            };

            let (result, (_client, reply)) =
                tokio::time::timeout(RUN_WAIT, async { tokio::join!(server, drive) })
                    .await
                    .expect("the stop did not end the server");

            result.unwrap();
            assert_eq!(reply["id"], 2, "{reply}");
            assert_eq!(reply["error"]["code"], -32000, "{reply}");
            assert_eq!(mesh_hooks_fired(), [STARTED_HOOK, STOPPED_HOOK]);
            assert!(slot.get().is_none());
        }

        /// The digest clears the session note when it first observes a session, so a note
        /// the model call writes is gone after the first prompt and kept after the second.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn each_prompt_runs_the_after_turn_step_once_after_the_model_call() {
            const NOTE: &str = "written during the turn";
            let (_guards, ctx) = fixture("acp-mesh-after-turn").await;
            let slot = Arc::clone(&ctx.app.mesh);
            AFTER_TURN_CALLS.store(0, Ordering::SeqCst);
            let epoch_in_turn = Arc::new(AtomicU64::new(0));
            let seen = Arc::clone(&epoch_in_turn);
            let runner = completion_runner(move |_, ctx, _| {
                ctx.app.mesh.set_session_note(Some(NOTE.to_string()));
                seen.store(ctx.app.mesh.digest_epoch(), Ordering::SeqCst);
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            });
            let (mut client, server_in, server_out) = pipes();
            let server = run_acp_server_with_runner(ctx, Box::new(runner), server_in, server_out);
            let drive = async {
                client.request(SESSION_NEW).await;
                slot.await_join(RUN_WAIT).await;

                let reply = client
                    .request(r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"text":"one"}}"#)
                    .await;
                assert_eq!(reply["id"], 2, "{reply}");
                assert_eq!(slot.session_note(), None);
                assert!(slot.digest_epoch() > epoch_in_turn.load(Ordering::SeqCst));

                let reply = client
                    .request(r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"text":"two"}}"#)
                    .await;
                assert_eq!(reply["id"], 3, "{reply}");
                assert_eq!(
                    slot.session_note().as_deref().map(String::as_str),
                    Some(NOTE)
                );

                client.stdin.shutdown().await.unwrap();
                while client.next_frame().await.is_some() {}
            };

            let (result, ()) =
                tokio::time::timeout(RUN_WAIT, async { tokio::join!(server, drive) })
                    .await
                    .expect("the server did not finish");

            result.unwrap();
            assert_eq!(AFTER_TURN_CALLS.load(Ordering::SeqCst), 2);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_raised_sigterm_ends_the_server_and_stops_the_mesh() {
            let (_guards, ctx) = fixture("acp-mesh-sigterm").await;
            let slot = Arc::clone(&ctx.app.mesh);
            let mut termination = Termination::arm().unwrap();
            let (mut client, server_in, server_out) = pipes();
            let server = run_acp_server_with_stop(
                ctx,
                done_runner(),
                server_in,
                server_out,
                termination.recv(),
            );
            let drive = async {
                client.request(SESSION_NEW).await;
                slot.await_join(RUN_WAIT).await;
                assert_eq!(mesh_hooks_fired(), [STARTED_HOOK]);
                // SAFETY: raise takes a signal number and no pointers.
                unsafe { libc::raise(libc::SIGTERM) };
                while client.next_frame().await.is_some() {}
                client
            };

            let (result, _client) =
                tokio::time::timeout(RUN_WAIT, async { tokio::join!(server, drive) })
                    .await
                    .expect("SIGTERM did not end the server");

            result.unwrap();
            assert_eq!(mesh_hooks_fired(), [STARTED_HOOK, STOPPED_HOOK]);
            assert!(slot.get().is_none());
        }
    }
}
