use super::{RequestContext, SUMMARIZATION_WINDOW_FALLBACK_TOKENS};
use crate::client::{Message, MessageContent, MessageRole, Model, ModelType, ThinkingBlock};
use crate::config::session::Session;
use crate::config::skill_registry::strip_skill_blocks;
use crate::config::usage_ledger::UsagePurpose;
use crate::config::{
    AppConfig, CREATE_TITLE_ROLE, ChatText, Input, MessageContentToolCalls, RoleLike,
    SUMMARIZATION_PROMPT, SUMMARY_CONTEXT_PROMPT,
};
use crate::function::{ToolCall, ToolResult};
use crate::graph;
use crate::utils::{AbortSignal, estimate_token_length};
use anyhow::{Result, anyhow, bail};
use log::warn;
use serde::Serialize;
use std::borrow::Cow;
use std::slice;
use std::time::Duration;

impl RequestContext {
    pub fn maybe_autoname_session(&mut self) -> bool {
        let save_default = self.app.config.save_session;
        if let Some(session) = self.session.as_mut()
            && session.resolved_save_session(save_default) == Some(true)
            && session.need_autoname()
        {
            session.set_autonaming(true);
            true
        } else {
            false
        }
    }

    pub(super) fn enabled_mcp_servers_for_current_scope(
        &self,
        app: &AppConfig,
        start_mcp_servers: bool,
    ) -> Option<Vec<String>> {
        if !start_mcp_servers || !app.mcp_server_support {
            return None;
        }
        if self.agent.is_some() {
            return self.agent_effective_mcp_servers();
        }
        if let Some(session) = self.session.as_ref() {
            return session.enabled_mcp_servers();
        }
        if let Some(role) = self.role.as_ref() {
            return role.enabled_mcp_servers();
        }
        app.enabled_mcp_servers.clone()
    }

    pub async fn bootstrap_tools(
        &mut self,
        app: &AppConfig,
        start_mcp_servers: bool,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        let enabled_mcp_servers =
            self.enabled_mcp_servers_for_current_scope(app, start_mcp_servers);

        self.rebuild_tool_scope(app, enabled_mcp_servers, abort_signal)
            .await
    }

    pub async fn compress_session(&mut self) -> Result<()> {
        self.compress_session_with(None).await
    }

    /// `keep_last_override` replaces the configured `compression_keep_last`
    /// for this one compression, so an operator can fold away a tail the
    /// configured policy would keep.
    pub async fn compress_session_with(&mut self, keep_last_override: Option<usize>) -> Result<()> {
        async fn timed_fetch(input: Input) -> Result<ChatText> {
            tokio::time::timeout(Duration::from_secs(120), input.fetch_chat_text())
                .await
                .map_err(|_| anyhow!("Compression LLM call timed out after 120 s"))?
        }

        #[cfg(test)]
        if let Some(fetch) = self.test_summary_fetch.clone() {
            let fetch = move |input: Input| {
                let summary = ChatText::text_only(fetch(&input.text()));
                async move { Ok(summary) }
            };
            return self.compress_session_impl(keep_last_override, fetch).await;
        }
        self.compress_session_impl(keep_last_override, timed_fetch)
            .await
    }

