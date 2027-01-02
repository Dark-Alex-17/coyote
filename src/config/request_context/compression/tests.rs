use super::*;
use crate::client::{
    Message, MessageContent, MessageContentPart, MessageRole, Model, ModelData, ThinkingBlock,
    UsageEstimate,
};
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    ECHO_SKILL_BODY, HelperConfigDirGuard, add_turn, allowlisted_skill_session_ctx, claude_body,
    create_test_ctx, ctx_with_text_exchanges, default_app_state, fold_requests, ledger_lines,
    load_echo_skill, load_skill_tool_result, priced_model, prompt_too_long_error, run_async,
    save_and_resume, slice_summarization_chunks, text_message, tool_results, usage_call,
    windowed_model, write_skill,
};
use crate::config::session::Session;
use crate::config::{
    AppConfig, AppState, ChatText, Input, MessageContentToolCalls, Role, RoleLike, WorkingMode,
};
use crate::function::{ToolCall, ToolResult, skill};
use crate::graph;
use crate::testing::{TestConfigDirGuard, install_log_collector, warn_snapshot};
use crate::utils::estimate_token_length;
use anyhow::anyhow;
use serde_json::json;
use serial_test::serial;
use std::borrow::Cow;
use std::slice;
use std::sync::Arc;

fn tool_message(tool_calls: MessageContentToolCalls) -> Message {
    Message::new(MessageRole::Tool, MessageContent::ToolCalls(tool_calls))
}

/// `(part, parts, first, last, total, results)` of a `ToolPart` unit.
fn tool_part<'a>(
    unit: &'a SummaryUnit<'a>,
) -> (usize, usize, usize, usize, usize, &'a [Cow<'a, ToolResult>]) {
    match unit {
        SummaryUnit::ToolPart {
            results,
            part,
            parts,
            first,
            last,
            total,
            ..
        } => (*part, *parts, *first, *last, *total, results),
        _ => panic!("expected a tool part"),
    }
}

#[test]
fn summarization_chunk_slicing_isolates_oversized_message() {
    let model = Model::default();
    // Array content (text + image parts) has no sub-message seam.
    let messages = vec![
        text_message(MessageRole::User, "small question"),
        Message::new(
            MessageRole::User,
            MessageContent::Array(vec![MessageContentPart::Text {
                text: "y".repeat(8000),
            }]),
        ),
        text_message(MessageRole::User, "another small question"),
    ];
    let chunks = slice_summarization_chunks(&model, &messages, 100);
    assert_eq!(chunks.len(), 3);
    assert_eq!(
        chunks[1].len(),
        1,
        "an over-budget message forms its own chunk"
    );
    assert!(matches!(chunks[1][0], SummaryUnit::Message(_)));
}

#[test]
fn slice_summarization_chunks_splits_oversized_tool_message_by_round() {
    let model = Model::default();
    // Six ~114-token results in three rounds of two.
    let mut tool_calls = MessageContentToolCalls::new(tool_results(0..2, 400), "round one".into());
    tool_calls.merge(tool_results(2..4, 400), String::new());
    tool_calls.merge(tool_results(4..6, 400), String::new());
    assert_eq!(tool_calls.round_starts, vec![2, 4]);
    let messages = vec![tool_message(tool_calls)];
    let budget = 250;

    let chunks = slice_summarization_chunks(&model, &messages, budget);

    let units: Vec<&SummaryUnit<'_>> = chunks.iter().flatten().collect();
    assert_eq!(units.len(), 3, "one unit per round when a round fits");
    for (i, unit) in units.iter().enumerate() {
        let (part, parts, first, last, total, results) = tool_part(unit);
        assert_eq!((part, parts, total), (i + 1, 3, 6));
        assert_eq!((first, last), (2 * i + 1, 2 * i + 2));
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| matches!(r, Cow::Borrowed(_))));
    }
    match units[0] {
        SummaryUnit::ToolPart { text, .. } => assert_eq!(*text, Some("round one")),
        _ => panic!("expected a tool part"),
    }
    match units[1] {
        SummaryUnit::ToolPart { text, .. } => {
            assert!(text.is_none(), "narration travels with part 1 only")
        }
        _ => panic!("expected a tool part"),
    }
    for chunk in &chunks {
        let rendered = render_summarization_chunk(chunk);
        assert!(estimate_token_length(&rendered) <= budget);
    }
}

#[test]
fn slice_summarization_chunks_packs_consecutive_rounds_into_one_part() {
    let model = Model::default();
    // Four ~115-token rounds of two results; pairs of rounds fit a
    // 250-token budget, the whole message does not.
    let mut tool_calls = MessageContentToolCalls::new(tool_results(0..2, 170), "packing".into());
    tool_calls.merge(tool_results(2..4, 170), String::new());
    tool_calls.merge(tool_results(4..6, 170), String::new());
    tool_calls.merge(tool_results(6..8, 170), String::new());
    assert_eq!(tool_calls.round_starts, vec![2, 4, 6]);
    let messages = vec![tool_message(tool_calls)];
    let budget = 250;
    assert!(model.total_tokens(&messages) > budget);

    let chunks = slice_summarization_chunks(&model, &messages, budget);

    let units: Vec<&SummaryUnit<'_>> = chunks.iter().flatten().collect();
    assert_eq!(units.len(), 2, "rounds that fit together share a part");
    let (part, parts, first, last, total, results) = tool_part(units[0]);
    assert_eq!((part, parts, first, last, total), (1, 2, 1, 4, 8));
    assert_eq!(results.len(), 4);
    let (part, parts, first, last, total, results) = tool_part(units[1]);
    assert_eq!((part, parts, first, last, total), (2, 2, 5, 8, 8));
    assert_eq!(results.len(), 4);
    for chunk in &chunks {
        assert!(estimate_token_length(&render_summarization_chunk(chunk)) <= budget);
    }
}

