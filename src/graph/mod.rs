pub mod agent;
pub mod dispatch;
pub mod executor;
pub mod join_barrier;
pub mod last_run;
pub mod llm;
pub mod logging;
pub mod map;
pub mod parser;
pub mod rag;
pub mod reducer;
pub mod route;
pub mod script;
pub mod session_turn;
pub mod staging;
pub mod state;
pub mod state_updates;
pub mod structured;
pub mod transcript;
pub mod types;
pub mod user_interaction;
pub mod validator;

use crate::client::{ApiStatusError, NodeWallClockTimeout, ProviderRefusal};
use crate::config::AgentVariable;
use crate::utils::{AbortSignal, wait_abort_signal};
use anyhow::Error;
pub use dispatch::{
    active_agent_graph_name, run_active_agent_graph, run_active_agent_graph_with_inputs,
};
pub use executor::GraphExecutor;
pub use last_run::{GraphRunResult, LastRun, TraceOutcome, TraceStep};
pub use parser::{GraphParser, agent_has_graph, graph_supports_sessions, no_session_block_text};
use serde_json::Value;
use std::time::Duration;
pub use types::{Graph, NodeType};

pub const GRAPH_SCHEMA_VERSION: &str = "1.0";

pub const DEFAULT_MAX_LOOP_ITERATIONS: usize = 100;

/// A timeout of `0` disables the wall-clock bound.
pub(crate) fn wall_clock(secs: u64) -> Option<Duration> {
    (secs != 0).then(|| Duration::from_secs(secs))
}

/// An HTTP status in the chain is authoritative — message text never
/// overrides it. String anchors are only consulted for untyped errors.
/// `empty completion` is raised by the llm-node loop when a node says
/// nothing on any turn; nodes at the default `max_attempts: 1` fail to
/// their `fallback:` on it, retry is opt-in via `max_attempts`.
/// A [`ProviderRefusal`] is never transient: the same context is refused
/// again, so the node goes to its `fallback:` at once.
/// Nor is a [`NodeWallClockTimeout`]: a retry gets the same budget for the
/// same work. A request-level `Elapsed` stall stays transient.
pub(crate) fn is_transient_error(err: &Error) -> bool {
    if err
        .chain()
        .any(|c| c.is::<ProviderRefusal>() || c.is::<NodeWallClockTimeout>())
    {
        return false;
    }
    if err.chain().any(|c| {
        c.downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout())
            || c.is::<tokio::time::error::Elapsed>()
    }) {
        return true;
    }
    if let Some(api) = err.chain().find_map(|c| c.downcast_ref::<ApiStatusError>()) {
        return is_transient_status(api.status);
    }
    let s = format!("{err:#}").to_lowercase();
    s.contains("timed out")
        || s.contains("rate limit")
        || s.contains("http 429")
        || s.contains("status 429")
        || s.contains("429 too many")
        || s.contains("connection reset")
        || s.contains("connection refused")
        || s.contains("produced no output")
        || s.contains("empty completion")
        || s.contains("broken pipe")
        || s.contains("connection error")
        || s.contains("error sending request")
}

/// Transient HTTP statuses worth a from-scratch retry: 429 (rate limit),
/// 500/502/503/504 (upstream hiccups), 529 (Anthropic overloaded).
/// Deterministic statuses (4xx other than 429 (including 408) and
/// 501/505-class capability errors) are excluded.
fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

/// The longest `Retry-After` a node waits out. A longer one fails the node
/// now, so its `fallback:` runs instead of the graph stalling.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);
const RETRY_BACKOFF_BASE: Duration = Duration::from_secs(1);
const RETRY_BACKOFF_CAP: Duration = Duration::from_secs(30);

/// The wait before retrying after failed attempt number `attempt` (from 1):
/// the provider's `Retry-After` when it sent one, else full-jitter
/// exponential backoff. None means do not retry.
pub(crate) fn transient_retry_delay(err: &Error, attempt: u32) -> Option<Duration> {
    let retry_after = err
        .chain()
        .find_map(|c| c.downcast_ref::<ApiStatusError>())
        .and_then(|api| api.retry_after);
    if let Some(wait) = retry_after {
        return (wait <= MAX_RETRY_AFTER).then_some(wait);
    }
    let ceiling = RETRY_BACKOFF_BASE
        .saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
        .min(RETRY_BACKOFF_CAP);
    Some(rand::random_range(Duration::ZERO..=ceiling))
}

/// Sleeps for `delay` unless `abort` fires first; false when it did.
pub(crate) async fn sleep_unless_aborted(delay: Duration, abort: &AbortSignal) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = wait_abort_signal(abort) => false,
    }
}

