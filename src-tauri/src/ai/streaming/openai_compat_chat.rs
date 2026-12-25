//! Shared streaming engine for OpenAI-compat chat-with-tools providers.
//!
//! Before this module, every OpenAI-compat provider (`openrouter`, `ollama`,
//! and soon `openai_direct` / `anthropic_compat`) shipped its own copy of:
//!
//! 1. Spawn a tokio task that owns the response stream.
//! 2. Drain SSE events via `SseEvents`.
//! 3. Per `data:` line: parse `ToolsStreamChunk`, surface errors, route
//!    text fragments to both the user-facing `ai:chunk` channel and the
//!    agent loop's `StreamEvent::TextChunk`.
//! 4. Accumulate tool-call deltas per `index` into a `BTreeMap<usize,
//!    PartialCall>`. Args parse only after `finish_reason` arrives
//!    (Anthropic-via-OpenRouter interleaves metadata mid-stream).
//! 5. Flush: synthesize call ids for providers that omit them, emit
//!    `StreamEvent::ToolCall` per accumulated call, then `StreamEvent::Stop`
//!    with the right `StopReason`.
//!
//! That whole block was ~130 LoC, byte-identical across openrouter + ollama
//! after Steps 1–4 of AUDIT-057. Each provider now just builds the request
//! (auth, URL, attribution headers, max_tokens) and hands the response to
//! `spawn_openai_compat_chat`. Adding a fourth provider is now ~30 LoC of
//! auth + URL plumbing instead of another ~200 LoC of copy-paste.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tauri::AppHandle;
use tauri_specta::Event;

use crate::events;

use super::consumer::SseEvents;
use super::{
    limit_error, too_many_tool_calls_error, ByteCounter, MAX_STREAMED_TEXT_BYTES,
    MAX_STREAMED_TOOL_ARG_BYTES, MAX_STREAMED_TOOL_CALLS,
};
use crate::ai::tool_protocol::{StopReason, StreamEvent, ToolCall as ProtoToolCall};
use crate::ai::tool_translator::openai_compat::{
    PartialCall, ToolsDeltaCall, ToolsStreamChunk, REASONING_DETAILS_KEY,
};

/// Channel capacity for `StreamEvent` delivery. Small enough to
/// backpressure a runaway stream, large enough that normal token-rate
/// doesn't block.
const CHANNEL_CAPACITY: usize = 16;

/// Per-`index` accumulator for OpenAI-style tool-call deltas, with a hard bound
/// (review AT-6). The arguments of every call are held until the stream ends, so
/// without a cap a stream that never stops sending `arguments` fragments, or
/// sends a fresh `index` with every delta, grows this without limit.
#[derive(Default)]
struct ToolCallAccumulator {
    /// index → accumulated call. BTreeMap so a flush iterates in index order,
    /// matching the model's intent.
    partials: std::collections::BTreeMap<usize, PartialCall>,
    /// Bytes of id + name + argument fragments received so far, all calls.
    bytes: usize,
}

impl ToolCallAccumulator {
    /// Fold one delta in. `Err` carries the user-visible reason the reply must
    /// be stopped (too many calls, or too much argument data).
    fn apply(&mut self, delta: ToolsDeltaCall) -> Result<(), String> {
        let index = self.resolve_index(&delta);
        if !self.partials.contains_key(&index) && self.partials.len() >= MAX_STREAMED_TOOL_CALLS {
            return Err(too_many_tool_calls_error());
        }
        let incoming = delta.id.as_ref().map_or(0, String::len)
            + delta.function.as_ref().map_or(0, |f| {
                f.name.as_ref().map_or(0, String::len) + f.arguments.as_ref().map_or(0, String::len)
            });
        if self.bytes.saturating_add(incoming) > MAX_STREAMED_TOOL_ARG_BYTES {
            return Err(limit_error("tool-call data", MAX_STREAMED_TOOL_ARG_BYTES));
        }
        self.bytes += incoming;

        // Names and ids arrive on the FIRST delta for that index; later deltas
        // only carry argument fragments to concatenate.
        let entry = self.partials.entry(index).or_default();
        if let Some(id) = delta.id {
            if entry.id.is_empty() {
                entry.id = id;
            }
        }
        if let Some(func) = delta.function {
            if let Some(name) = func.name {
                if entry.name.is_empty() {
                    entry.name = name;
                }
            }
            if let Some(args_chunk) = func.arguments {
                entry.arguments.push_str(&args_chunk);
            }
        }
        Ok(())
    }