#[test]
fn slice_summarization_chunks_counts_part_one_narration_when_packing() {
    let model = Model::default();
    // Two ~100-token rounds fit a 250-token budget together, but not
    // once the ~80-token narration that rides with part 1 is counted.
    let narration = "n".repeat(320);
    let mut tool_calls = MessageContentToolCalls::new(tool_results(0..2, 140), narration.clone());
    tool_calls.merge(tool_results(2..4, 140), String::new());
    assert_eq!(tool_calls.round_starts, vec![2]);
    let messages = vec![tool_message(tool_calls)];
    let budget = 250;
    assert!(model.total_tokens(&messages) > budget);

    let chunks = slice_summarization_chunks(&model, &messages, budget);

    let units: Vec<&SummaryUnit<'_>> = chunks.iter().flatten().collect();
    assert_eq!(units.len(), 2, "narration pushes round 2 into its own part");
    let (part, parts, first, last, total, results) = tool_part(units[0]);
    assert_eq!((part, parts, first, last, total), (1, 2, 1, 2, 4));
    assert_eq!(results.len(), 2);
    match units[0] {
        SummaryUnit::ToolPart { text, .. } => assert_eq!(*text, Some(narration.as_str())),
        _ => panic!("expected a tool part"),
    }
    let (part, parts, first, last, total, results) = tool_part(units[1]);
    assert_eq!((part, parts, first, last, total), (2, 2, 3, 4, 4));
    assert_eq!(results.len(), 2);
    match units[1] {
        SummaryUnit::ToolPart { text, .. } => assert!(text.is_none()),
        _ => panic!("expected a tool part"),
    }
    for chunk in &chunks {
        assert!(estimate_token_length(&render_summarization_chunk(chunk)) <= budget);
    }
}

#[test]
fn slice_summarization_chunks_splits_oversized_round_by_result() {
    let model = Model::default();
    let messages = vec![tool_message(MessageContentToolCalls::new(
        tool_results(0..6, 400),
        String::new(),
    ))];

    let chunks = slice_summarization_chunks(&model, &messages, 120);

    let units: Vec<&SummaryUnit<'_>> = chunks.iter().flatten().collect();
    assert_eq!(units.len(), 6, "a round over budget splits per result");
    for (i, unit) in units.iter().enumerate() {
        let (part, parts, first, last, total, results) = tool_part(unit);
        assert_eq!(
            (part, parts, first, last, total),
            (i + 1, 6, i + 1, i + 1, 6)
        );
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0], Cow::Borrowed(_)));
    }
}

#[test]
fn slice_summarization_chunks_truncates_single_oversized_result_for_summary_only() {
    let model = Model::default();
    let messages = vec![tool_message(MessageContentToolCalls::new(
        tool_results(0..1, 4000),
        String::new(),
    ))];
    let before = serde_json::to_string(&messages[0]).unwrap();
    let budget = 200;

    let chunks = slice_summarization_chunks(&model, &messages, budget);

    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].len(), 1);
    let (part, parts, first, last, total, results) = tool_part(&chunks[0][0]);
    assert_eq!((part, parts, first, last, total), (1, 1, 1, 1, 1));
    let Cow::Owned(truncated) = &results[0] else {
        panic!("an oversized result must be a truncated copy");
    };
    let output = truncated.output.as_str().unwrap();
    assert!(output.starts_with("xxxx"));
    assert!(output.contains("chars omitted for summarization]"));
    assert!(
        summary_result_tokens(truncated) <= budget,
        "the truncated result must fit the budget"
    );
    assert_eq!(
        serde_json::to_string(&messages[0]).unwrap(),
        before,
        "truncation is for the summarizer only; the session message is untouched"
    );
}

#[test]
fn truncate_result_for_summary_bounds_oversized_arguments() {
    let result = ToolResult::new(
        ToolCall::new(
            "t".into(),
            json!({"content": "a".repeat(20_000)}),
            Some("id-0".into()),
        ),
        json!("tiny"),
    );
    let before = serde_json::to_string(&result).unwrap();
    let budget = 500;

    let truncated = truncate_result_for_summary(&result, budget);

    assert!(
        summary_result_tokens(&truncated) <= budget,
        "oversized arguments must be cut down when the output alone cannot fit"
    );
    assert!(
        truncated
            .call
            .arguments
            .as_str()
            .unwrap()
            .contains("chars omitted for summarization]")
    );
    assert_eq!(serde_json::to_string(&result).unwrap(), before);
}

