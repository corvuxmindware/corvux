//! Anthropic (Claude) direct chat provider — native Messages API
//! (https://api.anthropic.com/v1/messages).
//!
//! Direct Claude, not via OpenRouter: a user's own Anthropic key, one
//! fewer party in the request path (Locked Decision #4), and no gateway
//! markup. This talks the native Messages API (NOT the OpenAI-compat shim
//! Anthropic also exposes) so tool use, streaming, and future features
//! behave exactly as Anthropic documents them.
//!
//! Wire-shape translation (request content blocks, tool round-trip, SSE
//! event types) lives in `tool_translator::anthropic`. This file owns
//! HTTP, auth headers, and the streaming drain — which is bespoke because
//! the Messages SSE envelope (`content_block_delta` etc.) differs from the
//! OpenAI `choices[].delta` shape the shared drain handles.
//!
//! Thinking is kept off where the model allows it, and otherwise configured
//! the way that model requires, with the returned thinking blocks replayed
//! across a tool loop — see the translator module docs.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Client;
use tauri_specta::Event;

use crate::events;

use super::provider::{plain_text_turns, ChatMessage, ChatRole, LLMProvider};
use super::streaming::consumer::SseEvents;
use super::streaming::{
    push_capped, too_many_tool_calls_error, ByteCounter, MAX_STREAMED_TEXT_BYTES,
    MAX_STREAMED_TOOL_ARG_BYTES, MAX_STREAMED_TOOL_CALLS,
};
use super::tool_protocol::{StopReason, StreamEvent, ToolCall as ProtoToolCall, ToolDef};
use super::tool_translator::anthropic::{
    build_anthropic_messages, build_anthropic_tools, thinking_fields, thinking_mode_for,
    AnthropicMessage, AnthropicRequest, PartialToolUse, ReqContentBlock, StreamEventWire,
    ThinkingCapture, ANTHROPIC_VERSION,
};

/// Anthropic API base. `/messages` and `/models` are appended.
pub const ANTHROPIC_BASE: &str = "https://api.anthropic.com/v1";

pub struct AnthropicChat {
    api_key: crate::sensitive::SecretString,
    model: String,
}

impl AnthropicChat {
    /// `_client` is accepted so existing call sites keep compiling, and is
    /// deliberately ignored: the shared client follows redirects and reqwest
    /// forwards `x-api-key` across hosts on one. Requests use
    /// `ai::http::cloud_chat_client` instead (AK-6).
    pub fn new(
        _client: Arc<Client>,
        api_key: crate::sensitive::SecretString,
        model: String,
    ) -> Self {
        Self { api_key, model }
    }
}

