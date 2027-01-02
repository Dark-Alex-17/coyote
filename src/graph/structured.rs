use super::llm::CompletionFuture;
use crate::client::Client;
use crate::client::native_format::with_native_format_fallback;
use crate::client::structured_output::StructuredOutputSpec;
use crate::config::{Input, RequestContext, Role, RoleLike};
use crate::utils::AbortSignal;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::sync::Arc;

const EXTRACTOR_ROLE_NAME: &str = "__structured_output__";

const EXTRACTOR_SCHEMA_NAME: &str = "structured_output";

const EXTRACTOR_ROLE_PROMPT: &str = "\
Extract a JSON object from the user's input that strictly conforms to the provided JSON Schema.

Rules:
- Output ONLY the JSON object. No prose, no explanation, no markdown fences, no <think> tokens.
- The first character of your response must be `{` and the last must be `}`.
- Every key marked `required` in the schema MUST appear in the output.
- All values MUST match the types specified in the schema.
- If the input is already a valid JSON object matching the schema, return it unchanged.
- If a field cannot be determined from the input, use `null` (when allowed) or your best inferred value.
- Do NOT invent fields not present in the schema.";

/// Bytes of the rejected response quoted back to the model in the repair prompt.
const REPAIR_QUOTE_MAX_BYTES: usize = 2_000;

/// One model call on the client the caller built, injectable so tests can
/// fail the first attempt without a provider.
pub(crate) type ExtractorTransport<'f> = dyn for<'b> FnMut(
        &'b Input,
        &'b dyn Client,
        &'b mut RequestContext,
        AbortSignal,
    ) -> CompletionFuture<'b>
    + Send
    + 'f;

/// A `raw` that already parses comes back unstripped: only a caller that
/// knows the native format `raw` was written under can strip its nulls.
pub(crate) async fn extract(
    raw: &str,
    schema: &Value,
    parent_ctx: &mut RequestContext,
    abort: &AbortSignal,
    transport: &mut ExtractorTransport<'_>,
) -> Result<Value> {
    if let Some(parsed) = try_parse_json(raw) {
        return Ok(parsed);
    }

    extract_via_extractor(raw, schema, parent_ctx, abort, transport).await
}

/// Runs the extractor, repair pass included, on a fresh native-format state
/// so a rejection seen by the first pass also holds for the repair pass,
/// then hands the caller its own state back.
async fn extract_via_extractor(
    raw: &str,
    schema: &Value,
    parent_ctx: &mut RequestContext,
    abort: &AbortSignal,
    transport: &mut ExtractorTransport<'_>,
) -> Result<Value> {
    let saved_native_format = std::mem::take(&mut parent_ctx.native_format);
    let result = extract_with_repair(raw, schema, parent_ctx, abort, None, transport).await;
    parent_ctx.native_format = saved_native_format;
    result
}

async fn extract_with_repair(
    raw: &str,
    schema: &Value,
    parent_ctx: &mut RequestContext,
    abort: &AbortSignal,
    previous_bad: Option<&str>,
    transport: &mut ExtractorTransport<'_>,
) -> Result<Value> {
    let mut role = build_extractor_role(parent_ctx);
    role.set_structured_output(Some(StructuredOutputSpec {
        name: EXTRACTOR_SCHEMA_NAME.to_string(),
        schema: schema.clone(),
    }));
    let prompt = build_extractor_prompt(raw, schema, previous_bad);

    let saved_role = parent_ctx.role.clone();
    parent_ctx.role = Some(role);
    let result = run_one_shot(&prompt, parent_ctx, abort, transport).await;
    parent_ctx.role = saved_role;
    let extractor_dialect = parent_ctx.native_format.last_dialect;

    let output = result.context("Structured-output extractor LLM call failed")?;

    match try_parse_json(&output) {
        Some(mut value) => {
            if let Some(dialect) = extractor_dialect {
                dialect.strip_nulls(&mut value, schema);
            }
            Ok(value)
        }
        None if previous_bad.is_some() => bail!(
            "Structured-output extractor failed to produce valid JSON after repair retry. \
             Last response:\n{output}"
        ),
        None => {
            Box::pin(extract_with_repair(
                raw,
                schema,
                parent_ctx,
                abort,
                Some(&output),
                transport,
            ))
            .await
        }
    }
}

fn build_extractor_role(ctx: &RequestContext) -> Role {
    let mut role = Role::new(EXTRACTOR_ROLE_NAME, EXTRACTOR_ROLE_PROMPT);
    role.set_model(ctx.current_model().clone());
    role.set_enabled_tools(Some(Vec::new()));
    role.set_enabled_mcp_servers(Some(Vec::new()));
    role
}

