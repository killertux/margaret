//! The OpenRouter backend, built on the `openrouter-rs` SDK.
//!
//! Unlike the generic `llm` crate (see [`crate::convert`]), this SDK surfaces
//! **reasoning** deltas, which we forward as `llm/reasoningDelta`. Answer text
//! goes out as `llm/delta`; tool calls and usage are assembled from the stream's
//! terminal `Done` event. See `ARCHITECTURE.md` §9.
//!
//! Some upstream providers leak chain-of-thought into the *answer*, and
//! OpenRouter routes to different providers per request, so it's intermittent.
//! Two mechanisms guard against it: [`Dedup`] drops content deltas the provider
//! also streams verbatim on the reasoning channel (untagged mirroring, the common
//! case), and [`ThinkFilter`] strips `<think>…</think>` spans for providers that
//! wrap it. Either way reasoning lands only in the reasoning block.

use margaret_protocol::{
    llm::{CompleteParams, CompleteResult, Delta, Message, Role, ToolCall, ToolDef, Usage},
    methods,
};
use margaret_rpc::{Peer, RpcError};
use openrouter_rs::OpenRouterClient;
use openrouter_rs::api::chat::{ChatCompletionRequest, Message as OrMessage};
use openrouter_rs::types::stream::StreamEvent;
use openrouter_rs::types::{Role as OrRole, Tool as OrTool, ToolCall as OrToolCall};
use tokio_stream::StreamExt;

/// Run one completion via OpenRouter, streaming text and reasoning back to the
/// agent, and resolving with the assembled `{ content, tool_calls, usage }`.
pub async fn complete(
    peer: &Peer,
    api_key: String,
    params: CompleteParams,
) -> Result<CompleteResult, RpcError> {
    let client = OpenRouterClient::builder()
        .api_key(api_key)
        .build()
        .map_err(|e| RpcError::internal(format!("building OpenRouter client: {e}")))?;

    let messages: Vec<OrMessage> = params.messages.iter().map(to_or_message).collect();
    let tools: Vec<OrTool> = params.tools.iter().map(to_or_tool).collect();

    let mut builder = ChatCompletionRequest::builder();
    builder.model(params.model.clone()).messages(messages);
    if !tools.is_empty() {
        builder.tools(tools);
    }
    builder.enable_reasoning(); // ask for chain-of-thought deltas
    let request = builder
        .build()
        .map_err(|e| RpcError::internal(format!("building request: {e}")))?;

    let mut stream = client
        .stream_chat_completion_tool_aware(&request)
        .await
        .map_err(|e| RpcError::internal(format!("stream failed: {e}")))?;

    let stream_id = params.stream_id;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    let mut usage = None;
    // Two ways reasoning leaks into the answer, both handled here:
    //  - `Dedup` drops content deltas that the provider also streams verbatim on
    //    the reasoning channel (some providers mirror chain-of-thought into the
    //    content field untagged, one chunk at a time);
    //  - `ThinkFilter` strips `<think>…</think>` spans for providers that wrap it.
    let mut dedup = Dedup::default();
    let mut think = ThinkFilter::default();
    let mut saw_native_reasoning = false;

    while let Some(event) = stream.next().await {
        match event {
            StreamEvent::ContentDelta(text) => {
                for action in dedup.content(text) {
                    apply(
                        peer,
                        stream_id,
                        action,
                        &mut think,
                        &mut saw_native_reasoning,
                        &mut content,
                    )
                    .await;
                }
            }
            StreamEvent::ReasoningDelta(text) => {
                for action in dedup.reasoning(text) {
                    apply(
                        peer,
                        stream_id,
                        action,
                        &mut think,
                        &mut saw_native_reasoning,
                        &mut content,
                    )
                    .await;
                }
            }
            StreamEvent::Done {
                tool_calls: assembled,
                usage: reported,
                ..
            } => {
                tool_calls = assembled
                    .iter()
                    .map(|tc| ToolCall {
                        id: tc.id().to_string(),
                        name: tc.name().to_string(),
                        arguments: tc.arguments_json().to_string(),
                    })
                    .collect();
                usage = reported.map(|u| Usage {
                    prompt_tokens: u.prompt_tokens,
                    completion_tokens: u.completion_tokens,
                    total_tokens: u.total_tokens,
                });
                break;
            }
            StreamEvent::Error(err) => {
                return Err(RpcError::internal(format!("stream error: {err}")));
            }
            // Structured reasoning-detail blocks and any future variants aren't
            // rendered as plain text (`StreamEvent` is `#[non_exhaustive]`).
            _ => {}
        }
    }
    // Flush the held content delta, then any text the think-filter held back for
    // partial-tag detection (covers both the `Done` break and an early end).
    for action in dedup.finish() {
        apply(
            peer,
            stream_id,
            action,
            &mut think,
            &mut saw_native_reasoning,
            &mut content,
        )
        .await;
    }
    for segment in think.finish() {
        emit_segment(peer, stream_id, segment, saw_native_reasoning, &mut content).await;
    }

    Ok(CompleteResult {
        content,
        tool_calls,
        usage,
    })
}