    /// The summarization flow with the LLM call injectable, so tests can
    /// capture and answer each chunk request without a network round trip.
    pub(super) async fn compress_session_impl<F, Fut>(
        &mut self,
        keep_last_override: Option<usize>,
        fetch: F,
    ) -> Result<()>
    where
        F: Fn(Input) -> Fut,
        Fut: Future<Output = Result<ChatText>>,
    {
        let Some(session) = self.session.as_ref() else {
            bail!("No session")
        };
        if !session.has_user_messages() {
            bail!("No need to compress since there are no messages in the session")
        }
        let session_window = session.model().max_input_tokens();

        let compression_model = match self
            .compression_model()
            .filter(|id| *id != self.current_model().id())
        {
            Some(model_id) => {
                match Model::retrieve_model(self.app.config.as_ref(), &model_id, ModelType::Chat) {
                    Ok(model) => Some(model),
                    Err(err) => {
                        self.compression_notice(format!(
                            "compression model '{model_id}' could not be used ({err}); falling back to the current model '{}' for session compression",
                            self.current_model().id()
                        ));
                        None
                    }
                }
            }
            None => None,
        };

        // Cap each chunk well below the summarizer's window so every request
        // (prior summary + chunk + prompt) fits, even for sessions that have
        // grown past the window itself.
        let window = compression_model
            .as_ref()
            .and_then(|model| model.max_input_tokens())
            .or(session_window)
            .unwrap_or(SUMMARIZATION_WINDOW_FALLBACK_TOKENS);
        let chunk_budget = (window as f32 * SUMMARIZATION_CHUNK_BUDGET_RATIO) as usize;

        let keep = self.compression_keep_policy(keep_last_override);
        let foldable = session.foldable_messages(keep);
        if foldable.is_empty() {
            let mut message =
                String::from("Nothing to compress: the kept tail is the whole session");
            if keep_last_override.is_none() && self.working_mode.is_repl() {
                let memory_tokens = self
                    .system_prompt_split
                    .lock()
                    .map_or(0, |split| split.memory_tokens);
                let system_tokens = session
                    .messages()
                    .first()
                    .filter(|first| first.role == MessageRole::System)
                    .map_or(0, |first| {
                        session.model().total_tokens(slice::from_ref(first))
                    });
                let hint = if memory_tokens > session.tokens().saturating_sub(system_tokens) {
                    format!(
                        "; the system prompt holds {memory_tokens} memory tokens, more than the conversation - prune memory or lower memory_facts_cap"
                    )
                } else {
                    String::from("; lower compression_keep_last or run `.compress session 0`")
                };
                message.push_str(&self.render_hints(&hint));
            }
            bail!(message);
        }

        let mut spent = Vec::new();
        let folded = self
            .fold_summary(
                session.model(),
                foldable,
                chunk_budget,
                compression_model.as_ref(),
                &fetch,
                &mut spent,
            )
            .await;
        // Every answered chunk was billed, so its usage counts even when a
        // later chunk fails the compression.
        for chat in spent {
            self.record_side_call_usage(
                UsagePurpose::Compression,
                &chat.model,
                chat.usage,
                chat.estimate,
            );
        }
        let summary = folded?;

        let summary_context_prompt = self
            .app
            .config
            .summary_context_prompt
            .clone()
            .unwrap_or_else(|| SUMMARY_CONTEXT_PROMPT.into());

        let todo_prefix =
            if self.auto_continue_config().enabled && !self.todo.list().model_view_is_empty() {
                format!(
                    "[ACTIVE TODO LIST]\n{}\n\n",
                    self.todo.list().render_for_model()
                )
            } else {
                String::new()
            };

        let loaded_before = self.skill_registry.loaded_names();
        let skills_section = self
            .skill_registry
            .fit_loaded_skills_for_compression(COMPRESSED_SKILLS_MAX_CHARS)
            .map(|section| format!("\n\n{section}"))
            .unwrap_or_default();
        if self.skill_registry.loaded_names() != loaded_before {
            self.sync_session_loaded_skills();
        }

        if let Some(session) = self.session.as_mut() {
            // The rebuilt system message carries the instructions of every
            // loaded skill except auto_unload ones, whose queued blocks must
            // still reach the next turn.
            let registry = &self.skill_registry;
            session.retain_skill_instructions(|name| {
                registry
                    .loaded_skills()
                    .any(|skill| skill.name() == name && skill.auto_unload())
            });
            session.compress(
                format!("{todo_prefix}{summary_context_prompt}{summary}{skills_section}"),
                keep,
            );
        }
        self.last_prompt_token_usage = None;
        self.valve_checkpoint_floor = None;
        self.discontinuous_last_message();
        Ok(())
    }

