//! Anthropic (Claude) native Messages-API wire-shape translator.
//!
//! Direct Anthropic is NOT OpenAI-compatible: it uses `POST /v1/messages`
//! with a top-level `system` string, `messages[].content` as an array of
//! typed blocks, tool definitions shaped as `{ name, description,
//! input_schema }` (which maps 1:1 to our `ToolDef` — no wrapper), and a
//! tool-use round-trip that has NO `"tool"` role: tool results ride back
//! as `tool_result` blocks inside a `user` turn.
//!
//! Streaming is an SSE event stream (`message_start`, `content_block_start`,
//! `content_block_delta` with `text_delta` / `input_json_delta`,
//! `content_block_stop`, `message_delta` carrying `stop_reason`,
//! `message_stop`) — a different envelope from the OpenAI `choices[].delta`
//! shape, so this provider drains it itself (see `ai/anthropic.rs`) rather
//! than reusing `streaming::openai_compat_chat`.
//!
//! Thinking is kept as OFF as each model allows (see [`thinking_mode_for`]).
//! Models that accept `thinking: {type:"disabled"}` get exactly that. The
//! newest ones refuse it with a 400 — Claude Opus 5.5, the Fable and Mythos
//! lines (thinking is always on), and Sonnet 5.5 (`between_tools` is its
//! "off" switch) — so for those the request carries what the API accepts
//! instead, and the thinking blocks the model returns are captured
//! ([`ThinkingCapture`]) and replayed in front of the assistant turn on the
//! tool-loop follow-up, the Anthropic analog of Gemini's `thoughtSignature`
//! round-trip. They ride in `ToolCall.provider_metadata` under
//! [`THINKING_BLOCKS_KEY`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ai::provider::{ChatMessage, ChatRole};
use crate::ai::streaming::{ByteCounter, MAX_STREAMED_TOOL_ARG_BYTES};
use crate::ai::tool_protocol::ToolDef;

/// Anthropic API version header value. Sent on every request.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

// ── Request types (outgoing wire shape) ──

#[derive(Serialize)]
pub struct AnthropicRequest<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    pub stream: bool,
    /// Claude's system prompt is a top-level string, not a message with
    /// role "system" (that's the OpenAI shape).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<AnthropicToolDef>,
    /// Built by [`thinking_fields`] from the model — never a hard-coded
    /// `disabled`, which the newest models reject with a 400.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    /// Only sent for [`ThinkingMode::Adaptive`], where `effort` is the one
    /// control over how much the model thinks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
}

/// The `thinking` request field: `{"type":"disabled" | "between_tools" |
/// "adaptive"}` and nothing else (`between_tools` rejects any extra field).
/// A dedicated type so the serialized shape is pinned by tests.
#[derive(Serialize)]
pub struct ThinkingConfig {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

/// `output_config` — only `effort` is used.
#[derive(Serialize)]
pub struct OutputConfig {
    pub effort: &'static str,
}

/// How a request must configure thinking for a given model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingMode {
    /// `thinking: {type:"disabled"}` — every model that accepts it. Nothing
    /// is returned to replay.
    Disabled,
    /// `thinking: {type:"between_tools"}` — Claude Sonnet 5.5, which 400s on
    /// `disabled`. No extended thinking; the short progress notes it writes
    /// between tool calls come back as thinking blocks.
    BetweenTools,
    /// `thinking: {type:"adaptive"}` + `output_config.effort: "low"` —
    /// Claude Opus 5.5 and the Fable / Mythos lines, where thinking can't be
    /// turned off. Effort `low` keeps it short.
    Adaptive,
}

impl ThinkingMode {
    /// Whether the model returns thinking blocks that must be replayed in a
    /// tool loop.
    pub fn returns_thinking_blocks(self) -> bool {
        !matches!(self, ThinkingMode::Disabled)
    }

    /// Output cap for a request. Thinking counts toward `max_tokens` even
    /// when its text is omitted, so an adaptive request gets room for it.
    pub fn max_tokens(self) -> u32 {
        match self {
            ThinkingMode::Adaptive => 16_384,
            _ => 8_192,
        }
    }
}