/// A 400 whose body says the prompt outgrew the model's context. Providers
/// phrase it differently and some models declare no `max_input_tokens`, so
/// this is the only signal the session is too big for its model. A typed
/// non-400 status is never an overflow, whatever its text says.
pub(crate) fn is_context_overflow_error(err: &Error) -> bool {
    let message = match err.chain().find_map(|c| c.downcast_ref::<ApiStatusError>()) {
        Some(api) if api.status != 400 => return false,
        Some(api) => api.message.to_lowercase(),
        None => format!("{err:#}").to_lowercase(),
    };
    [
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "input is too long",
        "too many tokens",
        "exceeds the context window",
        "exceeds the maximum number of input tokens",
        "exceed max_input_tokens",
        "request_too_large",
    ]
    .iter()
    .any(|anchor| message.contains(anchor))
}

pub const MAX_STATE_SIZE_BYTES: usize = 32 * 1024;
/// State keys the dispatcher overwrites on every run; agent-node `inputs`
/// may not pass them.
pub(crate) const RESERVED_STATE_KEYS: [&str; 2] = ["initial_prompt", "previous_turns"];

/// What is wrong with an agent node's `inputs:` keys, one message body per
/// problem, without the location prefix. The validator reports them all and
/// the runtime the first, so both check in this order: reserved keys, then,
/// for a config agent (`config_declared` holds its declared variables), an
/// empty map or keys it does not declare. A reserved key is reported only as
/// reserved.
pub(crate) fn agent_inputs_errors<'a>(
    agent: &str,
    config_declared: Option<&[AgentVariable]>,
    keys: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    let keys: Vec<&String> = keys.into_iter().collect();
    let mut errors: Vec<String> = RESERVED_STATE_KEYS
        .into_iter()
        .filter(|reserved| keys.iter().any(|key| key == reserved))
        .map(|key| {
            let seeded_from = if key == "initial_prompt" {
                " from `prompt:`"
            } else {
                ""
            };
            format!("`inputs.{key}` is reserved (the dispatcher seeds it{seeded_from})")
        })
        .collect();
    let Some(declared) = config_declared else {
        return errors;
    };
    if keys.is_empty() {
        errors.push(format!(
            "`inputs:` is empty and agent '{agent}' has no graph.yaml; {CONFIG_INPUTS_RULE}"
        ));
    }
    let unreserved = keys
        .into_iter()
        .filter(|key| !RESERVED_STATE_KEYS.contains(&key.as_str()));
    let undeclared = undeclared_config_inputs(declared, unreserved);
    if !undeclared.is_empty() {
        errors.push(format!(
            "`inputs` names variable(s) agent '{agent}' does not declare: {}; {CONFIG_INPUTS_RULE}",
            undeclared.join(", ")
        ));
    }
    errors
}

const CONFIG_INPUTS_RULE: &str = "a config agent takes only its declared variables as `inputs:`";

/// The agent-node `inputs` keys a config agent (config.yaml, no graph.yaml)
/// refuses, sorted: it has no graph state, so an input can only be seated as
/// one of its declared variables.
fn undeclared_config_inputs<'a>(
    declared: &[AgentVariable],
    keys: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    let mut undeclared: Vec<String> = keys
        .into_iter()
        .filter(|key| !declared.iter().any(|variable| &variable.name == *key))
        .cloned()
        .collect();
    undeclared.sort_unstable();
    undeclared
}

/// Environment variable carrying the serialized state to a script node when
/// it fits; otherwise `GRAPH_STATE_FILE_ENV` names a temp file holding it.
pub(super) const GRAPH_STATE_ENV: &str = "GRAPH_STATE";
pub(super) const GRAPH_STATE_FILE_ENV: &str = "GRAPH_STATE_FILE";
pub const SCRIPT_FALLBACK_ERROR_KEY: &str = "last_script_error";
pub(crate) const SCRIPT_FALLBACK_ERROR_MAX_BYTES: usize = 8 * 1024;

const _: () = assert!(
    SCRIPT_FALLBACK_ERROR_MAX_BYTES < 16 * 1024,
    "shipped gate scripts pass this value to jq via --arg; on Windows the whole jq command line \
     is capped at 32,767 chars (native jq.exe spawned from MSYS bash); \
     Linux's 128 KiB MAX_ARG_STRLEN is the looser bound"
);

pub fn script_fallback_error(node: &str, err: &str) -> String {
    format!("script '{node}' failed: {err}")
}