    /// Folds `foldable` forward, oldest chunk first: each call carries the
    /// summary of everything before it, and the summarization prompt
    /// instructs the model to merge that prior summary into the new one.
    /// Every answered call is pushed onto `spent`, whatever the outcome.
    ///
    /// The chunk budget is an estimate; the summarizer's tokenizer has the
    /// last word. When it rejects a chunk as too long, halve the budget and
    /// re-slice from the first message of the rejected chunk (the summary
    /// folded so far stays) rather than failing a compression that was only
    /// ever going to get harder to run.
    ///
    /// One halving may not change the slice at all: a message that fit whole
    /// at the old budget still fits whole at the new one. Such a re-render is
    /// not sent again (it can only repeat the rejection); instead the budget
    /// halves once more, until the message splits into parts or a tool
    /// result gets truncated for the summarizer.
    async fn fold_summary<F, Fut>(
        &self,
        session_model: &Model,
        foldable: &[Message],
        chunk_budget: usize,
        compression_model: Option<&Model>,
        fetch: &F,
        spent: &mut Vec<ChatText>,
    ) -> Result<String>
    where
        F: Fn(Input) -> Fut,
        Fut: Future<Output = Result<ChatText>>,
    {
        let prompt = self
            .app
            .config
            .summarization_prompt
            .clone()
            .unwrap_or_else(|| SUMMARIZATION_PROMPT.into());
        let mut summary = String::new();
        let mut budget = chunk_budget;
        let mut start = 0;
        let mut halvings = 0;
        let mut rejected: Option<(String, anyhow::Error)> = None;
        // Both callers sit behind the halving bound, so the count is never
        // zero here.
        let give_up = |err: anyhow::Error, halvings: u32| {
            err.context(format!(
                "session compression gave up after {halvings} chunk-budget halvings"
            ))
        };
        'fold: loop {
            let chunks = plan_summarization_chunks(session_model, &foldable[start..], budget);
            for (first_message, units) in &chunks {
                // Loaded skills come back whole in the rebuilt system
                // message, so the summary need not carry their instructions.
                let chunk = strip_skill_blocks(&render_summarization_chunk(units));
                if let Some((rejected_chunk, err)) = rejected.take()
                    && chunk == rejected_chunk
                {
                    if halvings >= SUMMARIZATION_BUDGET_HALVINGS {
                        return Err(give_up(err, halvings));
                    }
                    halvings += 1;
                    budget /= 2;
                    rejected = Some((rejected_chunk, err));
                    continue 'fold;
                }
                let request = compose_summarization_request(&prompt, &summary, &chunk);
                match self.fetch_summary(compression_model, &request, fetch).await {
                    Ok(next) => {
                        summary = next.text.clone();
                        spent.push(next);
                    }
                    Err(err)
                        if halvings < SUMMARIZATION_BUDGET_HALVINGS
                            && graph::is_context_overflow_error(&err) =>
                    {
                        halvings += 1;
                        start += first_message;
                        let previous = budget;
                        budget /= 2;
                        self.compression_notice(format!(
                            "the summarizer rejected a ~{previous}-token chunk as too long ({err:#}); retrying with chunks of ~{budget} tokens or fewer"
                        ));
                        rejected = Some((chunk, err));
                        continue 'fold;
                    }
                    Err(err) if graph::is_context_overflow_error(&err) => {
                        return Err(give_up(err, halvings));
                    }
                    Err(err) => return Err(err),
                }
            }
            return Ok(summary);
        }
    }

    /// One summarization request: the configured compression model first,
    /// then the session's own model if that fails for any reason *other*
    /// than the request being too long. An overflow is a property of the
    /// chunk, not the model, when the budget was sized from the compression
    /// model's window, so it goes straight back to the caller to re-chunk
    /// instead of being re-sent to a window that is, at best, no larger.
    /// When that window is unknown the budget came from the session model's
    /// window instead, and the compression model is the likelier culprit, so
    /// an overflow falls back like any other failure.
    pub(super) async fn fetch_summary<F, Fut>(
        &self,
        compression_model: Option<&Model>,
        request: &str,
        fetch: &F,
    ) -> Result<ChatText>
    where
        F: Fn(Input) -> Fut,
        Fut: Future<Output = Result<ChatText>>,
    {
        let Some(model) = compression_model else {
            return fetch(Input::detached_text(self, request)).await;
        };
        let mut input = Input::detached_text(self, request);
        input.set_role_model(model.clone());
        match fetch(input).await {
            Ok(summary) => Ok(summary),
            Err(err)
                if model.max_input_tokens().is_some() && graph::is_context_overflow_error(&err) =>
            {
                Err(err)
            }
            Err(err) => {
                self.compression_notice(format!(
                    "compression model '{}' failed: {err}; falling back to the current model '{}' for session compression",
                    model.id(),
                    self.current_model().id()
                ));
                fetch(Input::detached_text(self, request)).await
            }
        }
    }

    /// A child agent has no terminal of its own, so its compression notices
    /// go to the log rather than onto the parent's stderr, naming the child
    /// session (or the agent id when none is named) so a reader of a log
    /// shared by several children can tell whose notice it is.
    pub(super) fn compression_notice(&self, text: String) {
        if let Some(agent_id) = self.self_agent_id.as_deref() {
            let name = self
                .session
                .as_ref()
                .map(Session::name)
                .filter(|name| !name.is_empty())
                .unwrap_or(agent_id);
            warn!("{text} (child session '{name}')");
            return;
        }
        let line = format!("Warning: {text}");
        eprintln!("{line}");
        #[cfg(test)]
        Self::stderr_notices()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(line);
    }

    /// Every line `compression_notice` wrote to stderr. A global rather than
    /// a thread-local because compression is async and may resume on another
    /// thread; tests filter on a marker unique to them.
    #[cfg(test)]
    fn stderr_notices() -> &'static std::sync::Mutex<Vec<String>> {
        static NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        &NOTICES
    }

    #[cfg(test)]
    pub(super) fn stderr_notices_snapshot() -> Vec<String> {
        Self::stderr_notices()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn autoname_session(&mut self, app: &AppConfig) -> Result<()> {
        let text = match self
            .session
            .as_ref()
            .and_then(|session| session.chat_history_for_autonaming())
        {
            Some(v) => v,
            None => bail!("No chat history"),
        };
        let role = self.retrieve_role(app, CREATE_TITLE_ROLE)?;
        let input = Input::from_str(self, &text, Some(role))?;
        let chat = input.fetch_chat_text().await?;
        self.record_side_call_usage(
            UsagePurpose::Autoname,
            &chat.model,
            chat.usage,
            chat.estimate,
        );
        if let Some(session) = self.session.as_mut() {
            session.set_autoname(&chat.text);
        }
        Ok(())
    }
}