#[test]
fn slice_summarization_chunks_splits_oversized_text_message() {
    let model = Model::default();
    // A 100-token budget is a 400-weight window; the two-byte 'é' straddles
    // byte 4400, so a byte-offset slicer would cut inside the character and
    // a weight-blind one would land it a window late.
    let text = format!("{}é{}", "y".repeat(4399), "z".repeat(3600));
    let messages = vec![text_message(MessageRole::Assistant, &text)];
    let budget = 100;

    let chunks = slice_summarization_chunks(&model, &messages, budget);

    let units: Vec<&SummaryUnit<'_>> = chunks.iter().flatten().collect();
    assert!(units.len() > 1);
    let mut rebuilt = String::new();
    for (i, unit) in units.iter().enumerate() {
        let SummaryUnit::TextPart {
            role,
            text,
            part,
            parts,
        } = unit
        else {
            panic!("expected a text part");
        };
        assert_eq!(*role, MessageRole::Assistant);
        assert_eq!((*part, *parts), (i + 1, units.len()));
        assert!(estimate_token_length(text) <= budget);
        rebuilt.push_str(text);
    }
    assert_eq!(rebuilt, text, "parts must cover the text exactly");
    let accented = units
        .iter()
        .find_map(|unit| match unit {
            SummaryUnit::TextPart { text, .. } if text.contains('é') => Some(*text),
            _ => None,
        })
        .expect("the accented character lands in exactly one part");
    assert_eq!(
        accented.chars().count(),
        399,
        "é weighs two so its window holds one fewer char"
    );
    for chunk in &chunks {
        assert_eq!(chunk.len(), 1, "budget-sized parts never share a chunk");
    }
}

#[test]
fn render_summarization_chunk_labels_partial_tool_transcripts() {
    let results = tool_results(0..2, 10);
    let units = vec![
        SummaryUnit::ToolPart {
            role: MessageRole::Tool,
            text: Some("looking around"),
            results: results.iter().map(Cow::Borrowed).collect(),
            part: 1,
            parts: 3,
            first: 1,
            last: 2,
            total: 6,
        },
        SummaryUnit::TextPart {
            role: MessageRole::Assistant,
            text: "half a reply",
            part: 2,
            parts: 2,
        },
    ];

    let rendered = render_summarization_chunk(&units);

    assert!(
        rendered.starts_with("TOOL [transcript part 1/3: results 1..2 of 6]: looking around\n[")
    );
    assert!(rendered.contains("\"id\":\"id-1\""));
    assert!(rendered.ends_with("ASSISTANT [part 2/2]: half a reply"));
}

#[test]
fn render_summarization_chunk_keeps_tool_transcripts() {
    let tool_calls = MessageContentToolCalls::new(
        vec![ToolResult::new(
            ToolCall::new(
                "fs_cat".to_string(),
                json!({"path": "notes.txt"}),
                Some("call-1".to_string()),
            ),
            json!("the file contents"),
        )],
        "reading the file".to_string(),
    );
    let messages = [
        text_message(MessageRole::User, "read notes.txt"),
        Message::new(MessageRole::Tool, MessageContent::ToolCalls(tool_calls)),
    ];
    let units: Vec<SummaryUnit<'_>> = messages.iter().map(SummaryUnit::Message).collect();

    let rendered = render_summarization_chunk(&units);

    assert!(rendered.contains("USER: read notes.txt"));
    assert!(rendered.contains("TOOL: "));
    assert!(rendered.contains("fs_cat"));
    assert!(rendered.contains("the file contents"));
}

#[test]
fn render_summarization_chunk_keeps_a_forced_reply() {
    let mut result = ToolResult::new(
        ToolCall::new("fs_cat".to_string(), json!({}), Some("call-1".to_string())),
        json!("the file contents"),
    );
    result.user_messages = vec!["status?".into()];
    result.forced_reply = Some("Halfway through the file.".into());
    let messages = [Message::new(
        MessageRole::Tool,
        MessageContent::ToolCalls(MessageContentToolCalls::new(vec![result], String::new())),
    )];
    let units: Vec<SummaryUnit<'_>> = messages.iter().map(SummaryUnit::Message).collect();

    let rendered = render_summarization_chunk(&units);

    assert!(
        rendered.contains("\"reply\":\"Halfway through the file.\""),
        "{rendered}"
    );
}

/// A tool message carrying reasoning payloads, as a long Claude session
/// stores them: empty thinking text, a large base64 signature, a redacted
/// block, a Gemini thought signature on the call and a Responses-API
/// reasoning item. `signature_chars` sizes each opaque payload.
fn tool_message_with_reasoning(signature_chars: usize) -> Message {
    let mut call = ToolCall::new(
        "fs_cat".to_string(),
        json!({"path": "notes.txt"}),
        Some("call-1".to_string()),
    );
    call.thought_signature = Some("G".repeat(signature_chars));
    let mut result = ToolResult::new(call, json!("the file contents"));
    result.thinking = vec![
        ThinkingBlock::Thinking {
            thinking: String::new(),
            signature: "S".repeat(signature_chars),
        },
        ThinkingBlock::RedactedThinking {
            data: "R".repeat(signature_chars),
        },
        ThinkingBlock::Thinking {
            thinking: "checked the path first".to_string(),
            signature: "T".repeat(signature_chars),
        },
        ThinkingBlock::Reasoning {
            id: "rs_1".into(),
            summary: json!([{"type": "summary_text", "text": "planned the read"}]),
            encrypted_content: Some("E".repeat(signature_chars)),
        },
    ];
    tool_message(MessageContentToolCalls::new(
        vec![result],
        "reading the file".to_string(),
    ))
}

/// The assertions shared by both render paths: every opaque payload of
/// `tool_message_with_reasoning` is gone and every readable part stays.
fn assert_opaque_payloads_dropped(rendered: &str) {
    assert!(rendered.contains("the file contents"), "{rendered}");
    assert!(
        rendered.contains("checked the path first"),
        "reasoning text is kept: {rendered}"
    );
    assert!(
        rendered.contains("planned the read"),
        "reasoning summary text is kept: {rendered}"
    );
    assert!(!rendered.contains("SSSS"), "signature leaked: {rendered}");
    assert!(
        !rendered.contains("RRRR"),
        "redacted data leaked: {rendered}"
    );
    assert!(!rendered.contains("TTTT"), "signature leaked: {rendered}");
    assert!(
        !rendered.contains("GGGG"),
        "thought signature leaked: {rendered}"
    );
    assert!(
        !rendered.contains("EEEE"),
        "encrypted reasoning leaked: {rendered}"
    );
    assert!(!rendered.contains("signature"), "{rendered}");
    assert!(!rendered.contains("thought_signature"), "{rendered}");
    assert!(!rendered.contains("encrypted_content"), "{rendered}");
    assert!(!rendered.contains("summary_text"), "{rendered}");
}