fn build_extractor_prompt(raw: &str, schema: &Value, previous_bad: Option<&str>) -> String {
    let schema_json = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    match previous_bad {
        Some(bad) => {
            let quoted = &bad[..bad.floor_char_boundary(REPAIR_QUOTE_MAX_BYTES)];
            format!(
                "Your previous response was not valid JSON. Output ONLY a JSON object \
                 matching this schema. No prose, no fences.\n\nYour previous response:\n{quoted}\
                 \n\nSchema:\n{schema_json}\n\nInput:\n{raw}"
            )
        }
        None => format!("Schema:\n{schema_json}\n\nInput:\n{raw}"),
    }
}

async fn run_one_shot(
    prompt: &str,
    ctx: &mut RequestContext,
    abort: &AbortSignal,
    transport: &mut ExtractorTransport<'_>,
) -> Result<String> {
    if abort.aborted() {
        bail!("Aborted.");
    }
    let app_cfg = Arc::clone(&ctx.app.config);
    let role_for_input = ctx.role.clone();
    let input = Input::from_str(ctx, prompt, role_for_input)?;
    let client = input.create_client()?;
    ctx.before_chat_completion(&input)?;
    let (output, tool_results) =
        with_native_format_fallback(&input, client.as_ref(), ctx, |input, client, ctx| {
            transport(input, client, ctx, abort.clone())
        })
        .await?;
    ctx.after_chat_completion(app_cfg.as_ref(), &input, &output, &tool_results)?;

    Ok(output)
}

pub(crate) fn try_parse_json(raw: &str) -> Option<Value> {
    let cleaned = strip_code_fences(strip_thinking_blocks(raw.trim()));
    serde_json::from_str(cleaned).ok()
}

fn strip_thinking_blocks(s: &str) -> &str {
    let mut s = s.trim_start();
    while s.starts_with("<think>") {
        match s.find("</think>") {
            Some(end) => s = s[end + "</think>".len()..].trim_start(),
            None => break,
        }
    }
    s
}