/// Share of the summarizer's window a single history chunk may occupy; the
/// rest is headroom for the summarization prompt, the folded-forward prior
/// summary, and the response.
pub(in crate::config) const SUMMARIZATION_CHUNK_BUDGET_RATIO: f32 = 0.6;

/// How many times the chunk budget is halved after the summarizer rejects a
/// chunk as too long before compression gives up. Four halvings take the
/// budget to 1/16 of its start, far below any realistic gap between the
/// local chars/4 estimate and a provider's tokenizer.
pub(super) const SUMMARIZATION_BUDGET_HALVINGS: u32 = 4;

/// Room for loaded skills' instructions in the system message a compression
/// rebuilds, about 25k tokens.
const COMPRESSED_SKILLS_MAX_CHARS: usize = 100_000;

/// Room reserved inside a truncated result's budget for the omission marker
/// and JSON escaping of the kept prefix.
const SUMMARY_TRUNCATION_RESERVE_TOKENS: usize = 16;

/// One summarizer-sized piece of history. A message that fits the chunk
/// budget travels whole; one that does not is split along tool-call rounds,
/// then results, then characters, so that a single tool-loop message can
/// never make a summarization request larger than its window.
pub(in crate::config) enum SummaryUnit<'a> {
    Message(&'a Message),
    ToolPart {
        role: MessageRole,
        text: Option<&'a str>,
        results: Vec<Cow<'a, ToolResult>>,
        part: usize,
        parts: usize,
        first: usize,
        last: usize,
        total: usize,
    },
    TextPart {
        role: MessageRole,
        text: &'a str,
        part: usize,
        parts: usize,
    },
}