#[test]
fn render_summarization_chunk_drops_opaque_reasoning_payloads() {
    let message = tool_message_with_reasoning(64);
    let units = [SummaryUnit::Message(&message)];

    let rendered = render_summarization_chunk(&units);

    assert_opaque_payloads_dropped(&rendered);
    assert!(rendered.contains("fs_cat"), "{rendered}");
    assert!(rendered.contains("reading the file"), "{rendered}");
    assert!(!rendered.contains("round_starts"), "{rendered}");
}

#[test]
fn render_summarization_chunk_drops_payloads_from_tool_parts() {
    let message = tool_message_with_reasoning(64);
    let MessageContent::ToolCalls(tool_calls) = &message.content else {
        unreachable!()
    };
    let units = vec![SummaryUnit::ToolPart {
        role: MessageRole::Tool,
        text: Some("reading the file"),
        results: tool_calls.tool_results.iter().map(Cow::Borrowed).collect(),
        part: 1,
        parts: 1,
        first: 1,
        last: 1,
        total: 1,
    }];

    let rendered = render_summarization_chunk(&units);

    assert_opaque_payloads_dropped(&rendered);
}

fn user_message_with_image() -> Message {
    Message::new(
        MessageRole::User,
        MessageContent::Array(vec![
            MessageContentPart::Text {
                text: "what is in this picture?".into(),
            },
            MessageContentPart::ImageUrl {
                image_url: crate::client::ImageUrl {
                    url: format!("data:image/png;base64,{}", "Q".repeat(4_096)),
                },
            },
        ]),
    )
}

#[test]
fn render_summarization_chunk_lists_attachment_sources_without_base64() {
    let data = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo".repeat(64);
    let result = ToolResult::new(
        ToolCall::new(
            "fs_read".to_string(),
            json!({"path": "/tmp/chart.png"}),
            Some("call-1".to_string()),
        ),
        json!("read /tmp/chart.png"),
    )
    .with_attachments(vec![crate::function::ImageAttachment {
        source: "/tmp/chart.png".into(),
        mime_type: "image/png".into(),
        data: data.clone(),
    }]);
    let message = tool_message(MessageContentToolCalls::new(vec![result], String::new()));

    let rendered = render_summarization_chunk(&[SummaryUnit::Message(&message)]);

    assert!(
        rendered.contains(r#""images":["/tmp/chart.png"]"#),
        "{rendered}"
    );
    assert!(!rendered.contains(&data[..16]), "base64 leaked: {rendered}");
}

#[test]
fn render_summarization_chunk_renders_user_image_as_placeholder() {
    let message = user_message_with_image();

    let rendered = render_summarization_chunk(&[SummaryUnit::Message(&message)]);

    assert_eq!(rendered, "USER: what is in this picture? [image]");
}

/// Measured tokens cover the rendered content only; the `USER: ` label is
/// left out, as it is for text messages.
#[test]
fn render_summarization_chunk_image_message_matches_measured_tokens() {
    let message = user_message_with_image();

    let units = summary_units(&Model::default(), &message, usize::MAX);
    let rendered = render_summarization_chunk(&[SummaryUnit::Message(&message)]);

    assert_eq!(units.len(), 1);
    assert_eq!(
        units[0].1,
        estimate_token_length(rendered.strip_prefix("USER: ").unwrap())
    );
}

#[test]
fn slice_summarization_chunks_budget_ignores_opaque_reasoning_payloads() {
    let model = Model::default();
    let budget = 200;
    // The opaque payloads alone (5 x 4000 chars ~= 5000 estimated tokens)
    // dwarf the budget; the rendered transcript (~70 tokens) does not.
    let message = tool_message_with_reasoning(4_000);
    assert!(
        model.total_tokens(slice::from_ref(&message)) > budget,
        "fixture must look oversized to the live estimator"
    );

    let chunks = slice_summarization_chunks(&model, slice::from_ref(&message), budget);

    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].len(), 1);
    assert!(
        matches!(chunks[0][0], SummaryUnit::Message(_)),
        "a message whose only excess is signatures travels whole"
    );
    let rendered = render_summarization_chunk(&chunks[0]);
    assert!(
        estimate_token_length(&rendered) <= budget,
        "{}",
        rendered.len()
    );
}