    /// The slot a delta belongs to. OpenAI always sends `index`; for a shim
    /// that omits it, a delta carrying an id we have seen joins that call, a
    /// delta carrying a NEW id (or a name, which only a call's first delta
    /// has) opens the next slot, and a bare argument fragment continues the
    /// latest call.
    fn resolve_index(&self, delta: &ToolsDeltaCall) -> usize {
        if let Some(i) = delta.index {
            return i;
        }
        if let Some(id) = delta.id.as_deref().filter(|s| !s.is_empty()) {
            if let Some((k, _)) = self.partials.iter().find(|(_, p)| p.id == id) {
                return *k;
            }
        }
        let next = self.partials.keys().next_back().map_or(0, |k| k + 1);
        let opens_a_call = delta.id.as_deref().is_some_and(|s| !s.is_empty())
            || delta
                .function
                .as_ref()
                .and_then(|f| f.name.as_deref())
                .is_some_and(|n| !n.is_empty());
        if opens_a_call {
            next
        } else {
            self.partials.keys().next_back().copied().unwrap_or(0)
        }
    }

    fn is_empty(&self) -> bool {
        self.partials.is_empty()
    }

    fn into_partials(self) -> std::collections::BTreeMap<usize, PartialCall> {
        self.partials
    }
}

/// OpenRouter's streamed `reasoning_details`, rebuilt into whole blocks.
///
/// OpenRouter: "The complete reasoning sequence is built by concatenating all
/// chunks in order". A block arrives as several pieces sharing an `index` and
/// `type`; consecutive pieces of the same block are joined (their `text`,
/// `summary` and `data` strings concatenated, any other non-null field such
/// as `signature`, `id` or `format` taken from the piece that carries it), so
/// the array sent back matches what a non-streaming reply would hold. Pieces
/// are never reordered. Bounded like the text (AT-6).
#[derive(Default)]
pub(crate) struct ReasoningCapture {
    blocks: Vec<serde_json::Value>,
    bytes: ByteCounter,
}

impl ReasoningCapture {
    pub(crate) fn push(&mut self, piece: serde_json::Value) -> Result<(), String> {
        self.bytes.add(
            piece.to_string().len(),
            MAX_STREAMED_TEXT_BYTES,
            "reasoning data",
        )?;
        let joins = match (self.blocks.last(), &piece) {
            (Some(prev), serde_json::Value::Object(p)) => {
                p.contains_key("index")
                    && prev.get("index") == p.get("index")
                    && prev.get("type") == p.get("type")
            }
            _ => false,
        };
        if !joins {
            self.blocks.push(piece);
            return Ok(());
        }
        let (Some(serde_json::Value::Object(prev)), serde_json::Value::Object(piece)) =
            (self.blocks.last_mut(), piece)
        else {
            return Ok(());
        };
        for (k, v) in piece {
            match (k.as_str(), v) {
                ("text" | "summary" | "data", serde_json::Value::String(add)) => {
                    match prev.get_mut(&k) {
                        Some(serde_json::Value::String(have)) => have.push_str(&add),
                        _ => {
                            prev.insert(k, serde_json::Value::String(add));
                        }
                    }
                }
                (_, serde_json::Value::Null) => {}
                (_, v) => {
                    prev.insert(k, v);
                }
            }
        }
        Ok(())
    }

    /// The captured array, or `None` when the model streamed none.
    pub(crate) fn into_value(self) -> Option<serde_json::Value> {
        (!self.blocks.is_empty()).then_some(serde_json::Value::Array(self.blocks))
    }
}