pub(in crate::graph) fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client;
    use anyhow::anyhow;

    #[test]
    fn wall_clock_zero_is_no_bound() {
        assert!(wall_clock(0).is_none());
    }

    #[test]
    fn wall_clock_nonzero_is_that_many_seconds() {
        assert_eq!(wall_clock(7), Some(Duration::from_secs(7)));
    }

    #[test]
    fn undeclared_config_inputs_lists_only_undeclared_keys_sorted() {
        let declared: Vec<AgentVariable> = ["project_dir", "build_lock"]
            .into_iter()
            .map(|name| AgentVariable {
                name: name.to_string(),
                description: String::new(),
                default: None,
                value: String::new(),
            })
            .collect();
        let keys = ["worktree", "project_dir", "cadence"].map(String::from);

        assert_eq!(
            undeclared_config_inputs(&declared, &keys),
            ["cadence", "worktree"]
        );
        assert!(undeclared_config_inputs(&declared, &keys[1..2]).is_empty());
        assert_eq!(undeclared_config_inputs(&[], &keys[1..2]), ["project_dir"]);
    }

    #[test]
    fn a_reserved_key_on_a_config_agent_is_reported_as_reserved_only() {
        let declared = [AgentVariable {
            name: "project_dir".to_string(),
            description: String::new(),
            default: None,
            value: String::new(),
        }];
        let keys = ["initial_prompt", "worktree"].map(String::from);

        assert_eq!(
            agent_inputs_errors("plain", Some(&declared), &keys),
            [
                "`inputs.initial_prompt` is reserved (the dispatcher seeds it from `prompt:`)"
                    .to_string(),
                format!(
                    "`inputs` names variable(s) agent 'plain' does not declare: worktree; \
                     {CONFIG_INPUTS_RULE}"
                ),
            ]
        );
    }

    #[test]
    fn shipped_gates_match_the_script_fallback_error_contract() {
        let prefix = script_fallback_error("verify_x", "");
        assert!(prefix.starts_with("script 'verify_"), "{prefix}");
        assert_eq!(prefix, "script 'verify_x' failed: ");
        for rel in [
            "assets/agents/coder/scripts/fix_loop_gate.sh",
            "assets/agents/step-runner/scripts/fix_loop_gate.sh",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let script = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            assert!(script.contains(SCRIPT_FALLBACK_ERROR_KEY), "{rel}");
            assert!(script.contains("== \"script 'verify_\"*"), "{rel}");
        }
    }

    #[test]
    fn is_transient_error_matches_expected_signatures() {
        assert!(is_transient_error(&anyhow!("request timed out after 30s")));
        assert!(is_transient_error(&anyhow!("rate limit reached")));
        assert!(is_transient_error(&anyhow!("HTTP 429")));
        assert!(is_transient_error(&anyhow!("status 429")));
        assert!(is_transient_error(&anyhow!("429 Too Many Requests")));
        assert!(is_transient_error(&anyhow!("Connection reset by peer")));
        assert!(is_transient_error(&anyhow!("Connection refused")));
        assert!(is_transient_error(&anyhow!("llm produced no output")));
        assert!(is_transient_error(&anyhow!(
            "empty completion: model returned no text and no tool calls"
        )));
        assert!(is_transient_error(&anyhow!(
            "stream closed because of a broken pipe"
        )));
        assert!(is_transient_error(&anyhow!(
            "connection error: unexpected end of stream"
        )));
        assert!(is_transient_error(&anyhow!(
            "error sending request for url"
        )));
    }

    #[test]
    fn is_transient_error_sees_through_context_chains() {
        let err = anyhow!("stream closed because of a broken pipe")
            .context("Failed to call chat-completions api")
            .context("Agent 'domain-reviewer' failed");
        assert!(is_transient_error(&err));
    }

    #[test]
    fn is_transient_error_never_retries_a_provider_refusal() {
        let err = anyhow::Error::new(client::ProviderRefusal {
            category: Some("cyber".into()),
            explanation: None,
        })
        .context("Failed to call chat-completions api")
        .context("Agent 'domain-reviewer' failed");

        assert!(!is_transient_error(&err));
    }

    #[test]
    fn is_transient_error_is_false_for_node_wall_clock_timeout() {
        let err = anyhow::Error::new(client::NodeWallClockTimeout {
            name: "coder".into(),
            secs: 300,
        })
        .context("Agent node 'implement' failed");

        assert!(!is_transient_error(&err));
        assert!(format!("{err:#}").contains("Agent 'coder' timed out after 300s"));
    }

    #[test]
    fn is_transient_error_rejects_non_transient_errors() {
        assert!(!is_transient_error(&anyhow!("Unknown model 'foo'")));
        assert!(!is_transient_error(&anyhow!(
            "llm node references unknown tool 'bad'"
        )));
        assert!(!is_transient_error(&anyhow!("hit max_iterations")));
        assert!(!is_transient_error(&anyhow!("authentication failed")));
        assert!(!is_transient_error(&anyhow!(
            "script exited 1: see line 429 in a comment"
        )));
    }

    #[test]
    fn is_transient_error_sees_typed_api_status_429_through_context_chain() {
        let data = serde_json::json!({
            "error": {
                "type": "rate_limit_error",
                "message": "Too many requests, please slow down"
            }
        });
        let err = client::catch_error(&data, 429)
            .unwrap_err()
            .context("Failed to call chat-completions api")
            .context("Agent 'domain-reviewer' failed");

        let rendered = format!("{err:#}");
        assert!(
            !is_transient_error(&anyhow!("{rendered}")),
            "the rendered text alone must not be transient — proves the typed arm is what catches it"
        );
        assert!(is_transient_error(&err));
    }

    #[test]
    fn is_transient_error_typed_status_overrides_message_text() {
        let err = client::catch_error(
            &serde_json::json!({ "message": "rate limit reached — connection reset" }),
            400,
        )
        .unwrap_err();
        assert!(
            !is_transient_error(&err),
            "typed 400 must not be retried even when the body matches string anchors"
        );

        let err = client::catch_error(&serde_json::json!({ "message": "x" }), 503)
            .unwrap_err()
            .context("Agent 'x' failed");
        assert!(is_transient_error(&err));
    }

    #[test]
    fn is_transient_error_typed_status_table() {
        let data = serde_json::json!({ "message": "x" });
        for status in [429, 500, 502, 503, 504, 529] {
            let err = client::catch_error(&data, status).unwrap_err();
            assert!(
                is_transient_error(&err),
                "status {status} should be transient"
            );
        }
        for status in [400, 401, 403, 404, 408, 422, 501, 505] {
            let err = client::catch_error(&data, status).unwrap_err();
            assert!(
                !is_transient_error(&err),
                "status {status} should not be transient"
            );
        }
    }

    fn rate_limited(retry_after: Option<Duration>) -> Error {
        client::with_retry_after(
            client::catch_error(&serde_json::json!({ "message": "x" }), 429).unwrap_err(),
            retry_after,
        )
        .context("Failed to call chat-completions api")
    }

    #[test]
    fn transient_retry_delay_honours_retry_after_through_the_context_chain() {
        let err = rate_limited(Some(Duration::from_secs(7)));
        for attempt in [1, 5] {
            assert_eq!(
                transient_retry_delay(&err, attempt),
                Some(Duration::from_secs(7))
            );
        }
        assert_eq!(
            transient_retry_delay(&rate_limited(Some(MAX_RETRY_AFTER)), 1),
            Some(MAX_RETRY_AFTER)
        );
    }

    #[test]
    fn transient_retry_delay_refuses_a_retry_after_too_long_to_wait() {
        let err = rate_limited(Some(MAX_RETRY_AFTER + Duration::from_secs(1)));
        assert_eq!(transient_retry_delay(&err, 1), None);
    }

    #[test]
    fn transient_retry_delay_without_retry_after_is_jittered_under_a_doubling_cap() {
        let err = rate_limited(None);
        for (attempt, ceiling_secs) in [(1, 1), (2, 2), (3, 4), (6, 30), (40, 30)] {
            for _ in 0..50 {
                let delay = transient_retry_delay(&err, attempt).unwrap();
                assert!(
                    delay <= Duration::from_secs(ceiling_secs),
                    "attempt {attempt}: {delay:?}"
                );
            }
        }
        let untyped = anyhow!("connection reset by peer");
        assert!(transient_retry_delay(&untyped, 1).unwrap() <= Duration::from_secs(1));
    }

    #[test]
    fn is_transient_error_string_anchors_are_case_insensitive() {
        assert!(is_transient_error(&anyhow!("Rate Limit reached")));
        assert!(is_transient_error(&anyhow!("Request Timed Out")));
        assert!(is_transient_error(&anyhow!("connection reset by peer")));
    }

    #[test]
    fn is_context_overflow_error_table() {
        let overflow_messages = [
            "prompt is too long: 250000 tokens > 200000 maximum",
            "This model's maximum context length is 128000 tokens",
            "Request failed: context_length_exceeded",
            "Input is too long for requested model.",
            "Too many tokens in the request",
            "The input exceeds the context window of this model",
            "Request exceeds the maximum number of input tokens (1048576)",
            "Exceed max_input_tokens limit",
            "Error code: request_too_large",
        ];
        for message in overflow_messages {
            let err = client::catch_error(&serde_json::json!({ "message": message }), 400)
                .unwrap_err()
                .context("Failed to call chat-completions api");
            assert!(is_context_overflow_error(&err), "typed 400: {message}");
            assert!(
                is_context_overflow_error(&anyhow!("{message}")),
                "untyped: {message}"
            );
            // 413 `request_too_large` is a byte cap, not a token cap, so it
            // is deliberately not an overflow.
            for status in [413, 429, 500, 503, 529] {
                let err = client::catch_error(&serde_json::json!({ "message": message }), status)
                    .unwrap_err();
                assert!(
                    !is_context_overflow_error(&err),
                    "status {status} is never an overflow: {message}"
                );
            }
        }

        let mut data = client::ModelData::new("windowed");
        data.max_input_tokens = Some(100);
        let model = client::Model::from_config("openai", &[data]).remove(0);
        let messages = vec![client::Message::new(
            client::MessageRole::User,
            client::MessageContent::Text("x".repeat(4_000)),
        )];
        let err = model
            .guard_max_input_tokens(&messages)
            .unwrap_err()
            .context("Failed to call chat-completions api");
        assert!(is_context_overflow_error(&err), "local guard: {err:#}");

        let err = client::catch_error(
            &serde_json::json!({ "message": "invalid tool schema" }),
            400,
        )
        .unwrap_err();
        assert!(!is_context_overflow_error(&err));
        assert!(!is_context_overflow_error(&anyhow!("Unknown model 'foo'")));
        assert!(!is_context_overflow_error(&anyhow!("rate limit reached")));
    }

    #[tokio::test(start_paused = true)]
    async fn is_transient_error_recognizes_typed_elapsed_without_matching_text() {
        let elapsed = tokio::time::timeout(Duration::from_secs(1), std::future::pending::<()>())
            .await
            .expect_err("pending future must time out");
        let err = Error::new(elapsed).context("calling provider");

        // "deadline has elapsed" contains no recognized substring, so only
        // the typed pre-check can classify this as transient.
        let rendered = format!("{err:#}");
        assert!(!rendered.contains("timed out"), "{rendered}");
        assert!(is_transient_error(&err));
    }

    #[tokio::test]
    async fn is_transient_error_recognizes_typed_reqwest_connect_error() {
        // `no_proxy` keeps environments with HTTP(S)_PROXY set from turning
        // the refused connection into a proxied response.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = client
            .get("http://127.0.0.1:1")
            .send()
            .await
            .expect_err("closed local port must refuse the connection");

        assert!(err.is_connect());
        assert!(is_transient_error(&Error::new(err)));
    }

    /// A `read_timeout` stall on the SSE path keeps its typed reqwest error,
    /// so the classifier's typed branch fires rather than depending on the
    /// rendered text. The server sends headers then never writes a body.
    #[tokio::test]
    async fn sse_read_timeout_stall_is_transient() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let err = client::sse_stream(client.get(format!("http://{addr}/")), |_| Ok(false))
            .await
            .expect_err("a body that never arrives must trip the read timeout");
        server.abort();

        assert!(
            err.chain().any(|c| {
                c.downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.is_timeout())
            }),
            "typed reqwest timeout missing from chain: {err:#}"
        );
        assert!(is_transient_error(&err));
    }

    /// `read_timeout` resets on every read: a stream whose events keep
    /// arriving well under the limit completes even though the whole body
    /// takes several times longer than the limit.
    #[tokio::test]
    async fn sse_slow_but_continuous_stream_outlives_read_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const EVENTS: usize = 15;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            for i in 0..EVENTS {
                tokio::time::sleep(Duration::from_millis(20)).await;
                sock.write_all(format!("data: chunk{i}\n\n").as_bytes())
                    .await
                    .unwrap();
            }
            sock.write_all(b"data: [DONE]\n\n").await.unwrap();
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(100))
            .build()
            .unwrap();
        let mut received = 0usize;
        client::sse_stream(client.get(format!("http://{addr}/")), |message| {
            if message.data == "[DONE]" {
                return Ok(true);
            }
            received += 1;
            Ok(false)
        })
        .await
        .expect("events every 20ms must never trip a 100ms read timeout");
        server.abort();

        assert_eq!(received, EVENTS);
    }
}