/// Splits `messages` into consecutive runs of units whose estimated tokens
/// each stay within `budget`, each run tagged by the index into `messages`
/// of the first message it draws from. Units are never split further, so a
/// single unit over budget (a truncated result at a tiny budget) forms its
/// own run. A chunk the summarizer rejects is re-sliced from its first
/// message at a smaller budget; a message split across chunks therefore has
/// its earlier parts re-sent, which the merge-into-prior-summary prompt
/// absorbs.
pub(in crate::config) fn plan_summarization_chunks<'a>(
    model: &Model,
    messages: &'a [Message],
    budget: usize,
) -> Vec<(usize, Vec<SummaryUnit<'a>>)> {
    let mut chunks = vec![];
    let mut chunk = vec![];
    let mut chunk_first_message = 0;
    let mut tokens = 0;
    for (index, message) in messages.iter().enumerate() {
        for (unit, unit_tokens) in summary_units(model, message, budget) {
            if !chunk.is_empty() && tokens + unit_tokens > budget {
                chunks.push((chunk_first_message, std::mem::take(&mut chunk)));
                tokens = 0;
            }
            if chunk.is_empty() {
                chunk_first_message = index;
            }
            chunk.push(unit);
            tokens += unit_tokens;
        }
    }
    if !chunk.is_empty() {
        chunks.push((chunk_first_message, chunk));
    }
    chunks
}

pub(super) fn summary_units<'a>(
    model: &Model,
    message: &'a Message,
    budget: usize,
) -> Vec<(SummaryUnit<'a>, usize)> {
    // Tool-call messages are measured as the summarizer will see them (see
    // `SummaryToolResult`), not as the live request carries them.
    let message_tokens = match &message.content {
        MessageContent::ToolCalls(tool_calls) => summary_tool_calls_tokens(tool_calls),
        MessageContent::Array(_) => {
            estimate_token_length(&message.content.to_text_with_image_placeholders())
        }
        _ => model.total_tokens(slice::from_ref(message)),
    };
    if message_tokens <= budget {
        return vec![(SummaryUnit::Message(message), message_tokens)];
    }
    match &message.content {
        MessageContent::ToolCalls(tool_calls) if !tool_calls.tool_results.is_empty() => {
            tool_call_units(message.role, tool_calls, budget)
        }
        MessageContent::Text(text) => text_units(message.role, text, budget),
        _ => vec![(SummaryUnit::Message(message), message_tokens)],
    }
}