#[async_trait]
impl<R: tauri::Runtime + 'static> LLMProvider<R> for AnthropicChat {
    async fn stream_chat(
        &self,
        app: &tauri::AppHandle<R>,
        messages: Vec<ChatMessage>,
        system_context: Option<String>,
        cancel: Arc<AtomicBool>,
    ) -> Result<String, String> {
        let client = crate::ai::http::cloud_chat_client()?;
        stream_chat_impl(
            &client,
            app,
            &self.api_key,
            &self.model,
            messages,
            system_context,
            cancel,
        )
        .await
    }

    async fn stream_chat_with_tools(
        &self,
        app: &tauri::AppHandle<R>,
        messages: Vec<ChatMessage>,
        system_context: Option<String>,
        tools: Vec<ToolDef>,
        cancel: Arc<AtomicBool>,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String> {
        let client = crate::ai::http::cloud_chat_client()?;
        stream_chat_with_tools_impl(
            client,
            app.clone(),
            self.api_key.clone(),
            self.model.clone(),
            messages,
            system_context,
            tools,
            cancel,
        )
        .await
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn is_local(&self) -> bool {
        false
    }
}

/// Non-reversible key fingerprint for logs — first 8 hex of blake3(key).
fn fingerprint(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    let hash = blake3::hash(trimmed.as_bytes());
    format!("hash:{}", &hash.to_hex().as_str()[..8])
}

/// Attach the three headers every Messages API call needs. The key goes in via
/// `secret_header`, which marks it sensitive (AK-9).
fn auth_headers(
    req: reqwest::RequestBuilder,
    api_key: &str,
) -> Result<reqwest::RequestBuilder, String> {
    Ok(crate::ai::http::secret_header(req, "x-api-key", api_key)?
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("content-type", "application/json"))
}

/// Open a `tool_use` block. Bounded (AT-6): a stream that opens a new block with
/// every event is stopped at the call cap, and the id + name count toward the
/// tool-call data cap.
fn start_tool_use(
    partials: &mut BTreeMap<usize, PartialToolUse>,
    bytes: &mut ByteCounter,
    index: usize,
    id: String,
    name: String,
) -> Result<(), String> {
    if !partials.contains_key(&index) && partials.len() >= MAX_STREAMED_TOOL_CALLS {
        return Err(too_many_tool_calls_error());
    }
    bytes.add(
        id.len() + name.len(),
        MAX_STREAMED_TOOL_ARG_BYTES,
        "tool-call data",
    )?;
    partials.insert(
        index,
        PartialToolUse {
            id,
            name,
            json: String::new(),
        },
    );
    Ok(())
}

/// Fold one `input_json_delta` fragment into its block. Bounded (AT-6): the JSON
/// of every call is held until the stream ends, so the total is capped. A
/// fragment for a block that was never opened is ignored, as before.
fn append_tool_json(
    partials: &mut BTreeMap<usize, PartialToolUse>,
    bytes: &mut ByteCounter,
    index: usize,
    fragment: &str,
) -> Result<(), String> {
    if let Some(p) = partials.get_mut(&index) {
        bytes.add(
            fragment.len(),
            MAX_STREAMED_TOOL_ARG_BYTES,
            "tool-call data",
        )?;
        p.json.push_str(fragment);
    }
    Ok(())
}

// ── Legacy (text-only) path ─────────────────────────────────────────
// Escape-hatch for `use_native_tools = false`. Maps every role to a
// plain text turn (Tool → user) — no tool_use/tool_result blocks, since
// the legacy XML protocol carries tool results inline as user text.

async fn stream_chat_impl<R: tauri::Runtime>(
    client: &Client,
    app: &tauri::AppHandle<R>,
    api_key: &str,
    model: &str,
    messages: Vec<ChatMessage>,
    system_context: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let url = format!("{}/messages", ANTHROPIC_BASE);

    tracing::info!(
        model = model,
        key_fingerprint = %fingerprint(api_key),
        key_len = api_key.trim().len(),
        "anthropic: dispatching chat"
    );

    // `plain_text_turns` drops the empty tool-only assistant turns: an empty
    // text block is a 400 ("text content blocks must be non-empty").
    let msgs: Vec<AnthropicMessage> = plain_text_turns(messages)
        .into_iter()
        .map(|m| AnthropicMessage {
            role: match m.role {
                ChatRole::Model => "assistant",
                // User + Tool both render as user turns on the legacy path.
                _ => "user",
            },
            content: vec![ReqContentBlock::Text { text: m.content }],
        })
        .collect();

    let mode = thinking_mode_for(model);
    let (thinking, output_config) = thinking_fields(mode);
    let body = AnthropicRequest {
        model,
        max_tokens: mode.max_tokens(),
        stream: true,
        system: system_context.filter(|s| !s.is_empty()),
        messages: msgs,
        tools: Vec::new(),
        thinking,
        output_config,
    };

    let response = auth_headers(client.post(&url), api_key)?
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body_text = crate::ai::http::error_body(response).await;
        tracing::error!(
            status = %status,
            model = model,
            key_fingerprint = %fingerprint(api_key),
            body = %body_text,
            "anthropic: request rejected"
        );
        return Err(format!("Anthropic API error ({}): {}", status, body_text));
    }

    let mut events = SseEvents::new(response.bytes_stream(), cancel.clone());
    let mut full_text = String::new();

    while let Some(event) = events.next_event().await? {
        for line in event.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            let ev: StreamEventWire = match serde_json::from_str(data) {
                Ok(e) => e,
                Err(_) => continue,
            };
            match ev {
                StreamEventWire::Error { error } => {
                    events::AiError(error.message.clone()).emit(app).ok();
                    return Err(error.message);
                }
                StreamEventWire::ContentBlockDelta { delta, .. } => {
                    if delta.delta_type == "text_delta" {
                        if let Some(t) = delta.text {
                            if !t.is_empty() {
                                // AT-6: bounded; past the cap the reply is stopped.
                                push_capped(&mut full_text, &t, MAX_STREAMED_TEXT_BYTES, "text")?;
                                events::AiChunk(t).emit(app).ok();
                            }
                        }
                    }
                }
                StreamEventWire::MessageStop => break,
                _ => {}
            }
        }
    }

    events::AiDone(full_text.clone()).emit(app).ok();
    Ok(full_text)
}