/// Carry out one [`Dedup`] action: reasoning goes straight to the reasoning
/// block; answer text is run through the [`ThinkFilter`] (for the `<think>` case)
/// before reaching `llm/delta` and the assembled `content`.
async fn apply(
    peer: &Peer,
    stream_id: Option<u64>,
    action: Action,
    think: &mut ThinkFilter,
    saw_native_reasoning: &mut bool,
    content: &mut String,
) {
    match action {
        Action::Reasoning(text) => {
            *saw_native_reasoning = true;
            emit(peer, stream_id, methods::llm::REASONING_DELTA, text).await;
        }
        Action::Answer(text) => {
            for segment in think.feed(&text) {
                emit_segment(peer, stream_id, segment, *saw_native_reasoning, content).await;
            }
        }
    }
}

/// Route one filtered content segment: answer text goes to `llm/delta` and the
/// assembled `content`; `<think>` text goes to the reasoning block, but only if
/// the provider hasn't already populated it natively (else it is dropped — it is
/// a duplicate of the native reasoning).
async fn emit_segment(
    peer: &Peer,
    stream_id: Option<u64>,
    segment: Segment,
    saw_native_reasoning: bool,
    content: &mut String,
) {
    match segment {
        Segment::Answer(text) => {
            content.push_str(&text);
            emit(peer, stream_id, methods::llm::DELTA, text).await;
        }
        Segment::Think(text) if !saw_native_reasoning => {
            emit(peer, stream_id, methods::llm::REASONING_DELTA, text).await;
        }
        Segment::Think(_) => {} // duplicate of native reasoning — drop it
    }
}

/// Send a delta notification (text or reasoning), if this is a streaming call.
async fn emit(peer: &Peer, stream_id: Option<u64>, method: &str, text: String) {
    if let Some(stream_id) = stream_id {
        let _ = peer.notify(method, Delta { stream_id, text }).await;
    }
}

/// What to emit after de-duplicating a stream event.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Answer text (still subject to `<think>` filtering).
    Answer(String),
    /// Reasoning text for the reasoning block.
    Reasoning(String),
}

/// Drops content deltas that the provider also streams verbatim on the reasoning
/// channel. The SDK pushes a chunk's content delta immediately before its
/// reasoning delta, so a mirrored content delta is followed by an identical
/// reasoning delta. We hold each content delta one event: if the next event is
/// an identical reasoning delta, the content was a duplicate and is dropped;
/// otherwise it is flushed as answer text. Pure and unit-testable.
#[derive(Default)]
struct Dedup {
    /// A content delta awaiting its duplicate check.
    held: Option<String>,
}