fn strip_code_fences(s: &str) -> &str {
    let after_open = s
        .strip_prefix("```json")
        .or_else(|| s.strip_prefix("```"))
        .map(str::trim_start)
        .unwrap_or(s);
    after_open
        .strip_suffix("```")
        .map(str::trim_end)
        .unwrap_or(after_open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ApiStatusError;
    use crate::client::native_format::NativeFormatState;
    use crate::client::structured_output::SchemaDialect;
    use crate::client::{ClientConfig, Model, ModelData};
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::graph::llm::quiet_transport;
    use crate::graph::llm::test_support::{boxed_completion, transport_call};
    use crate::utils::create_abort_signal;
    use serde_json::json;

    fn make_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    fn api_error(status: u16, message: &str) -> anyhow::Error {
        anyhow::Error::new(ApiStatusError {
            status,
            message: message.to_string(),
            retry_after: None,
        })
        .context("Failed to call chat-completions api")
    }

    fn structured_ctx() -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            clients: vec![ClientConfig::OpenAIConfig(Default::default())],
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let mut data = ModelData::new("structured");
        data.supports_structured_output = true;
        let mut role = Role::new("parent", "");
        role.set_model(Model::from_config("openai", &[data]).remove(0));
        ctx.role = Some(role);
        ctx
    }

    #[tokio::test]
    async fn extractor_retries_without_the_format_after_a_400_and_parses_the_reply() {
        let mut ctx = structured_ctx();
        let schema = json!({"type": "object", "properties": {"a": {"type": "integer"}}});
        let mut seen = Vec::new();
        let mut transport = transport_call(|input, _client, _ctx, _abort| {
            seen.push(input.role().structured_output().cloned());
            let first = seen.len() == 1;
            boxed_completion(async move {
                if first {
                    Err(api_error(400, "rejected"))
                } else {
                    Ok((r#"{"a": 1}"#.to_string(), vec![]))
                }
            })
        });

        let value = extract_via_extractor(
            "prose",
            &schema,
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(value, json!({"a": 1}));
        let spec = StructuredOutputSpec {
            name: "structured_output".to_string(),
            schema,
        };
        assert_eq!(seen, vec![Some(spec), None]);
    }

    #[tokio::test]
    async fn extractor_keeps_the_default_prompt_cache_ttl_under_a_session() {
        let mut ctx = structured_ctx();
        let mut session = crate::config::Session::default();
        session.set_model(ctx.current_model().clone());
        ctx.session = Some(session);
        let mut ttls = Vec::new();
        let mut transport = transport_call(|input, client, _ctx, _abort| {
            ttls.push(
                input
                    .prepare_completion_data(client.model(), false)
                    .unwrap()
                    .prompt_cache_ttl,
            );
            boxed_completion(async { Ok((r#"{"a": 1}"#.to_string(), vec![])) })
        });

        extract_via_extractor(
            "prose",
            &json!({"type": "object"}),
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(ttls, vec![None]);
    }

    #[tokio::test]
    async fn extractor_repair_pass_keeps_the_rejection_from_the_first_pass() {
        let mut ctx = structured_ctx();
        let schema = json!({"type": "object"});
        let mut seen = Vec::new();
        let mut transport = transport_call(|input, _client, _ctx, _abort| {
            seen.push(input.role().structured_output().cloned());
            let call = seen.len();
            boxed_completion(async move {
                match call {
                    1 => Err(api_error(400, "rejected")),
                    2 => Ok(("not json".to_string(), vec![])),
                    _ => Ok((r#"{"a": 1}"#.to_string(), vec![])),
                }
            })
        });

        let value = extract_via_extractor(
            "prose",
            &schema,
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(value, json!({"a": 1}));
        let spec = StructuredOutputSpec {
            name: "structured_output".to_string(),
            schema,
        };
        assert_eq!(seen, vec![Some(spec), None, None]);
        assert_eq!(ctx.native_format, NativeFormatState::default());
    }

    #[tokio::test]
    async fn extractor_restores_the_callers_native_format_state() {
        let caller = NativeFormatState {
            rejected: true,
            last_dialect: None,
        };
        for succeeds in [true, false] {
            let mut ctx = structured_ctx();
            ctx.native_format = caller.clone();
            let mut seen = Vec::new();
            let mut transport = transport_call(|_input, _client, ctx, _abort| {
                seen.push(ctx.native_format.clone());
                boxed_completion(async move {
                    if succeeds {
                        Ok((r#"{"a": 1}"#.to_string(), vec![]))
                    } else {
                        Err(api_error(500, "down"))
                    }
                })
            });

            let result = extract_via_extractor(
                "prose",
                &json!({"type": "object"}),
                &mut ctx,
                &create_abort_signal(),
                &mut transport,
            )
            .await;

            assert_eq!(result.is_ok(), succeeds);
            assert_eq!(seen, vec![NativeFormatState::default()]);
            assert_eq!(ctx.native_format, caller, "succeeds {succeeds}");
        }
    }

    fn groups_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "groups": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "domain": {"type": "string"},
                            "files": {"type": "array", "items": {"type": "string"}},
                            "rationale": {"type": "string"}
                        },
                        "required": ["domain", "files"]
                    }
                }
            },
            "required": ["groups"]
        })
    }

    const GROUPS_WITH_NULL: &str = r#"{"groups":[{"domain":"a","files":[],"rationale":null}]}"#;

    #[tokio::test]
    async fn extract_never_strips_a_raw_that_already_parses() {
        let mut ctx = make_ctx();

        let value = extract(
            GROUPS_WITH_NULL,
            &groups_schema(),
            &mut ctx,
            &create_abort_signal(),
            &mut quiet_transport,
        )
        .await
        .unwrap();

        assert_eq!(
            value,
            json!({"groups": [{"domain": "a", "files": [], "rationale": null}]})
        );
    }

    #[tokio::test]
    async fn extractor_strips_nulls_when_its_own_call_ran_openai_strict() {
        let mut ctx = structured_ctx();
        let mut transport = transport_call(|_input, _client, _ctx, _abort| {
            boxed_completion(async { Ok((GROUPS_WITH_NULL.to_string(), vec![])) })
        });

        let value = extract_via_extractor(
            "prose",
            &groups_schema(),
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(value, json!({"groups": [{"domain": "a", "files": []}]}));
    }

    #[tokio::test]
    async fn extractor_keeps_nulls_when_its_own_call_ran_without_the_format() {
        let mut ctx = structured_ctx();
        ctx.native_format.last_dialect = Some(SchemaDialect::OpenAiStrict);
        let mut calls = 0;
        let mut transport = transport_call(|_input, _client, _ctx, _abort| {
            calls += 1;
            let first = calls == 1;
            boxed_completion(async move {
                if first {
                    Err(api_error(400, "rejected"))
                } else {
                    Ok((GROUPS_WITH_NULL.to_string(), vec![]))
                }
            })
        });

        let value = extract_via_extractor(
            "prose",
            &groups_schema(),
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(
            value,
            json!({"groups": [{"domain": "a", "files": [], "rationale": null}]})
        );
    }

    #[test]
    fn try_parse_json_accepts_plain_object() {
        let v = try_parse_json(r#"{"a": 1}"#).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_strips_json_fences() {
        let raw = "```json\n{\"a\": 1}\n```";

        let v = try_parse_json(raw).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_strips_bare_fences() {
        let raw = "```\n{\"a\": 1}\n```";

        let v = try_parse_json(raw).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_tolerates_whitespace() {
        let v = try_parse_json("   \n  {\"x\": true}\n\n").unwrap();

        assert_eq!(v, json!({"x": true}));
    }

    #[test]
    fn try_parse_json_strips_thinking_blocks() {
        let raw = "<think>\nsome reasoning\n</think>\n{\"a\": 1}";

        let v = try_parse_json(raw).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_strips_empty_thinking_block() {
        let raw = "<think>\n\n</think>\n{\"a\": 1}";

        let v = try_parse_json(raw).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_strips_multiple_thinking_blocks() {
        let raw = "<think>first</think>\n<think>second</think>\n{\"a\": 1}";

        let v = try_parse_json(raw).unwrap();

        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn try_parse_json_unclosed_think_tag_returns_none() {
        assert!(try_parse_json("<think>unclosed {\"a\": 1}").is_none());
    }

    #[test]
    fn try_parse_json_returns_none_on_prose() {
        assert!(try_parse_json("Here is the result: it's good").is_none());
    }

    #[test]
    fn try_parse_json_returns_none_on_partial_json() {
        assert!(try_parse_json("{\"a\": ").is_none());
    }

    #[test]
    fn try_parse_json_accepts_arrays() {
        let v = try_parse_json("[1, 2, 3]").unwrap();

        assert_eq!(v, json!([1, 2, 3]));
    }

    #[test]
    fn build_extractor_prompt_includes_schema_and_input() {
        let schema = json!({"type": "object"});

        let prompt = build_extractor_prompt("hello", &schema, None);

        assert!(prompt.contains("Schema:"));
        assert!(prompt.contains("Input:"));
        assert!(prompt.contains("hello"));
    }

    #[test]
    fn build_extractor_prompt_repair_includes_repair_instruction() {
        let schema = json!({"type": "object"});

        let prompt = build_extractor_prompt("original prose", &schema, Some("oops"));

        assert!(prompt.contains("previous response"));
        assert!(prompt.contains("oops"));
        assert!(prompt.ends_with("Input:\noriginal prose"), "{prompt}");
    }

    #[test]
    fn build_extractor_prompt_caps_the_quoted_bad_response() {
        let bad = format!("a{}{}", "\u{e9}".repeat(REPAIR_QUOTE_MAX_BYTES), "tail-x7x");

        let prompt = build_extractor_prompt("raw", &json!({"type": "object"}), Some(&bad));

        assert!(!prompt.contains("tail-x7x"));
        let quoted = format!(
            "a{}\n\nSchema:",
            "\u{e9}".repeat(REPAIR_QUOTE_MAX_BYTES / 2 - 1)
        );
        assert!(prompt.contains(&quoted));
        assert!(
            prompt.len() < REPAIR_QUOTE_MAX_BYTES + 500,
            "{}",
            prompt.len()
        );
    }

    #[tokio::test]
    async fn extractor_repair_pass_sends_the_original_raw_text() {
        let mut ctx = structured_ctx();
        let mut prompts = Vec::new();
        let mut transport = transport_call(|input, _client, _ctx, _abort| {
            prompts.push(input.text());
            let first = prompts.len() == 1;
            boxed_completion(async move {
                if first {
                    Ok(("bad-reply-x7x".to_string(), vec![]))
                } else {
                    Ok((r#"{"a": 1}"#.to_string(), vec![]))
                }
            })
        });

        let value = extract_via_extractor(
            "original-prose-x7x",
            &json!({"type": "object"}),
            &mut ctx,
            &create_abort_signal(),
            &mut transport,
        )
        .await
        .unwrap();

        assert_eq!(value, json!({"a": 1}));
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].ends_with("Input:\noriginal-prose-x7x"),
            "{}",
            prompts[1]
        );
        assert!(prompts[1].contains("bad-reply-x7x"), "{}", prompts[1]);
    }

    #[test]
    fn build_extractor_role_disables_tools_and_mcp() {
        let ctx = make_ctx();

        let role = build_extractor_role(&ctx);

        assert_eq!(role.enabled_tools().as_deref(), Some([].as_slice()));
        assert_eq!(role.enabled_mcp_servers().as_deref(), Some([].as_slice()));
    }

    #[test]
    fn build_extractor_role_uses_parent_context_model() {
        let mut ctx = make_ctx();
        let mut parent_role = Role::new("parent", "parent prompt");
        parent_role.set_model(Model::new("client-x", "model-y"));
        ctx.role = Some(parent_role);

        let role = build_extractor_role(&ctx);

        assert_eq!(role.model().id(), "client-x:model-y");
    }
}