#[test]
fn slice_summarization_chunks_truncation_renders_the_bytes_it_measured() {
    let model = Model::default();
    let budget = 200;
    // An oversized output on top of the opaque payloads: the result has
    // to be truncated for the summarizer, and the truncated copy must be
    // measured and rendered through the same serializer.
    let mut message = tool_message_with_reasoning(4_000);
    let MessageContent::ToolCalls(tool_calls) = &mut message.content else {
        unreachable!()
    };
    tool_calls.tool_results[0].output = json!(format!("the file contents {}", "x".repeat(4_000)));

    let chunks = slice_summarization_chunks(&model, slice::from_ref(&message), budget);

    assert_eq!(chunks.len(), 1, "{}", chunks.len());
    assert_eq!(chunks[0].len(), 1);
    let SummaryUnit::ToolPart { results, .. } = &chunks[0][0] else {
        panic!("an oversized result travels as a tool part");
    };
    assert!(
        matches!(results[0], Cow::Owned(_)),
        "the result is sent as a truncated copy"
    );
    assert!(summary_result_tokens(&results[0]) <= budget);
    let rendered = render_summarization_chunk(&chunks[0]);
    let measured = serde_json::to_string(&SummaryToolResult::from(results[0].as_ref())).unwrap();
    assert!(
        rendered.contains(&measured),
        "the transcript carries exactly the bytes the estimator measured: {rendered}"
    );
    assert!(
        rendered.contains("chars omitted for summarization]"),
        "{rendered}"
    );
    assert_opaque_payloads_dropped(&rendered);
}

#[test]
fn reasoning_summary_text_reads_summary_items_or_a_plain_string() {
    let items = json!([
        {"type": "summary_text", "text": "planned"},
        {"type": "summary_text", "text": "checked"},
    ]);
    assert_eq!(
        reasoning_summary_text(&items).as_deref(),
        Some("planned\nchecked")
    );
    assert_eq!(
        reasoning_summary_text(&json!("thought it over")).as_deref(),
        Some("thought it over")
    );
    assert!(reasoning_summary_text(&json!([])).is_none());
    assert!(reasoning_summary_text(&json!("")).is_none());
    assert!(reasoning_summary_text(&serde_json::Value::Null).is_none());
}

#[test]
#[serial]
fn compressing_a_session_writes_a_compression_ledger_line() {
    let guard = TestConfigDirGuard::new("usage-ledger-compression");
    let mut ctx = ctx_with_text_exchanges(1, 10);
    ctx.update_app_config(|app| app.usage_ledger = true);

    run_async(ctx.compress_session_impl(Some(0), |_: Input| async {
        Ok(ChatText {
            text: "summary".to_string(),
            usage: Some(usage_call(0)),
            estimate: UsageEstimate::default(),
            model: priced_model(),
        })
    }))
    .unwrap();

    let lines = ledger_lines(&guard);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["label"], "compression");
    assert_eq!(lines[0]["model"], priced_model().id());
    assert_eq!(lines[0]["input"], 100);
    assert_eq!(lines[0]["estimated"], false);
}

#[test]
fn compress_session_halves_chunk_budget_when_summarizer_rejects_a_chunk() {
    // ~8 x 150 estimated tokens: one or two chunks at the 1_200 budget,
    // several at 600.
    let mut ctx = ctx_with_text_exchanges(4, 600);
    let requests = std::cell::RefCell::new(Vec::new());
    let requests_ref = &requests;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |input: Input| async move {
                input.prepare_completion_data(input.role().model(), false)?;
                let mut requests = requests_ref.borrow_mut();
                requests.push(input.text());
                // The summarizer's tokenizer disagrees with the estimate
                // on the first chunk only.
                if requests.len() == 1 {
                    return Err(prompt_too_long_error());
                }
                Ok(ChatText::text_only(format!(
                    "folded-summary-{}",
                    requests.len()
                )))
            }),
        )
        .unwrap();

    let requests = requests.into_inner();
    assert!(
        requests.len() >= 3,
        "rejected chunk + at least two half-budget chunks, got {}",
        requests.len()
    );
    assert!(
        requests[0].contains("USER: msg-0") && requests[1].contains("USER: msg-0"),
        "the retry re-slices from the rejected chunk's first message"
    );
    assert!(
        requests[1].len() < requests[0].len(),
        "the retried chunk is smaller: {} vs {}",
        requests[1].len(),
        requests[0].len()
    );
    assert!(
        requests.last().unwrap().contains("ASSISTANT: reply-3"),
        "the fold still reaches the end of the history"
    );
    let session = ctx.session.as_ref().unwrap();
    assert!(
        session.messages()[0]
            .content
            .to_text()
            .contains(&format!("folded-summary-{}", requests.len())),
        "the session carries the last folded summary"
    );
    assert!(!session.compressed_messages().is_empty());
}

#[test]
fn compress_session_truncates_a_tool_result_the_halvings_cannot_split() {
    let mut ctx = ctx_with_text_exchanges(0, 0);
    // A single ~500-token tool result: it travels whole at 1_200 and at
    // 600 (an identical render), and only at 300 does the fold have to
    // truncate it for the summarizer.
    let input = Input::from_str(&ctx, "msg-0 asks", Some(Role::new("", "")))
        .unwrap()
        .merge_tool_results("reading the file".into(), tool_results(0..1, 2_000));
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&input, "reply-0 done")
        .unwrap();
    let messages = ctx.session.as_ref().unwrap().messages().to_vec();
    let truncating_budget = 1_200 / 4;

    let requests = fold_requests(&mut ctx, |requests| match requests.len() {
        1 => Err(prompt_too_long_error()),
        _ => Ok(()),
    })
    .unwrap();

    assert!(
        requests[0].contains("\"id\":\"id-0\"") && !requests[0].contains("omitted"),
        "the first attempt carries the whole result: {}",
        requests[0]
    );
    let truncated = requests[1..]
        .iter()
        .find(|request| request.contains("[transcript part 1/1: results 1..1 of 1]"))
        .expect("a later request carries the result as a tool part");
    assert!(
        truncated.contains("chars omitted for summarization]")
            && truncated.contains("reading the file"),
        "{truncated}"
    );
    assert!(
        requests.last().unwrap().contains("ASSISTANT: reply-0 done"),
        "the fold still reaches the end of the history"
    );
    let chunks = plan_summarization_chunks(&windowed_model(2_000), &messages, truncating_budget);
    let unit = chunks
        .iter()
        .flat_map(|(_, units)| units)
        .find(|unit| matches!(unit, SummaryUnit::ToolPart { .. }))
        .expect("the tool message splits into a tool part at the truncating budget");
    let (part, parts, first, last, total, results) = tool_part(unit);
    assert_eq!((part, parts, first, last, total), (1, 1, 1, 1, 1));
    assert_eq!(results.len(), 1);
    assert!(
        matches!(results[0], Cow::Owned(_)),
        "an oversized result is sent as a truncated copy"
    );
}