pub(super) fn tool_call_units<'a>(
    role: MessageRole,
    tool_calls: &'a MessageContentToolCalls,
    budget: usize,
) -> Vec<(SummaryUnit<'a>, usize)> {
    let results = &tool_calls.tool_results;
    let total = results.len();
    // `round_starts` comes from session YAML an operator may have edited, so
    // only strictly increasing interior starts are trusted as round seams.
    let mut bounds = vec![0];
    for &start in &tool_calls.round_starts {
        if start < total && bounds.last().is_some_and(|&last| last < start) {
            bounds.push(start);
        }
    }
    bounds.push(total);

    // Pieces are the smallest things that travel together: a whole round
    // when it fits, else each result, truncated when even one is too big.
    let mut pieces: Vec<(usize, Vec<Cow<'a, ToolResult>>, usize)> = vec![];
    for window in bounds.windows(2) {
        let (start, end) = (window[0], window[1]);
        let round = &results[start..end];
        let round_tokens: usize = round.iter().map(summary_result_tokens).sum();
        if round_tokens <= budget {
            pieces.push((
                start,
                round.iter().map(Cow::Borrowed).collect(),
                round_tokens,
            ));
            continue;
        }
        for (offset, result) in round.iter().enumerate() {
            let tokens = summary_result_tokens(result);
            let piece = if tokens <= budget {
                (start + offset, vec![Cow::Borrowed(result)], tokens)
            } else {
                let truncated = truncate_result_for_summary(result, budget);
                let tokens = summary_result_tokens(&truncated);
                (start + offset, vec![Cow::Owned(truncated)], tokens)
            };
            pieces.push(piece);
        }
    }

    // The narration travels with part 1, so it counts toward that part's
    // budget from the start.
    let narration = (!tool_calls.text.is_empty()).then_some(tool_calls.text.as_str());
    let narration_tokens = narration.map_or(0, estimate_token_length);
    let mut groups: Vec<(usize, Vec<Cow<'a, ToolResult>>, usize)> = vec![];
    for (first, piece, piece_tokens) in pieces {
        match groups.last_mut() {
            Some((_, group, tokens)) if *tokens + piece_tokens <= budget => {
                group.extend(piece);
                *tokens += piece_tokens;
            }
            Some(_) => groups.push((first, piece, piece_tokens)),
            None => groups.push((first, piece, narration_tokens + piece_tokens)),
        }
    }

    let parts = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(i, (first, group, tokens))| {
            let unit = SummaryUnit::ToolPart {
                role,
                text: narration.filter(|_| i == 0),
                last: first + group.len(),
                results: group,
                part: i + 1,
                parts,
                first: first + 1,
                total,
            };
            (unit, tokens)
        })
        .collect()
}

/// A copy of `result` whose output (and, if that alone cannot fit, its call
/// arguments) is cut down so the summarizer can see its head; the session's
/// own message is left untouched.
pub(super) fn truncate_result_for_summary(result: &ToolResult, budget: usize) -> ToolResult {
    let mut truncated = result.clone();
    let output = summary_field_text(&result.output);
    let fits = truncate_field_for_summary(&mut truncated, &output, budget, |result, text| {
        result.output = serde_json::Value::String(text)
    });
    if fits {
        return truncated;
    }
    let arguments = summary_field_text(&result.call.arguments);
    truncate_field_for_summary(&mut truncated, &arguments, budget, |result, text| {
        result.call.arguments = serde_json::Value::String(text)
    });
    truncated
}

fn summary_field_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Writes a head of `text` into `truncated` via `place`, halving the head
/// until the whole result fits `budget`; returns whether it ever did.
fn truncate_field_for_summary(
    truncated: &mut ToolResult,
    text: &str,
    budget: usize,
    place: impl Fn(&mut ToolResult, String),
) -> bool {
    place(truncated, String::new());
    let overhead = summary_result_tokens(truncated) + SUMMARY_TRUNCATION_RESERVE_TOKENS;
    let mut weighted_limit = budget.saturating_sub(overhead) * 4;
    loop {
        let cut = prefix_within_weight(text, weighted_limit);
        let omitted = text[cut..].chars().count();
        place(
            truncated,
            format!(
                "{}[… {omitted} chars omitted for summarization]",
                &text[..cut]
            ),
        );
        if summary_result_tokens(truncated) <= budget {
            return true;
        }
        if weighted_limit == 0 {
            return false;
        }
        weighted_limit /= 2;
    }
}

/// Byte length of the longest prefix of `text` whose token-estimate weight
/// (1 per ASCII char, 2 otherwise) stays within `limit`.
fn prefix_within_weight(text: &str, limit: usize) -> usize {
    let mut weight = 0;
    for (index, c) in text.char_indices() {
        weight += if c.is_ascii() { 1 } else { 2 };
        if weight > limit {
            return index;
        }
    }
    text.len()
}

fn text_units<'a>(
    role: MessageRole,
    text: &'a str,
    budget: usize,
) -> Vec<(SummaryUnit<'a>, usize)> {
    let weighted_limit = budget * 4;
    let mut windows = vec![];
    let mut rest = text;
    while !rest.is_empty() {
        let first_char = rest.chars().next().map_or(0, char::len_utf8);
        let cut = prefix_within_weight(rest, weighted_limit).max(first_char);
        windows.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    let parts = windows.len();
    windows
        .into_iter()
        .enumerate()
        .map(|(i, window)| {
            let unit = SummaryUnit::TextPart {
                role,
                text: window,
                part: i + 1,
                parts,
            };
            (unit, estimate_token_length(window))
        })
        .collect()
}

fn summary_role_label(role: MessageRole) -> &'static str {
    match role {
        MessageRole::System => "SYSTEM",
        MessageRole::Assistant => "ASSISTANT",
        MessageRole::User => "USER",
        MessageRole::Tool => "TOOL",
    }
}