// ── Native function-calling path ────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn stream_chat_with_tools_impl<R: tauri::Runtime + 'static>(
    client: Arc<Client>,
    app: tauri::AppHandle<R>,
    api_key: crate::sensitive::SecretString,
    model: String,
    messages: Vec<ChatMessage>,
    system_context: Option<String>,
    tools: Vec<ToolDef>,
    cancel: Arc<AtomicBool>,
) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, String> {
    let url = format!("{}/messages", ANTHROPIC_BASE);

    tracing::info!(
        model = %model,
        key_fingerprint = %fingerprint(&api_key),
        key_len = api_key.trim().len(),
        tools = tools.len(),
        "anthropic: dispatching chat_with_tools"
    );

    // Models that think return thinking blocks that must ride back with the
    // tool-loop follow-up; models with thinking disabled return none.
    let mode = thinking_mode_for(&model);
    let (thinking, output_config) = thinking_fields(mode);
    let body = AnthropicRequest {
        model: &model,
        // Claude packs full note bodies into `tool_use.input` JSON on
        // `roost_write`; 8192 (more with thinking) is a cost-vs-truncation
        // compromise and `agent_loop_v2`'s MAX_TOKENS recovery catches a cap.
        max_tokens: mode.max_tokens(),
        stream: true,
        system: system_context.filter(|s| !s.is_empty()),
        messages: build_anthropic_messages(&messages, mode.returns_thinking_blocks()),
        tools: build_anthropic_tools(&tools),
        thinking,
        output_config,
    };

    let response = auth_headers(client.post(&url), &api_key)?
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body_text = crate::ai::http::error_body(response).await;
        tracing::error!(
            status = %status,
            model = %model,
            key_fingerprint = %fingerprint(&api_key),
            body = %body_text,
            "anthropic: request rejected"
        );
        return Err(format!("Anthropic API error ({}): {}", status, body_text));
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<StreamEvent>(16);

    tokio::spawn(async move {
        let mut events = SseEvents::new(response.bytes_stream(), cancel.clone());
        // content-block index → accumulating tool_use call. BTreeMap so
        // flush iterates in the order Claude emitted the blocks.
        let mut partials: BTreeMap<usize, PartialToolUse> = BTreeMap::new();
        let mut stop_reason: Option<String> = None;
        // AT-6: bounded accumulators. Tool-call data is held until flush; text is
        // only forwarded, so it is counted here and nowhere else.
        let mut tool_bytes = ByteCounter::default();
        let mut text_bytes = ByteCounter::default();
        // Thinking blocks of this response, replayed with the tool-loop
        // follow-up (bounded like the other accumulators).
        let mut thinking = ThinkingCapture::default();

        'outer: loop {
            let event = match events.next_event().await {
                Ok(Some(e)) => e,
                Ok(None) => break, // cancel or EOF → flush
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
                if data.is_empty() {
                    continue;
                }
                let parsed: StreamEventWire = match serde_json::from_str(data) {
                    Ok(p) => p,
                    Err(_) => continue,
                };

                match parsed {
                    StreamEventWire::Error { error } => {
                        let _ = events::AiError(error.message.clone()).emit(&app);
                        let _ = tx
                            .send(StreamEvent::Stop(StopReason::Other(error.message)))
                            .await;
                        return;
                    }
                    StreamEventWire::ContentBlockStart {
                        index,
                        content_block,
                    } => {
                        if let Err(msg) = thinking.start(index, &content_block) {
                            let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                            return;
                        }
                        if content_block.block_type == "tool_use" {
                            if let Err(msg) = start_tool_use(
                                &mut partials,
                                &mut tool_bytes,
                                index,
                                content_block.id.unwrap_or_default(),
                                content_block.name.unwrap_or_default(),
                            ) {
                                let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                                return;
                            }
                        }
                    }
                    StreamEventWire::ContentBlockDelta { index, delta } => {
                        if let Err(msg) = thinking.delta(index, &delta) {
                            let _ = tx.send(StreamEvent::Stop(StopReason::Other(msg))).await;
                            return;
                        }
                        match delta.delta_type.as_str() {
                            "text_delta" => {
                                if let Some(t) = delta.text {
                                    if !t.is_empty() {
                                        if let Err(msg) =
                                            text_bytes.add(t.len(), MAX_STREAMED_TEXT_BYTES, "text")
                                        {
                                            let _ = tx
                                                .send(StreamEvent::Stop(StopReason::Other(msg)))
                                                .await;
                                            return;
                                        }
                                        let _ = events::AiChunk(t.clone()).emit(&app);
                                        if tx.send(StreamEvent::TextChunk(t)).await.is_err() {
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            "input_json_delta" => {
                                if let Some(pj) = delta.partial_json {
                                    if let Err(msg) =
                                        append_tool_json(&mut partials, &mut tool_bytes, index, &pj)
                                    {
                                        let _ = tx
                                            .send(StreamEvent::Stop(StopReason::Other(msg)))
                                            .await;
                                        return;
                                    }
                                }
                            }
                            _ => {} // thinking_delta / signature_delta — captured above
                        }
                    }
                    StreamEventWire::MessageDelta { delta } => {
                        if let Some(r) = delta.stop_reason {
                            stop_reason = Some(r);
                        }
                    }
                    StreamEventWire::MessageStop => break 'outer,
                    StreamEventWire::Unknown => {}
                }
            }
        }

        // Flush accumulated tool_use blocks. Parse args only now — the
        // full JSON is assembled from all `input_json_delta` fragments.
        let emitted_tool_call = !partials.is_empty();
        // The turn's thinking blocks ride on its FIRST tool call (partials is
        // ordered by block index); the translator puts them back in front of
        // the whole assistant turn.
        let mut thinking_blocks = thinking.into_metadata();
        for (idx, partial) in partials.into_iter() {
            let args_str = if partial.json.is_empty() {
                "{}".to_string()
            } else {
                partial.json
            };
            let args: serde_json::Value = serde_json::from_str(&args_str).unwrap_or_else(|_| {
                // Args didn't parse — surface a marker so the agent loop's
                // schema validator fails cleanly instead of dispatching a
                // half-built call. Raw string kept for debugging.
                serde_json::json!({ "_invalid_args_raw": args_str })
            });
            let id = if partial.id.is_empty() {
                format!("toolu_{idx}")
            } else {
                partial.id
            };
            let call = ProtoToolCall {
                id,
                name: partial.name,
                args,
                // The `id` carries what the tool_result needs; the only
                // round-trip blob is the turn's thinking blocks (first call).
                provider_metadata: thinking_blocks.take(),
            };
            if tx.send(StreamEvent::ToolCall(call)).await.is_err() {
                return;
            }
        }

        let stop = if emitted_tool_call {
            StopReason::ToolUse
        } else {
            match stop_reason.as_deref() {
                Some("tool_use") => StopReason::ToolUse,
                Some("end_turn") | Some("stop_sequence") | None => StopReason::EndTurn,
                Some(other) => StopReason::Other(other.to_string()),
            }
        };
        let _ = tx.send(StreamEvent::Stop(stop)).await;
    });

    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_and_version_pinned() {
        assert_eq!(ANTHROPIC_BASE, "https://api.anthropic.com/v1");
        assert_eq!(ANTHROPIC_VERSION, "2023-06-01");
    }

    #[test]
    fn fingerprint_never_leaks_key_bytes() {
        let fp = fingerprint("sk-ant-secret-0987654321");
        assert!(fp.starts_with("hash:"));
        assert!(!fp.contains("secret"));
        assert_eq!(fingerprint("   ").as_str(), "<empty>");
    }

    /// AT-6: a stream that opens a new `tool_use` block with every event is
    /// stopped at the call cap instead of growing the map forever.
    #[test]
    fn endless_new_tool_blocks_are_stopped_at_the_call_cap() {
        let mut partials = BTreeMap::new();
        let mut bytes = ByteCounter::default();
        for i in 0..MAX_STREAMED_TOOL_CALLS {
            start_tool_use(&mut partials, &mut bytes, i, "id".into(), "t".into()).unwrap();
        }
        let err = start_tool_use(
            &mut partials,
            &mut bytes,
            MAX_STREAMED_TOOL_CALLS,
            "id".into(),
            "t".into(),
        )
        .unwrap_err();
        assert!(err.contains("tool calls"), "{err}");
        // Re-opening an existing index is not a new call.
        start_tool_use(&mut partials, &mut bytes, 0, "id".into(), "t".into()).unwrap();
    }

    /// AT-6: one call whose JSON never stops arriving is stopped at the data cap
    /// (the Anthropic twin of the OpenAI-compat accumulator test).
    #[test]
    fn endless_tool_json_is_stopped_at_the_data_cap() {
        let mut partials = BTreeMap::new();
        let mut bytes = ByteCounter::default();
        start_tool_use(&mut partials, &mut bytes, 0, String::new(), String::new()).unwrap();
        let mib = "x".repeat(1024 * 1024);
        for _ in 0..MAX_STREAMED_TOOL_ARG_BYTES / mib.len() {
            append_tool_json(&mut partials, &mut bytes, 0, &mib).unwrap();
        }
        let err = append_tool_json(&mut partials, &mut bytes, 0, "y").unwrap_err();
        assert!(err.contains("tool-call data"), "{err}");
        assert_eq!(partials[&0].json.len(), MAX_STREAMED_TOOL_ARG_BYTES);
    }

    #[test]
    fn json_for_a_block_that_was_never_opened_is_ignored_and_not_counted() {
        let mut partials = BTreeMap::new();
        let mut bytes = ByteCounter::default();
        append_tool_json(&mut partials, &mut bytes, 7, "{\"a\":1}").unwrap();
        assert!(partials.is_empty());
        // Nothing was charged, so the whole budget is still available.
        let big = "x".repeat(MAX_STREAMED_TOOL_ARG_BYTES);
        start_tool_use(&mut partials, &mut bytes, 0, String::new(), String::new()).unwrap();
        append_tool_json(&mut partials, &mut bytes, 0, &big).unwrap();
    }

    /// AK-9: the key header is built by `secret_header`, so it is sensitive.
    #[test]
    fn the_api_key_header_is_marked_sensitive() {
        let req = auth_headers(
            reqwest::Client::new().get("http://localhost/"),
            "sk-ant-secret",
        )
        .unwrap()
        .build()
        .unwrap();
        assert!(req.headers().get("x-api-key").unwrap().is_sensitive());
        assert_eq!(
            req.headers().get("anthropic-version").unwrap(),
            ANTHROPIC_VERSION
        );
        // A key with a line break is refused with a readable message.
        let err = auth_headers(reqwest::Client::new().get("http://localhost/"), "bad\nkey")
            .err()
            .unwrap();
        assert!(err.contains("API key"), "{err}");
    }

    #[test]
    fn model_name_returns_configured_model() {
        let c = AnthropicChat::new(
            Arc::new(reqwest::Client::new()),
            "k".into(),
            "claude-sonnet-5".into(),
        );
        assert_eq!(LLMProvider::<tauri::Wry>::model_name(&c), "claude-sonnet-5");
        assert!(!LLMProvider::<tauri::Wry>::is_local(&c));
    }
}