#[test]
fn compress_session_gives_up_without_resending_a_chunk_no_halving_can_shrink() {
    // One short exchange: it renders the same at every budget down to
    // 1/16, so after the single rejection the fold halves four times in
    // silence and surfaces the provider's error.
    let mut ctx = ctx_with_text_exchanges(1, 20);
    let calls = std::cell::Cell::new(0usize);
    let calls_ref = &calls;

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |_: Input| async move {
                calls_ref.set(calls_ref.get() + 1);
                Err::<ChatText, _>(prompt_too_long_error())
            }),
        )
        .unwrap_err();

    assert_eq!(calls.get(), 1, "an identical render is never re-sent");
    assert!(graph::is_context_overflow_error(&err), "{err:#}");
    let gave_up = format!("gave up after {SUMMARIZATION_BUDGET_HALVINGS} chunk-budget halvings");
    assert!(format!("{err:#}").contains(&gave_up), "{err:#}");
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .compressed_messages()
            .is_empty()
    );
}

#[test]
fn compress_session_gives_up_after_bounded_halvings() {
    let mut ctx = ctx_with_text_exchanges(4, 600);
    let calls = std::cell::Cell::new(0usize);
    let calls_ref = &calls;

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |_: Input| async move {
                calls_ref.set(calls_ref.get() + 1);
                Err::<ChatText, _>(prompt_too_long_error())
            }),
        )
        .unwrap_err();

    assert!(
        graph::is_context_overflow_error(&err),
        "the provider's rejection is what surfaces: {err:#}"
    );
    let gave_up = format!("gave up after {SUMMARIZATION_BUDGET_HALVINGS} chunk-budget halvings");
    assert!(format!("{err:#}").contains(&gave_up), "{err:#}");
    assert_eq!(
        calls.get(),
        SUMMARIZATION_BUDGET_HALVINGS as usize + 1,
        "one attempt per budget level, then stop"
    );
    let session = ctx.session.as_ref().unwrap();
    assert!(
        session.compressed_messages().is_empty(),
        "a failed compression leaves the session untouched"
    );
}

#[test]
fn compress_session_does_not_retry_non_overflow_errors() {
    let mut ctx = ctx_with_text_exchanges(4, 600);
    let calls = std::cell::Cell::new(0usize);
    let calls_ref = &calls;

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |_: Input| async move {
                calls_ref.set(calls_ref.get() + 1);
                Err::<ChatText, _>(anyhow!("rate limit reached"))
            }),
        )
        .unwrap_err();

    assert!(err.to_string().contains("rate limit reached"));
    assert!(
        !format!("{err:#}").contains("gave up"),
        "a non-overflow failure is not blamed on the budget: {err:#}"
    );
    assert_eq!(calls.get(), 1, "only an overflow earns a re-chunk");
}

#[test]
fn compression_records_the_answered_chunks_when_a_later_chunk_fails() {
    let mut ctx = ctx_with_text_exchanges(4, 600);
    let calls = std::cell::Cell::new(0usize);
    let calls_ref = &calls;

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |_: Input| async move {
                calls_ref.set(calls_ref.get() + 1);
                if calls_ref.get() > 1 {
                    return Err(anyhow!("rate limit reached"));
                }
                Ok(ChatText {
                    usage: Some(usage_call(0)),
                    model: priced_model(),
                    ..ChatText::text_only("summary of chunk 1")
                })
            }),
        )
        .unwrap_err();

    assert!(err.to_string().contains("rate limit reached"));
    assert_eq!(calls.get(), 2, "the fold reached a second chunk");
    let session = ctx.session.as_ref().unwrap();
    assert!(session.compressed_messages().is_empty());
    assert_eq!(session.usage_by_model()[&priced_model().id()].calls, 1);
    assert_eq!(session.token_usage().input_tokens, Some(100));
    assert!((session.cost() - 0.002).abs() < 1e-12, "{}", session.cost());
}