/// The summarizer's view of a tool result: the call, its output, any
/// narration, and whatever reasoning *text* the provider exposed, but none
/// of the opaque reasoning payloads. Thinking signatures, redacted-thinking
/// data, encrypted reasoning and thought signatures are provider-side
/// proofs: megabytes of base64 per long session that tokenize several times
/// denser than the chars/4 estimate and tell the summary nothing. The API
/// does not count signature bytes of prior turns as input tokens; dropped
/// into a text transcript they inflate a chunk the estimator sized as "safe"
/// far past the summarizer's window (observed: a 440k-estimate chunk
/// rejected as 1.02M tokens, 40% of its bytes being signatures).
/// Image attachments appear only as their `source` labels; their base64
/// would be the same kind of dead weight.
#[derive(Serialize)]
pub(super) struct SummaryToolResult<'a> {
    call: SummaryToolCall<'a>,
    output: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    thinking: Vec<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<&'a str>,
}

impl<'a> From<&'a ToolResult> for SummaryToolResult<'a> {
    fn from(result: &'a ToolResult) -> Self {
        let ToolResult {
            call,
            output,
            text,
            thinking,
            attachments,
            user_messages: _,
            user_images: _,
            user_message_images: _,
            forced_reply,
            unanswered_user_messages: _,
        } = result;
        let thinking = thinking
            .iter()
            .filter_map(|block| match block {
                ThinkingBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                    Some(Cow::Borrowed(thinking.as_str()))
                }
                ThinkingBlock::Reasoning { summary, .. } => reasoning_summary_text(summary),
                _ => None,
            })
            .collect();
        Self {
            call: call.into(),
            output,
            text: text.as_deref(),
            thinking,
            images: attachments.iter().map(|a| a.source.as_str()).collect(),
            reply: forced_reply.as_deref(),
        }
    }
}

/// The readable part of a Responses-API reasoning summary: the `text` of
/// each summary item, or the summary itself when it is a plain string.
pub(super) fn reasoning_summary_text(summary: &serde_json::Value) -> Option<Cow<'_, str>> {
    let text = match summary {
        serde_json::Value::Array(items) => Cow::Owned(
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(|text| text.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        serde_json::Value::String(text) => Cow::Borrowed(text.as_str()),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// `ToolCall` without its thought signature. Destructuring the source in
/// `from` is deliberate: a new opaque field on `ToolCall` must be dropped or
/// projected here before the code compiles again.
#[derive(Serialize)]
struct SummaryToolCall<'a> {
    name: &'a str,
    arguments: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
}

impl<'a> From<&'a ToolCall> for SummaryToolCall<'a> {
    fn from(call: &'a ToolCall) -> Self {
        let ToolCall {
            name,
            arguments,
            id,
            thought_signature: _,
        } = call;
        Self {
            name,
            arguments,
            id: id.as_deref(),
        }
    }
}

/// `SummaryToolResult` for a whole tool-call message; `sequence` and
/// `round_starts` are request-shaping bookkeeping, not facts to summarize.
#[derive(Serialize)]
struct SummaryToolCalls<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    text: &'a str,
    tool_results: Vec<SummaryToolResult<'a>>,
}