/// Pick the thinking mode for a Claude model id.
///
/// Rules (Anthropic migration guides, 2026-11):
/// - **Fable / Mythos, any version** — thinking is always on; `disabled` and
///   `budget_tokens` 400 → `Adaptive`.
/// - **Opus 5.5 and later** — `disabled` 400s at every effort → `Adaptive`.
///   Opus 5 and earlier accept `disabled`.
/// - **Sonnet 5.5** — `disabled` 400s; `between_tools` is the off switch (and
///   is accepted by Sonnet 5.5 ONLY) → `BetweenTools`. Later Sonnets → `Adaptive`.
///   Sonnet 5 and earlier accept `disabled`.
/// - **Haiku** (4.5, 5.5) and anything unrecognised → `Disabled`, the
///   behaviour every existing install already has. An unrecognised future
///   model that rejects it fails with the API's own readable 400.
pub fn thinking_mode_for(model: &str) -> ThinkingMode {
    let id = model.trim().to_ascii_lowercase();
    let mut parts = id.strip_prefix("claude-").unwrap_or(&id).split('-');
    let family = parts.next().unwrap_or("");
    // `5-5` → (5, 5); `5` → (5, 0); `4-5-20251001` → (4, 5): a date suffix is
    // 8 digits, so only a 1-2 digit segment counts as the minor version.
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let version = (major, minor);
    match family {
        "fable" | "mythos" => ThinkingMode::Adaptive,
        "opus" if version >= (5, 5) => ThinkingMode::Adaptive,
        "sonnet" if version == (5, 5) => ThinkingMode::BetweenTools,
        "sonnet" if version > (5, 5) => ThinkingMode::Adaptive,
        _ => ThinkingMode::Disabled,
    }
}

/// The `thinking` + `output_config` request fields for a mode.
pub fn thinking_fields(mode: ThinkingMode) -> (Option<ThinkingConfig>, Option<OutputConfig>) {
    match mode {
        ThinkingMode::Disabled => (Some(ThinkingConfig { kind: "disabled" }), None),
        ThinkingMode::BetweenTools => (
            Some(ThinkingConfig {
                kind: "between_tools",
            }),
            None,
        ),
        ThinkingMode::Adaptive => (
            Some(ThinkingConfig { kind: "adaptive" }),
            Some(OutputConfig { effort: "low" }),
        ),
    }
}

#[derive(Serialize)]
pub struct AnthropicToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool args. Anthropic's field name is exactly
    /// `input_schema`, matching our internal `ToolDef` — no rename needed.
    pub input_schema: serde_json::Value,
}

#[derive(Serialize)]
pub struct AnthropicMessage {
    pub role: &'static str, // "user" | "assistant"
    pub content: Vec<ReqContentBlock>,
}

/// Outgoing content blocks. `rename_all = "snake_case"` maps the variant
/// names to Claude's `"text"` / `"tool_use"` / `"tool_result"` type tags.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReqContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
    },
    /// A thinking block replayed verbatim (text may be empty under the
    /// default `display: "omitted"`; the signature is what the API checks).
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
}

/// `ToolCall.provider_metadata` key holding the thinking blocks of the turn
/// that produced the call (attached to the turn's first call).
pub const THINKING_BLOCKS_KEY: &str = "anthropic_thinking_blocks";

/// The thinking blocks stored on a tool call, as request blocks. Malformed
/// entries are skipped — a block we can't rebuild exactly must not be sent.
fn replayable_thinking_blocks(metadata: Option<&Value>) -> Vec<ReqContentBlock> {
    let Some(blocks) = metadata
        .and_then(|m| m.get(THINKING_BLOCKS_KEY))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|b| {
            let text = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_owned);
            match b.get("type").and_then(Value::as_str)? {
                "thinking" => Some(ReqContentBlock::Thinking {
                    thinking: text("thinking").unwrap_or_default(),
                    signature: text("signature").filter(|s| !s.is_empty())?,
                }),
                "redacted_thinking" => Some(ReqContentBlock::RedactedThinking {
                    data: text("data").filter(|d| !d.is_empty())?,
                }),
                _ => None,
            }
        })
        .collect()
}

// ── Builders ──