/// Raises each compression notice once on contexts carrying
/// `self_agent_id`, returning the start of each notice's text (without
/// the `Warning: ` prefix); `tag` makes every start unique to the caller.
fn raise_compression_notices(self_agent_id: Option<&str>, tag: &str) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let with_identity = |mut ctx: RequestContext| {
        ctx.self_agent_id = self_agent_id.map(str::to_string);
        if self_agent_id.is_none() {
            ctx.working_mode = WorkingMode::Repl;
        }
        ctx
    };

    let unusable = format!("nowhere-{tag}:model");
    let mut ctx = with_identity(ctx_with_text_exchanges(1, 10));
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            compression_model: Some(unusable.clone()),
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    runtime
        .block_on(ctx.compress_session_impl(Some(0), |_: Input| async {
            Ok(ChatText::text_only("summary"))
        }))
        .unwrap();

    // ~8 x 150 estimated tokens against the 1_200-token budget; the
    // summarizer rejects only the first chunk.
    let overflow = format!("prompt is too long: rejected-{tag}");
    let mut ctx = with_identity(ctx_with_text_exchanges(4, 600));
    let calls = std::cell::Cell::new(0usize);
    let calls_ref = &calls;
    let overflow_ref = &overflow;
    runtime
        .block_on(
            ctx.compress_session_impl(Some(0), move |_: Input| async move {
                calls_ref.set(calls_ref.get() + 1);
                if calls_ref.get() == 1 {
                    return Err(anyhow!("{overflow_ref}"));
                }
                Ok(ChatText::text_only("summary"))
            }),
        )
        .unwrap();

    let failing =
        Model::from_config("openai", &[ModelData::new(&format!("failing-{tag}"))]).remove(0);
    let ctx = with_identity(ctx_with_text_exchanges(1, 10));
    runtime
        .block_on(
            ctx.fetch_summary(Some(&failing), "request", &|_: Input| async {
                Err::<ChatText, _>(anyhow!("rate limit reached"))
            }),
        )
        .unwrap_err();

    vec![
        format!("compression model '{unusable}' could not be used ("),
        format!(
            "the summarizer rejected a ~1200-token chunk as too long ({overflow}); retrying with chunks of ~600 tokens or fewer"
        ),
        format!(
            "compression model 'openai:failing-{tag}' failed: rate limit reached; falling back to the current model '"
        ),
    ]
}

#[test]
#[serial]
fn compression_notices_in_a_child_go_to_the_warn_log_not_stderr() {
    install_log_collector();
    let _guard = HelperConfigDirGuard::new();
    let warns_before = warn_snapshot().len();
    let stderr_before = RequestContext::stderr_notices_snapshot().len();

    let notices = raise_compression_notices(Some("child"), "child-k3v");

    let warns: Vec<String> = warn_snapshot().into_iter().skip(warns_before).collect();
    let stderr: Vec<String> = RequestContext::stderr_notices_snapshot()
        .into_iter()
        .skip(stderr_before)
        .collect();
    for notice in &notices {
        assert_eq!(
            warns.iter().filter(|line| line.starts_with(notice)).count(),
            1,
            "{notice}: {warns:?}"
        );
        assert!(
            !stderr.iter().any(|line| line.contains(notice)),
            "{notice}: {stderr:?}"
        );
    }
}

#[test]
#[serial]
fn compression_notices_in_the_repl_go_to_stderr_not_the_warn_log() {
    install_log_collector();
    let warns_before = warn_snapshot().len();
    let stderr_before = RequestContext::stderr_notices_snapshot().len();

    let notices = raise_compression_notices(None, "repl-k3v");

    let warns: Vec<String> = warn_snapshot().into_iter().skip(warns_before).collect();
    let stderr: Vec<String> = RequestContext::stderr_notices_snapshot()
        .into_iter()
        .skip(stderr_before)
        .collect();
    for notice in &notices {
        let line = format!("Warning: {notice}");
        assert_eq!(
            stderr.iter().filter(|l| l.starts_with(&line)).count(),
            1,
            "{notice}: {stderr:?}"
        );
        assert!(
            !warns.iter().any(|l| l.contains(notice)),
            "{notice}: {warns:?}"
        );
    }
}

#[test]
#[serial]
fn child_compression_notices_name_the_child_session_or_else_the_agent_id() {
    install_log_collector();
    let mut ctx = ctx_with_text_exchanges(0, 0);
    ctx.self_agent_id = Some("agent-n4p".to_string());
    ctx.session
        .as_mut()
        .unwrap()
        .set_name("child-sess-n4p".to_string());
    ctx.compression_notice("named notice n4p".to_string());
    ctx.session.as_mut().unwrap().set_name(String::new());
    ctx.compression_notice("unnamed notice n4p".to_string());

    let warns = warn_snapshot();
    assert!(
        warns
            .iter()
            .any(|line| line == "named notice n4p (child session 'child-sess-n4p')"),
        "{warns:?}"
    );
    assert!(
        warns
            .iter()
            .any(|line| line == "unnamed notice n4p (child session 'agent-n4p')"),
        "{warns:?}"
    );
}

#[test]
fn plan_summarization_chunks_tags_each_chunk_with_its_first_message() {
    let model = Model::default();
    let messages: Vec<Message> = (0..6)
        .map(|i| text_message(MessageRole::User, &format!("m{i} {}", "x".repeat(400))))
        .collect();
    // ~100 tokens per message; a 250 budget packs two per chunk.
    let chunks = plan_summarization_chunks(&model, &messages, 250);

    let origins: Vec<usize> = chunks.iter().map(|(first, _)| *first).collect();
    assert_eq!(origins, vec![0, 2, 4], "{origins:?}");
    for (first, units) in &chunks {
        let SummaryUnit::Message(message) = &units[0] else {
            panic!("text messages travel whole at this budget");
        };
        assert!(std::ptr::eq(*message, &messages[*first]));
    }
}