impl<'a> From<&'a MessageContentToolCalls> for SummaryToolCalls<'a> {
    fn from(tool_calls: &'a MessageContentToolCalls) -> Self {
        let MessageContentToolCalls {
            tool_results,
            text,
            sequence: _,
            round_starts: _,
        } = tool_calls;
        Self {
            text,
            tool_results: tool_results.iter().map(SummaryToolResult::from).collect(),
        }
    }
}

/// Estimated tokens of `result` as `render_summarization_chunk` will emit
/// it. The chunk budget must be measured on the same bytes it governs.
pub(super) fn summary_result_tokens(result: &ToolResult) -> usize {
    serde_json::to_string(&SummaryToolResult::from(result))
        .map(|json| estimate_token_length(&json))
        .unwrap_or_default()
}

/// `summary_result_tokens` for a whole tool-call message.
fn summary_tool_calls_tokens(tool_calls: &MessageContentToolCalls) -> usize {
    serde_json::to_string(&SummaryToolCalls::from(tool_calls))
        .map(|json| estimate_token_length(&json))
        .unwrap_or_default()
}

/// Renders units as a role-prefixed transcript for the summarizer. Tool
/// transcripts are serialized rather than dropped (their results often carry
/// the facts the summary must preserve), but through `SummaryToolResult`, so
/// opaque reasoning payloads never reach the prompt.
pub(in crate::config) fn render_summarization_chunk(units: &[SummaryUnit<'_>]) -> String {
    units
        .iter()
        .map(|unit| match unit {
            SummaryUnit::Message(message) => {
                let content = match &message.content {
                    MessageContent::ToolCalls(tool_calls) => {
                        serde_json::to_string(&SummaryToolCalls::from(tool_calls))
                            .unwrap_or_else(|_| tool_calls.text.clone())
                    }
                    content => content.to_text_with_image_placeholders(),
                };
                format!("{}: {content}", summary_role_label(message.role))
            }
            SummaryUnit::ToolPart {
                role,
                text,
                results,
                part,
                parts,
                first,
                last,
                total,
            } => {
                let mut rendered = format!(
                    "{} [transcript part {part}/{parts}: results {first}..{last} of {total}]: ",
                    summary_role_label(*role)
                );
                let results: Vec<SummaryToolResult<'_>> = results
                    .iter()
                    .map(|result| SummaryToolResult::from(result.as_ref()))
                    .collect();
                let body = match serde_json::to_string(&results) {
                    Ok(json) => match text {
                        Some(text) => format!("{text}\n{json}"),
                        None => json,
                    },
                    Err(_) => text.unwrap_or("[results unserializable]").to_string(),
                };
                rendered.push_str(&body);
                rendered
            }
            SummaryUnit::TextPart {
                role,
                text,
                part,
                parts,
            } => format!(
                "{} [part {part}/{parts}]: {text}",
                summary_role_label(*role)
            ),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn compose_summarization_request(
    prompt: &str,
    prior_summary: &str,
    chunk: &str,
) -> String {
    if prior_summary.is_empty() {
        format!("{chunk}\n\n{prompt}")
    } else {
        format!("{SUMMARY_CONTEXT_PROMPT}{prior_summary}\n\n{chunk}\n\n{prompt}")
    }
}

#[cfg(test)]
mod tests;