impl Dedup {
    fn content(&mut self, text: String) -> Vec<Action> {
        // A second content delta proves the held one wasn't mirrored — flush it.
        let mut actions = Vec::new();
        if let Some(prev) = self.held.replace(text) {
            actions.push(Action::Answer(prev));
        }
        actions
    }

    fn reasoning(&mut self, text: String) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.held.as_deref() == Some(text.as_str()) {
            // The held content duplicates this reasoning — drop it.
            self.held = None;
        } else if let Some(prev) = self.held.take() {
            actions.push(Action::Answer(prev));
        }
        actions.push(Action::Reasoning(text));
        actions
    }

    fn finish(&mut self) -> Vec<Action> {
        self.held.take().map(Action::Answer).into_iter().collect()
    }
}

/// A classified slice of the content stream.
#[derive(Debug, PartialEq, Eq)]
enum Segment {
    /// Real answer text (outside any `<think>` span).
    Answer(String),
    /// Chain-of-thought text (inside a `<think>…</think>` span).
    Think(String),
}

/// Opening / closing markers for inline chain-of-thought in the content stream.
const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// A streaming state machine that separates answer text from inline
/// `<think>…</think>` chain-of-thought, robust to tags split across chunks.
#[derive(Default)]
struct ThinkFilter {
    /// True while inside a `<think>…</think>` span.
    inside: bool,
    /// Bytes held back because they might be the start of a split tag.
    pending: String,
}

impl ThinkFilter {
    /// Feed one content delta, returning the segments that can be emitted now.
    fn feed(&mut self, text: &str) -> Vec<Segment> {
        self.pending.push_str(text);
        let mut out = Vec::new();
        loop {
            let (marker, wrap): (&str, fn(String) -> Segment) = if self.inside {
                (THINK_CLOSE, Segment::Think)
            } else {
                (THINK_OPEN, Segment::Answer)
            };

            if let Some(i) = self.pending.find(marker) {
                if i > 0 {
                    out.push(wrap(self.pending[..i].to_string()));
                }
                self.pending.drain(..i + marker.len());
                self.inside = !self.inside;
                continue;
            }

            // No full marker: emit everything except a tail that could be the
            // start of one, which we hold until the next chunk.
            let hold = partial_tag_suffix(&self.pending, marker);
            let emit_to = self.pending.len() - hold;
            if emit_to > 0 {
                out.push(wrap(self.pending[..emit_to].to_string()));
                self.pending.drain(..emit_to);
            }
            break;
        }
        out
    }

    /// Flush whatever is held back when the stream ends (an unclosed tail is
    /// emitted on whichever side we're currently on).
    fn finish(&mut self) -> Vec<Segment> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let text = std::mem::take(&mut self.pending);
        vec![if self.inside {
            Segment::Think(text)
        } else {
            Segment::Answer(text)
        }]
    }
}

/// Length of the longest suffix of `s` that is a proper prefix of `tag` — the
/// bytes to hold back in case `tag` is split across chunk boundaries. `tag` is
/// ASCII, so the returned length always lands on a char boundary.
fn partial_tag_suffix(s: &str, tag: &str) -> usize {
    let max = (tag.len() - 1).min(s.len());
    (1..=max)
        .rev()
        .find(|&len| tag.as_bytes().starts_with(&s.as_bytes()[s.len() - len..]))
        .unwrap_or(0)
}

/// Map a protocol message to an OpenRouter SDK message.
fn to_or_message(message: &Message) -> OrMessage {
    match message.role {
        Role::System => OrMessage::new(OrRole::System, message.content.clone()),
        Role::User => OrMessage::new(OrRole::User, message.content.clone()),
        Role::Assistant if message.tool_calls.is_empty() => {
            OrMessage::new(OrRole::Assistant, message.content.clone())
        }
        Role::Assistant => {
            let calls = message
                .tool_calls
                .iter()
                .map(|tc| OrToolCall::new(tc.id.clone(), tc.name.clone(), tc.arguments.clone()))
                .collect();
            OrMessage::assistant_with_tool_calls(message.content.clone(), calls)
        }
        Role::Tool => OrMessage::tool_response(
            message.tool_call_id.as_deref().unwrap_or_default(),
            message.content.clone(),
        ),
    }
}