#[test]
fn compress_session_sub_chunks_giant_tool_message_within_window() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let mut session = Session::default();
    // A 2_000-token window gives a 1_200-token chunk budget; the tool
    // message built below holds four ~1_140-token rounds.
    session.set_model(windowed_model(2_000));
    ctx.session = Some(session);
    let mut input = Input::from_str(&ctx, "do everything", Some(Role::new("", ""))).unwrap();
    for round in 0..4 {
        let ids = round * 10..(round + 1) * 10;
        input = input.merge_tool_results(String::new(), tool_results(ids, 400));
    }
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&input, "done")
        .unwrap();
    {
        let session = ctx.session.as_ref().unwrap();
        assert_eq!(session.messages().len(), 3);
        assert!(
            session.model().total_tokens(&session.messages()[1..2]) > 2_000,
            "the tool message alone must not fit the summarizer window"
        );
    }

    let requests = std::cell::RefCell::new(Vec::new());
    let requests_ref = &requests;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(None, move |input: Input| async move {
                // The real request pipeline, guard_max_input_tokens included.
                input.prepare_completion_data(input.role().model(), false)?;
                requests_ref.borrow_mut().push(input.text());
                Ok(ChatText::text_only(format!(
                    "folded-summary-{}",
                    requests_ref.borrow().len()
                )))
            }),
        )
        .unwrap();

    let requests = requests.into_inner();
    assert_eq!(requests.len(), 4, "one request per round-sized part");
    assert!(requests[0].contains("USER: do everything"));
    assert!(requests[0].contains("[transcript part 1/4: results 1..10 of 40]"));
    assert!(requests[3].contains("[transcript part 4/4: results 31..40 of 40]"));
    assert!(requests[3].contains("ASSISTANT: done"));
    for (i, request) in requests.iter().enumerate() {
        assert!(
            request.contains(&format!("\"id\":\"id-{}\"", i * 10)),
            "request {i} must carry its round's results"
        );
    }

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.messages().len(), 1);
    assert!(
        session.messages()[0]
            .content
            .to_text()
            .contains("folded-summary-4")
    );
}

#[test]
fn tool_call_units_tolerates_non_monotonic_round_starts() {
    let mut tool_calls = MessageContentToolCalls::new(tool_results(0..6, 400), String::new());
    tool_calls.round_starts = vec![5, 2];

    let units = tool_call_units(MessageRole::Tool, &tool_calls, 250);

    let covered: Vec<&str> = units
        .iter()
        .flat_map(|(unit, _)| tool_part(unit).5)
        .map(|result| result.call.id.as_deref().unwrap())
        .collect();
    let expected: Vec<String> = (0..6).map(|i| format!("id-{i}")).collect();
    assert_eq!(covered, expected, "every result exactly once, in order");
}

#[test]
fn maybe_autoname_session_returns_false_when_no_session() {
    let mut ctx = create_test_ctx();
    assert!(!ctx.maybe_autoname_session());
}

#[test]
#[serial]
fn session_compression_carries_loaded_skills_and_keeps_them_out_of_the_summary_input() {
    let _guard = HelperConfigDirGuard::new();
    write_skill("kept-skill", "", "KEPT-SKILL-BODY");
    write_skill("dropped-skill", "", "DROPPED-SKILL-BODY");
    write_skill("brief-skill", "auto_unload: true", "BRIEF-SKILL-BODY");
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    for name in ["kept-skill", "dropped-skill", "brief-skill"] {
        let input =
            Input::from_str(&ctx, &format!("load {name}"), Some(Role::new("", ""))).unwrap();
        let load = load_skill_tool_result(&mut ctx, name);
        let input = input.merge_tool_results(String::new(), vec![load]);
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&input, "loaded")
            .unwrap();
    }
    run_async(skill::handle_skill_tool(
        &mut ctx,
        "skill__unload",
        &json!({"name": "dropped-skill"}),
    ))
    .unwrap();
    let requests = std::cell::RefCell::new(Vec::new());
    let requests_ref = &requests;

    run_async(
        ctx.compress_session_impl(Some(0), move |input: Input| async move {
            requests_ref.borrow_mut().push(input.text());
            Ok(ChatText::text_only("summary"))
        }),
    )
    .unwrap();

    let requests = requests.into_inner();
    assert!(!requests.is_empty());
    for request in &requests {
        assert!(!request.contains("<skill name="), "{request}");
        assert!(!request.contains("KEPT-SKILL-BODY"), "{request}");
    }
    let system = ctx.session.as_ref().unwrap().messages()[0]
        .content
        .to_text();
    assert!(system.contains("<skill name=\"kept-skill\">"), "{system}");
    assert!(system.contains("KEPT-SKILL-BODY"), "{system}");
    assert!(!system.contains("DROPPED-SKILL-BODY"), "{system}");
    assert!(!system.contains("BRIEF-SKILL-BODY"), "{system}");
}

#[test]
#[serial]
fn compression_keeps_a_delivered_skill_body_across_save_and_resume() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    let input = Input::from_str(&ctx, "load it", None).unwrap();
    let load = load_echo_skill(&mut ctx);
    add_turn(
        &mut ctx,
        &input.merge_tool_results(String::new(), vec![load]),
    );
    let later = Input::from_str(&ctx, "later", None).unwrap();
    add_turn(&mut ctx, &later);
    run_async(ctx.compress_session_impl(Some(0), |_: Input| async {
        Ok(ChatText::text_only("summary"))
    }))
    .unwrap();

    save_and_resume(&mut ctx);

    assert!(ctx.skill_registry.is_loaded("grants-echo"));
    let session = ctx.session.as_ref().unwrap();
    let system = session.messages()[0].content.to_text();
    assert!(system.contains("<skill name=\"grants-echo\">"), "{system}");
    assert!(system.contains(ECHO_SKILL_BODY), "{system}");
    let next = Input::from_str(&ctx, "next", None).unwrap();
    let sent = claude_body(&next).to_string();
    assert_eq!(sent.matches(ECHO_SKILL_BODY).count(), 1, "{sent}");
}