/// Convert our `ToolDef` list into Claude's tools array. Direct field
/// mapping — `input_schema` is already the name Anthropic expects.
pub fn build_anthropic_tools(defs: &[ToolDef]) -> Vec<AnthropicToolDef> {
    defs.iter()
        .map(|t| AnthropicToolDef {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect()
}

/// Convert our `ChatMessage` history into Claude's `messages` array.
///
/// - `User`  → `{role:"user", content:[{text}]}`
/// - `Model` → `{role:"assistant", content:[{text}?, {tool_use}...]}`
/// - `Tool`  → a `tool_result` block. Claude has no `"tool"` role, so
///   tool results ride inside a `user` turn. **Consecutive** `Tool`
///   messages (parallel tool calls dispatched together) are coalesced
///   into ONE user turn with multiple `tool_result` blocks — Claude
///   requires all results for a given assistant tool-use turn to arrive
///   in the single immediately-following user message.
///
/// With `replay_thinking`, the thinking blocks captured for a turn's tool
/// calls are put back at the START of that assistant turn, unmodified — the
/// API wants them with the `tool_result` follow-up on models that think.
/// Pass `false` when the request disables thinking: nothing was captured.
///
/// The system prompt is NOT handled here (it's a top-level request field).
pub fn build_anthropic_messages(
    messages: &[ChatMessage],
    replay_thinking: bool,
) -> Vec<AnthropicMessage> {
    let mut out: Vec<AnthropicMessage> = Vec::with_capacity(messages.len());
    let mut last_was_tool = false;

    for m in messages {
        match m.role {
            ChatRole::User => {
                out.push(AnthropicMessage {
                    role: "user",
                    content: vec![ReqContentBlock::Text {
                        text: m.content.clone(),
                    }],
                });
                last_was_tool = false;
            }
            ChatRole::Model => {
                let mut blocks: Vec<ReqContentBlock> = Vec::new();
                if replay_thinking {
                    for c in &m.tool_calls {
                        blocks.extend(replayable_thinking_blocks(c.provider_metadata.as_ref()));
                    }
                }
                if !m.content.is_empty() {
                    blocks.push(ReqContentBlock::Text {
                        text: m.content.clone(),
                    });
                }
                for c in &m.tool_calls {
                    blocks.push(ReqContentBlock::ToolUse {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        input: c.args.clone(),
                    });
                }
                // Claude rejects an empty content array. An assistant turn
                // with neither prose nor tool calls shouldn't occur, but
                // guard with an empty text block just in case.
                if blocks.is_empty() {
                    blocks.push(ReqContentBlock::Text {
                        text: String::new(),
                    });
                }
                out.push(AnthropicMessage {
                    role: "assistant",
                    content: blocks,
                });
                last_was_tool = false;
            }
            ChatRole::Tool => {
                let block = ReqContentBlock::ToolResult {
                    tool_use_id: m.tool_use_id.clone().unwrap_or_default(),
                    content: m.content.clone(),
                };
                if last_was_tool {
                    // Append to the user turn we just opened for the
                    // previous tool result(s).
                    if let Some(last) = out.last_mut() {
                        last.content.push(block);
                    } else {
                        out.push(AnthropicMessage {
                            role: "user",
                            content: vec![block],
                        });
                    }
                } else {
                    out.push(AnthropicMessage {
                        role: "user",
                        content: vec![block],
                    });
                }
                last_was_tool = true;
            }
        }
    }
    out
}

// ── Streaming response types (incoming SSE wire shape) ──

/// One SSE event from the Messages streaming API, discriminated on the
/// `type` field. Unknown/ignored events (ping, message_start, thinking
/// blocks) fall into `Unknown` so the parser never hard-fails on a shape
/// we don't consume.
#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEventWire {
    ContentBlockStart {
        index: usize,
        content_block: BlockStart,
    },
    ContentBlockDelta {
        index: usize,
        delta: BlockDelta,
    },
    MessageDelta {
        delta: MessageDeltaBody,
    },
    MessageStop,
    Error {
        error: AnthropicApiError,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Debug)]
pub struct BlockStart {
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// `thinking` blocks: the text so far (empty under `display: "omitted"`).
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    /// `redacted_thinking` blocks: the opaque payload.
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct BlockDelta {
    #[serde(rename = "type")]
    pub delta_type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub partial_json: Option<String>,
    /// `thinking_delta`.
    #[serde(default)]
    pub thinking: Option<String>,
    /// `signature_delta`.
    #[serde(default)]
    pub signature: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct MessageDeltaBody {
    #[serde(default)]
    pub stop_reason: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct AnthropicApiError {
    #[serde(default)]
    pub message: String,
}

/// Accumulator for one streamed `tool_use` block. `input` arrives as
/// `input_json_delta.partial_json` fragments that must be concatenated
/// and parsed only after the block completes.
#[derive(Default)]
pub struct PartialToolUse {
    pub id: String,
    pub name: String,
    pub json: String,
}

/// One thinking block being assembled from the stream.
enum CapturedBlock {
    Thinking { text: String, signature: String },
    Redacted { data: String },
}

/// Collects the `thinking` / `redacted_thinking` blocks of one streamed
/// response so they can be replayed with the tool-loop follow-up. Bounded
/// like every other stream accumulator (AT-6).
#[derive(Default)]
pub struct ThinkingCapture {
    blocks: BTreeMap<usize, CapturedBlock>,
    bytes: ByteCounter,
}

impl ThinkingCapture {
    /// A content block opened. Non-thinking blocks are ignored.
    pub fn start(&mut self, index: usize, block: &BlockStart) -> Result<(), String> {
        let captured = match block.block_type.as_str() {
            "thinking" => CapturedBlock::Thinking {
                text: block.thinking.clone().unwrap_or_default(),
                signature: block.signature.clone().unwrap_or_default(),
            },
            "redacted_thinking" => CapturedBlock::Redacted {
                data: block.data.clone().unwrap_or_default(),
            },
            _ => return Ok(()),
        };
        let len = match &captured {
            CapturedBlock::Thinking { text, signature } => text.len() + signature.len(),
            CapturedBlock::Redacted { data } => data.len(),
        };
        self.bytes
            .add(len, MAX_STREAMED_TOOL_ARG_BYTES, "reasoning")?;
        self.blocks.insert(index, captured);
        Ok(())
    }

    /// A delta arrived. Only `thinking_delta` / `signature_delta` for a block
    /// opened by [`Self::start`] count; everything else is ignored.
    pub fn delta(&mut self, index: usize, delta: &BlockDelta) -> Result<(), String> {
        let Some(CapturedBlock::Thinking { text, signature }) = self.blocks.get_mut(&index) else {
            return Ok(());
        };
        let (target, piece) = match delta.delta_type.as_str() {
            "thinking_delta" => (text, delta.thinking.as_deref()),
            "signature_delta" => (signature, delta.signature.as_deref()),
            _ => return Ok(()),
        };
        if let Some(piece) = piece {
            self.bytes
                .add(piece.len(), MAX_STREAMED_TOOL_ARG_BYTES, "reasoning")?;
            target.push_str(piece);
        }
        Ok(())
    }

    /// The blocks as `provider_metadata` for the turn's first tool call, in
    /// stream order. A thinking block without a signature can't be replayed
    /// and is dropped. `None` when there is nothing to replay.
    pub fn into_metadata(self) -> Option<Value> {
        let blocks: Vec<Value> = self
            .blocks
            .into_values()
            .filter_map(|b| match b {
                CapturedBlock::Thinking { text, signature } if !signature.is_empty() => {
                    Some(json!({ "type": "thinking", "thinking": text, "signature": signature }))
                }
                CapturedBlock::Redacted { data } if !data.is_empty() => {
                    Some(json!({ "type": "redacted_thinking", "data": data }))
                }
                _ => None,
            })
            .collect();
        if blocks.is_empty() {
            None
        } else {
            Some(json!({ THINKING_BLOCKS_KEY: blocks }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::tool_protocol::ToolCall as ProtoToolCall;
    use serde_json::json;

    #[test]
    fn tools_map_input_schema_directly() {
        let defs = vec![ToolDef {
            name: "roost_read".into(),
            description: "Read notes".into(),
            input_schema: json!({"type":"object","required":["paths"]}),
        }];
        let out = build_anthropic_tools(&defs);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["name"], "roost_read");
        assert_eq!(v[0]["description"], "Read notes");
        assert_eq!(v[0]["input_schema"]["required"][0], "paths");
    }

    #[test]
    fn user_message_is_text_block_user_role() {
        let out = build_anthropic_messages(&[ChatMessage::user("hi")], false);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["role"], "user");
        assert_eq!(v[0]["content"][0]["type"], "text");
        assert_eq!(v[0]["content"][0]["text"], "hi");
    }

    #[test]
    fn model_with_tool_call_emits_text_then_tool_use_object_input() {
        // Regression: Claude wants `input` as an OBJECT (unlike OpenAI's
        // stringified arguments). Pin that.
        let call = ProtoToolCall {
            id: "toolu_1".into(),
            name: "roost_search".into(),
            args: json!({"query": "fitness"}),
            provider_metadata: None,
        };
        let out = build_anthropic_messages(
            &[ChatMessage::model_with_tools("Looking.", vec![call])],
            false,
        );
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["role"], "assistant");
        assert_eq!(v[0]["content"][0]["type"], "text");
        assert_eq!(v[0]["content"][0]["text"], "Looking.");
        assert_eq!(v[0]["content"][1]["type"], "tool_use");
        assert_eq!(v[0]["content"][1]["id"], "toolu_1");
        assert_eq!(v[0]["content"][1]["name"], "roost_search");
        // input is an object, NOT a JSON string.
        assert!(v[0]["content"][1]["input"].is_object());
        assert_eq!(v[0]["content"][1]["input"]["query"], "fitness");
    }

    #[test]
    fn model_with_only_tool_call_omits_empty_text_block() {
        let call = ProtoToolCall {
            id: "toolu_1".into(),
            name: "t".into(),
            args: json!({}),
            provider_metadata: None,
        };
        let out = build_anthropic_messages(&[ChatMessage::model_with_tools("", vec![call])], false);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(v[0]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn tool_result_rides_in_user_turn_no_tool_role() {
        let msg = ChatMessage::tool_response("toolu_1", "roost_search", r#"{"hits":[]}"#);
        let out = build_anthropic_messages(&[msg], false);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["role"], "user");
        assert_eq!(v[0]["content"][0]["type"], "tool_result");
        assert_eq!(v[0]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(v[0]["content"][0]["content"], r#"{"hits":[]}"#);
    }

    #[test]
    fn consecutive_tool_results_coalesce_into_one_user_turn() {
        // Parallel tool calls: two tool responses in a row must land in
        // ONE user message with two tool_result blocks — Claude rejects
        // split-across-turns tool results for the same assistant turn.
        let a = ChatMessage::tool_response("toolu_1", "a", "ra");
        let b = ChatMessage::tool_response("toolu_2", "b", "rb");
        let out = build_anthropic_messages(&[a, b], false);
        assert_eq!(out.len(), 1, "two tool results → one user turn");
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(v[0]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(v[0]["content"][1]["tool_use_id"], "toolu_2");
    }

    #[test]
    fn full_turn_sequence_alternates_correctly() {
        // user → assistant(tool_use) → tool_result → assistant(text)
        let call = ProtoToolCall {
            id: "toolu_1".into(),
            name: "roost_read".into(),
            args: json!({"paths": ["x"]}),
            provider_metadata: None,
        };
        let msgs = vec![
            ChatMessage::user("read x"),
            ChatMessage::model_with_tools("", vec![call]),
            ChatMessage::tool_response("toolu_1", "roost_read", "content of x"),
            ChatMessage::model("Here it is."),
        ];
        let out = build_anthropic_messages(&msgs, false);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "user");
        assert_eq!(out[1].role, "assistant");
        assert_eq!(out[2].role, "user"); // tool_result turn
        assert_eq!(out[3].role, "assistant");
    }

    /// Serialize a request the way the provider builds one for `model`.
    fn request_json(model: &str) -> Value {
        let mode = thinking_mode_for(model);
        let (thinking, output_config) = thinking_fields(mode);
        serde_json::to_value(AnthropicRequest {
            model,
            max_tokens: mode.max_tokens(),
            stream: true,
            system: None,
            messages: build_anthropic_messages(&[ChatMessage::user("hi")], false),
            tools: Vec::new(),
            thinking,
            output_config,
        })
        .unwrap()
    }

    #[test]
    fn request_serializes_with_thinking_disabled_and_top_level_system() {
        let (thinking, output_config) = thinking_fields(thinking_mode_for("claude-sonnet-5"));
        let req = AnthropicRequest {
            model: "claude-sonnet-5",
            max_tokens: 8192,
            stream: true,
            system: Some("be helpful".into()),
            messages: build_anthropic_messages(&[ChatMessage::user("hi")], false),
            tools: build_anthropic_tools(&[]),
            thinking,
            output_config,
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["model"], "claude-sonnet-5");
        assert_eq!(v["max_tokens"], 8192);
        assert_eq!(v["stream"], true);
        assert_eq!(v["system"], "be helpful");
        assert_eq!(v["thinking"]["type"], "disabled");
        // Empty tools omitted from the wire.
        assert!(v.get("tools").is_none());
    }

    // ── Thinking per model ────────────────────────────────────────────
    //
    // Regression (2026-12 provider audit): every request carried a hard-coded
    // `thinking: {"type":"disabled"}`. Anthropic's migration guides say the
    // newest models reject it with a 400 — Claude Opus 5.5 ("thinking can't be
    // disabled", every effort level), Fable and Mythos (thinking is always on),
    // and Sonnet 5.5 (`between_tools` is its off switch) — so a user who pasted
    // a valid key and picked the current model got a 400 on every message.

    #[test]
    fn models_that_reject_disabled_are_never_sent_it() {
        for m in [
            "claude-opus-5-5",
            "claude-fable-5",
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "claude-mythos-5-2",
        ] {
            assert_eq!(thinking_mode_for(m), ThinkingMode::Adaptive, "{m}");
            let v = request_json(m);
            assert_eq!(v["thinking"]["type"], "adaptive", "{m}");
            assert_eq!(v["output_config"]["effort"], "low", "{m}");
            assert!(
                !v.to_string().contains("disabled"),
                "{m} must not be sent `disabled`: {v}"
            );
        }
    }

    #[test]
    fn sonnet_5_5_uses_between_tools_with_no_other_thinking_field() {
        assert_eq!(
            thinking_mode_for("claude-sonnet-5-5"),
            ThinkingMode::BetweenTools
        );
        let v = request_json("claude-sonnet-5-5");
        // `between_tools` rejects `display`, `budget_tokens`, … alongside it.
        assert_eq!(v["thinking"], json!({"type": "between_tools"}));
        assert!(v.get("output_config").is_none(), "no effort change: {v}");
    }

    #[test]
    fn models_that_accept_disabled_keep_getting_it() {
        for m in [
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-haiku-5-5",
        ] {
            assert_eq!(thinking_mode_for(m), ThinkingMode::Disabled, "{m}");
            let v = request_json(m);
            assert_eq!(v["thinking"], json!({"type": "disabled"}), "{m}");
            assert!(v.get("output_config").is_none(), "{m}: {v}");
        }
        // Unrecognised / empty ids keep the behaviour existing installs have.
        for m in ["", "some-future-model", "claude-"] {
            assert_eq!(thinking_mode_for(m), ThinkingMode::Disabled, "{m:?}");
        }
    }

    #[test]
    fn later_releases_of_the_always_thinking_lines_are_adaptive() {
        for m in [
            "claude-opus-5-6",
            "claude-opus-6",
            "claude-sonnet-5-6",
            "claude-sonnet-6",
        ] {
            assert_eq!(thinking_mode_for(m), ThinkingMode::Adaptive, "{m}");
        }
        // Case and surrounding whitespace in a pasted id don't matter.
        assert_eq!(
            thinking_mode_for("  Claude-Opus-5-5 "),
            ThinkingMode::Adaptive
        );
    }

    #[test]
    fn a_thinking_request_leaves_room_for_the_thinking() {
        assert!(ThinkingMode::Adaptive.max_tokens() > ThinkingMode::Disabled.max_tokens());
        assert_eq!(request_json("claude-opus-5-5")["max_tokens"], 16_384);
        assert_eq!(request_json("claude-sonnet-5")["max_tokens"], 8_192);
    }

    // ── Thinking-block capture + replay ───────────────────────────────

    fn start_block(json_text: &str) -> BlockStart {
        serde_json::from_str(json_text).unwrap()
    }

    fn delta_of(json_text: &str) -> BlockDelta {
        serde_json::from_str(json_text).unwrap()
    }

    #[test]
    fn capture_assembles_thinking_text_and_signature_in_block_order() {
        let mut cap = ThinkingCapture::default();
        // A real stream opens the thinking block at index 0 with empty text,
        // streams `thinking_delta`s, then ONE `signature_delta`.
        cap.start(
            0,
            &start_block(r#"{"type":"thinking","thinking":"","signature":""}"#),
        )
        .unwrap();
        cap.delta(
            0,
            &delta_of(r#"{"type":"thinking_delta","thinking":"Let me "}"#),
        )
        .unwrap();
        cap.delta(
            0,
            &delta_of(r#"{"type":"thinking_delta","thinking":"check."}"#),
        )
        .unwrap();
        cap.delta(
            0,
            &delta_of(r#"{"type":"signature_delta","signature":"EqQB"}"#),
        )
        .unwrap();
        // A tool_use block and text deltas are not thinking: ignored.
        cap.start(
            1,
            &start_block(r#"{"type":"tool_use","id":"toolu_1","name":"t"}"#),
        )
        .unwrap();
        cap.delta(
            1,
            &delta_of(r#"{"type":"input_json_delta","partial_json":"{}"}"#),
        )
        .unwrap();
        let meta = cap.into_metadata().expect("one replayable block");
        assert_eq!(
            meta,
            json!({ THINKING_BLOCKS_KEY: [
                {"type": "thinking", "thinking": "Let me check.", "signature": "EqQB"}
            ]})
        );
    }

    #[test]
    fn omitted_display_still_replays_the_signature() {
        // Default `display: "omitted"`: empty text, signature only.
        let mut cap = ThinkingCapture::default();
        cap.start(0, &start_block(r#"{"type":"thinking","thinking":""}"#))
            .unwrap();
        cap.delta(
            0,
            &delta_of(r#"{"type":"signature_delta","signature":"sig-only"}"#),
        )
        .unwrap();
        let meta = cap.into_metadata().unwrap();
        assert_eq!(meta[THINKING_BLOCKS_KEY][0]["thinking"], "");
        assert_eq!(meta[THINKING_BLOCKS_KEY][0]["signature"], "sig-only");
    }

    #[test]
    fn redacted_thinking_is_kept_and_unsigned_thinking_is_dropped() {
        let mut cap = ThinkingCapture::default();
        cap.start(
            0,
            &start_block(r#"{"type":"thinking","thinking":"unsigned"}"#),
        )
        .unwrap();
        cap.start(
            2,
            &start_block(r#"{"type":"redacted_thinking","data":"enc"}"#),
        )
        .unwrap();
        let meta = cap.into_metadata().unwrap();
        let blocks = meta[THINKING_BLOCKS_KEY].as_array().unwrap();
        assert_eq!(
            blocks.len(),
            1,
            "unsigned thinking can't be replayed: {meta}"
        );
        assert_eq!(blocks[0]["type"], "redacted_thinking");
        assert_eq!(blocks[0]["data"], "enc");
    }

    #[test]
    fn nothing_captured_means_no_metadata() {
        let mut cap = ThinkingCapture::default();
        cap.start(0, &start_block(r#"{"type":"text"}"#)).unwrap();
        assert!(cap.into_metadata().is_none());
    }

    #[test]
    fn endless_thinking_is_stopped_at_the_data_cap() {
        let mut cap = ThinkingCapture::default();
        cap.start(0, &start_block(r#"{"type":"thinking"}"#))
            .unwrap();
        let mib = "x".repeat(1024 * 1024);
        let d = BlockDelta {
            delta_type: "thinking_delta".into(),
            text: None,
            partial_json: None,
            thinking: Some(mib.clone()),
            signature: None,
        };
        let mut result = Ok(());
        for _ in 0..(MAX_STREAMED_TOOL_ARG_BYTES / mib.len() + 1) {
            result = cap.delta(0, &d);
            if result.is_err() {
                break;
            }
        }
        let err = result.unwrap_err();
        assert!(err.contains("reasoning"), "{err}");
    }

    fn call_with_thinking() -> ProtoToolCall {
        ProtoToolCall {
            id: "toolu_1".into(),
            name: "roost_search".into(),
            args: json!({"query": "fitness"}),
            provider_metadata: Some(json!({ THINKING_BLOCKS_KEY: [
                {"type": "thinking", "thinking": "", "signature": "sig1"},
                {"type": "redacted_thinking", "data": "enc"},
            ]})),
        }
    }

    #[test]
    fn replay_puts_thinking_blocks_first_then_text_then_tool_use() {
        let out = build_anthropic_messages(
            &[ChatMessage::model_with_tools(
                "Looking.",
                vec![call_with_thinking()],
            )],
            true,
        );
        let v = serde_json::to_value(&out).unwrap();
        let c = &v[0]["content"];
        assert_eq!(c[0]["type"], "thinking");
        assert_eq!(c[0]["signature"], "sig1");
        assert_eq!(c[0]["thinking"], "");
        assert_eq!(c[1]["type"], "redacted_thinking");
        assert_eq!(c[1]["data"], "enc");
        assert_eq!(c[2]["type"], "text");
        assert_eq!(c[3]["type"], "tool_use");
    }

    #[test]
    fn replay_is_off_when_the_request_disables_thinking() {
        let out = build_anthropic_messages(
            &[ChatMessage::model_with_tools(
                "Looking.",
                vec![call_with_thinking()],
            )],
            false,
        );
        let s = serde_json::to_string(&out).unwrap();
        assert!(!s.contains("thinking"), "{s}");
        assert!(!s.contains("signature"), "{s}");
    }

    #[test]
    fn replay_ignores_other_providers_metadata_and_malformed_entries() {
        let mut call = call_with_thinking();
        // Another provider's blob (a Gemini signature) is not ours to send.
        let mut other = call_with_thinking();
        other.provider_metadata = Some(json!({"gemini_thought_signature": "abc"}));
        // Malformed entries: unsigned thinking, unknown type, wrong shape.
        call.provider_metadata = Some(json!({ THINKING_BLOCKS_KEY: [
            {"type": "thinking", "thinking": "no signature"},
            {"type": "mystery", "data": "x"},
            "not an object",
            {"type": "thinking", "thinking": "", "signature": "good"},
        ]}));
        let out = build_anthropic_messages(
            &[
                ChatMessage::model_with_tools("", vec![other]),
                ChatMessage::model_with_tools("", vec![call]),
            ],
            true,
        );
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["content"][0]["type"], "tool_use", "{v}");
        assert_eq!(v[1]["content"][0]["type"], "thinking");
        assert_eq!(v[1]["content"][0]["signature"], "good");
        assert_eq!(v[1]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn captured_metadata_round_trips_through_replay() {
        // Capture from a stream, attach to the tool call, rebuild the turn.
        let mut cap = ThinkingCapture::default();
        cap.start(0, &start_block(r#"{"type":"thinking","thinking":""}"#))
            .unwrap();
        cap.delta(
            0,
            &delta_of(r#"{"type":"signature_delta","signature":"S"}"#),
        )
        .unwrap();
        let mut call = call_with_thinking();
        call.provider_metadata = cap.into_metadata();
        let out = build_anthropic_messages(&[ChatMessage::model_with_tools("", vec![call])], true);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v[0]["content"][0]["type"], "thinking");
        assert_eq!(v[0]["content"][0]["signature"], "S");
    }

    #[test]
    fn parse_content_block_start_tool_use() {
        let raw = r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_9","name":"roost_read","input":{}}}"#;
        let ev: StreamEventWire = serde_json::from_str(raw).unwrap();
        match ev {
            StreamEventWire::ContentBlockStart {
                index,
                content_block,
            } => {
                assert_eq!(index, 1);
                assert_eq!(content_block.block_type, "tool_use");
                assert_eq!(content_block.id.as_deref(), Some("toolu_9"));
                assert_eq!(content_block.name.as_deref(), Some("roost_read"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parse_text_delta_and_input_json_delta() {
        let text =
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#;
        match serde_json::from_str::<StreamEventWire>(text).unwrap() {
            StreamEventWire::ContentBlockDelta { delta, .. } => {
                assert_eq!(delta.delta_type, "text_delta");
                assert_eq!(delta.text.as_deref(), Some("Hi"));
            }
            _ => panic!("expected delta"),
        }
        let json = r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"pa"}}"#;
        match serde_json::from_str::<StreamEventWire>(json).unwrap() {
            StreamEventWire::ContentBlockDelta { delta, .. } => {
                assert_eq!(delta.delta_type, "input_json_delta");
                assert_eq!(delta.partial_json.as_deref(), Some("{\"pa"));
            }
            _ => panic!("expected delta"),
        }
    }

    #[test]
    fn parse_message_delta_stop_reason() {
        let raw = r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#;
        match serde_json::from_str::<StreamEventWire>(raw).unwrap() {
            StreamEventWire::MessageDelta { delta } => {
                assert_eq!(delta.stop_reason.as_deref(), Some("tool_use"));
            }
            _ => panic!("expected message_delta"),
        }
    }

    #[test]
    fn parse_error_event() {
        let raw = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        match serde_json::from_str::<StreamEventWire>(raw).unwrap() {
            StreamEventWire::Error { error } => assert_eq!(error.message, "Overloaded"),
            _ => panic!("expected error"),
        }
    }

    #[test]
    fn unknown_events_do_not_fail_parsing() {
        // Events we don't consume (message_start, ping, content_block_stop,
        // and any future type) must fall into `Unknown` rather than error
        // the whole parse — the `#[serde(other)]` catch-all guarantees it.
        for raw in [
            r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}"#,
            r#"{"type":"ping"}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"some_future_event","foo":123}"#,
        ] {
            let ev: StreamEventWire = serde_json::from_str(raw).unwrap();
            assert!(
                matches!(ev, StreamEventWire::Unknown),
                "expected Unknown for {raw}"
            );
        }
    }

    #[test]
    fn parse_message_stop() {
        let ev: StreamEventWire = serde_json::from_str(r#"{"type":"message_stop"}"#).unwrap();
        assert!(matches!(ev, StreamEventWire::MessageStop));
    }
}