/// Map a protocol tool definition to an OpenRouter SDK tool.
fn to_or_tool(tool: &ToolDef) -> OrTool {
    OrTool::new(&tool.name, &tool.description, tool.input_schema.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the filter over a sequence of chunks and collect all segments
    /// (including the final flush).
    fn run(chunks: &[&str]) -> Vec<Segment> {
        let mut filter = ThinkFilter::default();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(filter.feed(chunk));
        }
        out.extend(filter.finish());
        out
    }

    fn answer(s: &str) -> Segment {
        Segment::Answer(s.to_string())
    }
    fn think(s: &str) -> Segment {
        Segment::Think(s.to_string())
    }

    #[test]
    fn passes_plain_answer_through() {
        assert_eq!(run(&["hello world"]), vec![answer("hello world")]);
    }

    #[test]
    fn splits_think_from_answer() {
        assert_eq!(
            run(&["<think>reasoning</think>the answer"]),
            vec![think("reasoning"), answer("the answer")]
        );
    }

    #[test]
    fn handles_tags_split_across_chunks() {
        // The `<think>` and `</think>` tags each straddle a chunk boundary.
        let segs = run(&["pre <thi", "nk>cot par", "t</thi", "nk> post"]);
        assert_eq!(
            segs,
            vec![
                answer("pre "),
                think("cot par"),
                think("t"),
                answer(" post"),
            ]
        );
    }

    #[test]
    fn answer_with_lone_angle_bracket_is_preserved() {
        assert_eq!(run(&["a < b > c"]), vec![answer("a < b > c")]);
    }

    #[test]
    fn unclosed_think_is_flushed_as_think() {
        assert_eq!(
            run(&["<think>still thinking"]),
            vec![think("still thinking")]
        );
    }

    /// Drive the deduper over a sequence of `(is_reasoning, text)` events and
    /// collect the resulting actions (including the final flush).
    fn dedup(events: &[(bool, &str)]) -> Vec<Action> {
        let mut d = Dedup::default();
        let mut out = Vec::new();
        for &(is_reasoning, text) in events {
            out.extend(if is_reasoning {
                d.reasoning(text.to_string())
            } else {
                d.content(text.to_string())
            });
        }
        out.extend(d.finish());
        out
    }

    fn act_answer(s: &str) -> Action {
        Action::Answer(s.to_string())
    }
    fn act_reasoning(s: &str) -> Action {
        Action::Reasoning(s.to_string())
    }

    #[test]
    fn dedup_passes_normal_reasoning_then_answer() {
        // Reasoning fully first, then the answer — nothing mirrored, nothing lost.
        let acts = dedup(&[(true, "thinking…"), (false, "the "), (false, "answer")]);
        assert_eq!(
            acts,
            vec![
                act_reasoning("thinking…"),
                act_answer("the "),
                act_answer("answer")
            ]
        );
    }

    #[test]
    fn dedup_drops_content_mirrored_on_the_reasoning_channel() {
        // The reported bug: each chunk streams the same text on content then
        // reasoning (content pushed first), then the real answer arrives.
        let acts = dedup(&[
            (true, "The user is"),     // reasoning-only first chunk
            (false, " just greeting"), // mirrored content…
            (true, " just greeting"),  // …confirmed a duplicate → dropped
            (false, " me."),
            (true, " me."),
            (false, "Hi! I'm Margaret"), // the real answer
        ]);
        assert_eq!(
            acts,
            vec![
                act_reasoning("The user is"),
                act_reasoning(" just greeting"),
                act_reasoning(" me."),
                act_answer("Hi! I'm Margaret"),
            ],
            "mirrored content is dropped; only the real answer survives"
        );
    }
}