/// Drain an OpenAI-compat streaming chat response in a spawned task and
/// return the receiver end of a `StreamEvent` channel.
///
/// The caller is responsible for:
/// - Building the request (URL, auth headers, body via `ChatToolsRequest`).
/// - Sending it and validating `response.status().is_success()`.
/// - Mapping HTTP-level errors with a provider-specific label *before*
///   calling this — once we own the response, every downstream error
///   path is uniform (`StreamEvent::Stop(StopReason::Other(...))`).
///
/// Spawned task always emits a terminal `StreamEvent::Stop` before the
/// channel closes, so consumers can rely on receiving exactly one stop
/// event per stream (cancel, EOF, error — all paths covered).
pub fn spawn_openai_compat_chat<R: tauri::Runtime + 'static>(
    response: reqwest::Response,
    app: AppHandle<R>,
    cancel: Arc<AtomicBool>,
) -> tokio::sync::mpsc::Receiver<StreamEvent> {
    let (tx, rx) = tokio::sync::mpsc::channel::<StreamEvent>(CHANNEL_CAPACITY);

    tokio::spawn(async move {
        let mut events = SseEvents::new(response.bytes_stream(), cancel.clone());
        // Tool-call deltas accumulate per index and are parsed only on flush.
        let mut accumulator = ToolCallAccumulator::default();
        // The text forwarded so far — counted here because this task only
        // forwards it, so nothing else would notice a runaway.
        let mut text_bytes = ByteCounter::default();
        let mut finish_reason: Option<String> = None;
        // OpenRouter's reasoning pieces, sent back with this turn's tool calls.
        let mut reasoning = ReasoningCapture::default();

        'outer: loop {
            let event = match events.next_event().await {
                Ok(Some(e)) => e,
                Ok(None) => break, // cancel OR stream end — both fall through to flush
                Err(e) => {
                    let _ = tx.send(StreamEvent::Stop(StopReason::Other(e))).await;
                    return;
                }
            };

            for line in event.lines() {
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }

                let parsed: ToolsStreamChunk = match serde_json::from_str(data) {
                    Ok(p) => p,
                    Err(_) => continue, // keep-alive / partial / unknown shape
                };

                if let Some(err) = parsed.error {
                    let _ = events::AiError(err.message.clone()).emit(&app);
                    let _ = tx
                        .send(StreamEvent::Stop(StopReason::Other(err.message)))
                        .await;
                    return;
                }

                let Some(choice) = parsed.choices.into_iter().next() else {
                    continue;
                };
                if let Some(reason) = choice.finish_reason {
                    finish_reason = Some(reason);
                }
                let Some(delta) = choice.delta else {
                    continue;
                };

                // Text fragment — forward to the user-facing
                // panel AND the agent loop's history accumulator.
                if let Some(content) = delta.content {
                    if !content.is_empty() {
                        if let Err(msg) =
                            text_bytes.add(content.len(), MAX_STREAMED_TEXT_BYTES, "text")
                        {
                            let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                            return;
                        }
                        let _ = events::AiChunk(content.clone()).emit(&app);
                        if tx.send(StreamEvent::TextChunk(content)).await.is_err() {
                            break 'outer;
                        }
                    }
                }

                for piece in delta.reasoning_details {
                    if let Err(msg) = reasoning.push(piece) {
                        let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                        return;
                    }
                }

                // Tool-call deltas: accumulate per-index (bounded — a reply
                // that runs past the caps is stopped, never held).
                for call_delta in delta.tool_calls {
                    if let Err(msg) = accumulator.apply(call_delta) {
                        let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                        return;
                    }
                }
            }
        }

        // Flush: at end-of-stream, parse each accumulated PartialCall
        // and emit ToolCall events. We parse here (not mid-stream)
        // because Anthropic-via-OpenRouter sometimes interleaves
        // metadata fragments that would break a partial parse.
        let emit_tools =
            matches!(finish_reason.as_deref(), Some("tool_calls")) || !accumulator.is_empty();
        if emit_tools {
            // The turn's reasoning rides on its FIRST call (like Claude's
            // thinking blocks); only OpenRouter's builder sends it back.
            let mut reasoning = reasoning.into_value();
            for (idx, partial) in accumulator.into_partials() {
                // Empty-string arguments → empty object. Some models
                // emit `tool_calls` with no arguments field for
                // no-arg tools (e.g. `skill_list` with `{}`).
                let args_str = if partial.arguments.is_empty() {
                    "{}".to_string()
                } else {
                    partial.arguments
                };
                let args: serde_json::Value =
                    serde_json::from_str(&args_str).unwrap_or_else(|_| {
                        // Args didn't parse. Surface a marker arg so the
                        // agent loop's schema validator fails with a clear
                        // error instead of dispatching a partial call.
                        // Includes the raw string for debugging.
                        serde_json::json!({ "_invalid_args_raw": args_str })
                    });
                let id = if partial.id.is_empty() {
                    // Some Llama-3 variants on OpenRouter (and assorted
                    // Ollama-shim models) omit the call id. Synthesize
                    // one so the round-trip works.
                    format!("call_{idx}")
                } else {
                    partial.id
                };
                let call = ProtoToolCall {
                    id,
                    name: partial.name,
                    args,
                    // The `id` carries the pairing; the only extra
                    // round-trip data is OpenRouter's reasoning_details.
                    provider_metadata: reasoning
                        .take()
                        .map(|r| serde_json::json!({ REASONING_DETAILS_KEY: r })),
                };
                if tx.send(StreamEvent::ToolCall(call)).await.is_err() {
                    return;
                }
            }
        }

        let stop = match finish_reason.as_deref() {
            Some("tool_calls") => StopReason::ToolUse,
            Some("stop") | None => {
                if emit_tools {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
            Some(other) => StopReason::Other(other.to_string()),
        };
        let _ = tx.send(StreamEvent::Stop(stop)).await;
    });

    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta(
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> ToolsDeltaCall {
        serde_json::from_value(json!({
            "index": index,
            "id": id,
            "function": { "name": name, "arguments": args },
        }))
        .unwrap()
    }

    #[test]
    fn fragments_concatenate_per_index_and_the_first_id_and_name_win() {
        let mut acc = ToolCallAccumulator::default();
        acc.apply(delta(0, Some("c1"), Some("roost_read"), Some("{\"pa")))
            .unwrap();
        acc.apply(delta(1, Some("c2"), Some("roost_search"), Some("{}")))
            .unwrap();
        acc.apply(delta(0, Some("IGNORED"), Some("IGNORED"), Some("th\":1}")))
            .unwrap();
        assert!(!acc.is_empty());
        let partials = acc.into_partials();
        assert_eq!(partials[&0].id, "c1");
        assert_eq!(partials[&0].name, "roost_read");
        assert_eq!(partials[&0].arguments, "{\"path\":1}");
        assert_eq!(partials[&1].arguments, "{}");
    }

    /// AT-6: a stream that opens a new tool call with every delta is stopped at
    /// the call cap instead of growing the map forever.
    #[test]
    fn a_stream_of_ever_new_indexes_is_stopped_at_the_call_cap() {
        let mut acc = ToolCallAccumulator::default();
        for i in 0..MAX_STREAMED_TOOL_CALLS {
            acc.apply(delta(i, None, Some("t"), None)).unwrap();
        }
        let err = acc
            .apply(delta(MAX_STREAMED_TOOL_CALLS, None, Some("t"), None))
            .unwrap_err();
        assert!(err.contains("tool calls"), "{err}");
        // A further fragment for a call that already exists is still fine.
        acc.apply(delta(0, None, None, Some("{}"))).unwrap();
    }

    /// AT-6: one call that never stops sending `arguments` is stopped at the
    /// argument-data cap.
    #[test]
    fn endless_argument_fragments_are_stopped_at_the_data_cap() {
        let mut acc = ToolCallAccumulator::default();
        let mib = "x".repeat(1024 * 1024);
        let calls_that_fit = MAX_STREAMED_TOOL_ARG_BYTES / mib.len();
        for _ in 0..calls_that_fit {
            acc.apply(delta(0, None, None, Some(&mib))).unwrap();
        }
        let err = acc.apply(delta(0, None, None, Some("y"))).unwrap_err();
        assert!(err.contains("tool-call data"), "{err}");
        // The refused fragment was not appended.
        let partials = acc.into_partials();
        assert_eq!(partials[&0].arguments.len(), MAX_STREAMED_TOOL_ARG_BYTES);
        assert!(!partials[&0].arguments.ends_with('y'));
    }

    /// A shim that omits `index` (the field is optional in this parser because
    /// a chunk that fails to parse is dropped whole, tool calls included).
    #[test]
    fn deltas_without_an_index_still_become_separate_calls() {
        let no_index = |id: Option<&str>, name: Option<&str>, args: Option<&str>| {
            serde_json::from_value::<ToolsDeltaCall>(json!({
                "id": id,
                "function": { "name": name, "arguments": args },
            }))
            .unwrap()
        };
        let mut acc = ToolCallAccumulator::default();
        // Two whole calls in a row, Ollama style.
        acc.apply(no_index(Some("a"), Some("roost_search"), Some("{\"q\":1}")))
            .unwrap();
        acc.apply(no_index(Some("b"), Some("roost_read"), Some("{\"p\"")))
            .unwrap();
        // A bare fragment continues the latest call; a known id rejoins its own.
        acc.apply(no_index(None, None, Some(":2}"))).unwrap();
        acc.apply(no_index(Some("a"), None, None)).unwrap();
        let p = acc.into_partials();
        assert_eq!(p.len(), 2);
        assert_eq!(
            (p[&0].id.as_str(), p[&0].arguments.as_str()),
            ("a", "{\"q\":1}")
        );
        assert_eq!(
            (p[&1].id.as_str(), p[&1].arguments.as_str()),
            ("b", "{\"p\":2}")
        );
    }

    #[test]
    fn a_chunk_with_null_reasoning_details_still_parses() {
        let raw = r#"{"choices":[{"delta":{"content":"hi","reasoning_details":null,"tool_calls":[{"id":"x","function":{"name":"t","arguments":"{}"}}]}}]}"#;
        let chunk: ToolsStreamChunk = serde_json::from_str(raw).unwrap();
        let d = chunk.choices[0].delta.as_ref().unwrap();
        assert_eq!(d.content.as_deref(), Some("hi"));
        assert!(d.reasoning_details.is_empty());
        assert_eq!(d.tool_calls[0].index, None);
    }

    /// OpenRouter streams one reasoning block as several pieces; they are
    /// rebuilt into whole blocks in arrival order, never reordered.
    #[test]
    fn reasoning_pieces_are_joined_per_block_in_order() {
        let mut cap = ReasoningCapture::default();
        for piece in [
            json!({"type":"reasoning.text","index":0,"text":"Let me ","signature":null}),
            json!({"type":"reasoning.text","index":0,"text":"think.","signature":"sig-1"}),
            json!({"type":"reasoning.encrypted","index":1,"data":"AAA"}),
            json!({"type":"reasoning.encrypted","index":1,"data":"BBB","id":"r-2"}),
            json!({"type":"reasoning.text","index":2,"text":"More."}),
        ] {
            cap.push(piece).unwrap();
        }
        let v = cap.into_value().unwrap();
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), 3, "{v}");
        assert_eq!(a[0]["text"], "Let me think.");
        assert_eq!(a[0]["signature"], "sig-1");
        assert_eq!(a[1]["data"], "AAABBB");
        assert_eq!(a[1]["id"], "r-2");
        assert_eq!(a[2]["index"], 2);
        assert!(ReasoningCapture::default().into_value().is_none());
    }

    #[test]
    fn reasoning_capture_is_bounded() {
        let mut cap = ReasoningCapture::default();
        let big = "x".repeat(1024 * 1024);
        let mut stopped = false;
        for _ in 0..(MAX_STREAMED_TEXT_BYTES / big.len() + 2) {
            if cap
                .push(json!({"type":"reasoning.text","index":0,"text":big}))
                .is_err()
            {
                stopped = true;
                break;
            }
        }
        assert!(stopped, "an endless reasoning stream must be stopped");
    }
}
