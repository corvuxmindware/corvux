//! OpenAI direct chat provider — OpenAI's `chat/completions` API
//! (https://api.openai.com/v1/chat/completions).
//!
//! This is byte-for-byte the same wire shape OpenRouter speaks (OpenRouter
//! is an OpenAI-compatible gateway), so this file reuses the shared
//! `tool_translator::openai_compat` builders and the shared
//! `streaming::openai_compat_chat` drain. The only per-provider differences
//! versus `openrouter.rs` are:
//!   - base URL (`api.openai.com` instead of `openrouter.ai`),
//!   - no `HTTP-Referer` / `X-Title` attribution headers (OpenRouter-only),
//!   - auth is the user's own OpenAI key.
//!
//! Why direct OpenAI *and* OpenRouter: OpenRouter reaches OpenAI models
//! too, but a direct key avoids the gateway markup and keeps one fewer
//! third party in the request path (privacy-first — Locked Decision #4).
//!
//! GPT-5.x compatibility: OpenAI's current models (gpt-5.x) reject the
//! legacy `max_tokens` and `temperature` parameters — they require
//! `max_completion_tokens` and don't take a sampling temperature. So this
//! provider sends `max_completion_tokens` and omits both `max_tokens` and
//! `temperature`. `max_completion_tokens` is accepted by the older
//! GPT-4.x/4o lineup too, so one shape works for every OpenAI model.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tauri_specta::Event;

use crate::events;

use super::provider::{plain_text_turns, ChatMessage, ChatRole, LLMProvider};
use super::streaming::consumer::SseEvents;
use super::streaming::openai_compat_chat::spawn_openai_compat_chat;
use super::streaming::{push_capped, MAX_STREAMED_TEXT_BYTES};
use super::tool_protocol::{StreamEvent, ToolDef};
use super::tool_translator::openai_compat::{
    build_openai_messages, build_openai_tools, ApiError, ChatToolsRequest,
};

/// Default OpenAI base URL. Endpoint path (`/chat/completions`,
/// `/models`) is appended. Kept as a const (not a setting) — users who
/// need a custom base should use OpenRouter or another gateway; "OpenAI
/// direct" means api.openai.com.
pub const OPENAI_BASE: &str = "https://api.openai.com/v1";

/// Output-token cap sent as `max_completion_tokens` for non-reasoning models
/// (gpt-4o / gpt-4.1). Reasoning models get [`REASONING_COMPLETION_TOKENS`];
/// [`completion_token_cap`] picks. `agent_loop_v2`'s MAX_TOKENS recovery still
/// catches a hard cap.
const MAX_COMPLETION_TOKENS: u32 = 8192;

/// Cap for reasoning models (o-series, GPT-5+): the budget covers reasoning
/// tokens too, and OpenAI advises reserving at least 25,000. It is a ceiling,
/// not a charge — only tokens actually produced are billed.
const REASONING_COMPLETION_TOKENS: u32 = 32_000;

pub struct OpenAiChat {
    api_key: crate::sensitive::SecretString,
    model: String,
}

impl OpenAiChat {
    /// `_client` is accepted so existing call sites keep compiling, and is
    /// deliberately ignored: requests use `ai::http::cloud_chat_client` (no
    /// redirects, connect + idle timeouts) instead of the shared client (AK-6).
    pub fn new(
        _client: Arc<Client>,
        api_key: crate::sensitive::SecretString,
        model: String,
    ) -> Self {
        Self { api_key, model }
    }
}

#[async_trait]
impl<R: tauri::Runtime + 'static> LLMProvider<R> for OpenAiChat {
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

/// The `reasoning_effort` to send with a tool-calling request, if any.
///
/// OpenAI: "Starting with GPT-5.4, Chat Completions does not support tool
/// calling with `reasoning_effort` values other than `none`" (Migrate to
/// Responses API guide). GPT-5.5's default effort is `medium`, so without this
/// every agent turn on the default model was a request OpenAI doesn't support.
/// `none` costs the model's deliberation, which is the price of staying on
/// Chat Completions; the Responses API would lift it but is a separate wire
/// format.
///
/// Sent ONLY for GPT-5.4 and later 5.x, because older models (gpt-4o,
/// gpt-4.1, o-series, gpt-5/5.1-5.3) reject the parameter or don't need it.
/// GPT-6 is NOT here: GPT-6 Astra returns 400 on `none`, 6.1 Sol and the 6.2
/// models reject it too, and OpenAI says Astra and Sol "require the Responses
/// API for tool calling" — see [`needs_responses_api_for_tools`]. `-pro`,
/// `chat` and `codex` variants are excluded: Pro models take only
/// `medium`/`high`/`xhigh` and are Responses-only, and the others are not
/// tool-calling reasoning models.
pub(crate) fn tool_reasoning_effort(model: &str) -> Option<&'static str> {
    let id = model.trim().to_ascii_lowercase();
    if id.contains("-pro") || id.contains("chat") || id.contains("codex") {
        return None;
    }
    let (major, minor) = gpt_version(&id)?;
    (major == 5 && minor >= 4).then_some("none")
}

/// `gpt-<major>[.<minor>]…` → `(major, minor)`; `None` for any other id.
/// `gpt-5.4-nano` → (5, 4), `gpt-5-mini` → (5, 0), `gpt-6.3-astra` → (6, 3).
fn gpt_version(model: &str) -> Option<(u32, u32)> {
    let id = model.trim().to_ascii_lowercase();
    let rest = id.strip_prefix("gpt-")?;
    let mut parts = rest.splitn(2, '.');
    let major: u32 = digits_prefix(parts.next()?)?;
    let minor: u32 = parts.next().and_then(digits_prefix).unwrap_or(0);
    Some((major, minor))
}

/// GPT-6 and later can't call tools on Chat Completions — the only OpenAI API
/// Corvux speaks. (`none` effort is refused, and any other effort with tools is
/// unsupported on Chat Completions from GPT-5.4 on.) Every agent turn sends
/// tools, so such a model is refused up front with [`GPT6_TOOLS_UNSUPPORTED`]
/// instead of a raw 400 from OpenAI.
pub(crate) fn needs_responses_api_for_tools(model: &str) -> bool {
    gpt_version(model).is_some_and(|(major, _)| major >= 6)
}

/// Shown when a GPT-6 model is chosen. Plain words: it reaches the chat panel.
pub(crate) const GPT6_TOOLS_UNSUPPORTED: &str =
    "This OpenAI model (GPT-6 or newer) can only use tools through OpenAI's newer \
     Responses API, which Corvux doesn't support yet, so it can't search or edit \
     your notes. Open Settings → AI → OpenAI and choose GPT-5.5.";

/// A reasoning model: the o-series and GPT-5 or newer. These spend part of the
/// output budget thinking and refuse some classic parameters.
fn is_reasoning_model(model: &str) -> bool {
    let id = model.trim().to_ascii_lowercase();
    let o_series = id
        .strip_prefix('o')
        .and_then(|r| r.chars().next())
        .is_some_and(|c| c.is_ascii_digit());
    o_series || gpt_version(&id).is_some_and(|(major, _)| major >= 5)
}

/// `max_completion_tokens` for a model. It covers "visible output tokens and
/// reasoning tokens", and OpenAI advises "reserving at least 25,000 tokens" for
/// reasoning models, or a long final answer at the default effort can come
/// back empty with `finish_reason: length` (billed, nothing shown). Older
/// models keep 8192 — gpt-4o's output ceiling is 16,384, so a bigger cap there
/// would itself be a 400.
fn completion_token_cap(model: &str) -> u32 {
    if is_reasoning_model(model) {
        REASONING_COMPLETION_TOKENS
    } else {
        MAX_COMPLETION_TOKENS
    }
}

/// The legacy path's stop sequence. Reasoning models refuse `stop` (documented
/// for o3/o4-mini; reported for GPT-5.x as "Unsupported parameter: 'stop'"),
/// which turned the agent's final no-tool answer into a 400.
fn legacy_stop(model: &str) -> Vec<String> {
    if is_reasoning_model(model) {
        Vec::new()
    } else {
        vec!["</tool_call>".to_string()]
    }
}

/// `reasoning_effort` for a request carrying `tool_count` tool definitions: a
/// tool-less request (the final answer pass) keeps the model's default effort.
fn request_reasoning_effort(model: &str, tool_count: usize) -> Option<&'static str> {
    if tool_count == 0 {
        None
    } else {
        tool_reasoning_effort(model)
    }
}

/// Leading ASCII digits of `s` as a number (`"5-nano"` → 5, `"nano"` → None).
fn digits_prefix(s: &str) -> Option<u32> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..end].parse().ok()
}

// ── Legacy (text-only) request/response types ───────────────────────
// Mirror openrouter.rs. Used only on the `use_native_tools = false`
// escape-hatch path.

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage>,
    stream: bool,
    // No `temperature` — GPT-5.x rejects it. `max_completion_tokens` (not
    // the legacy `max_tokens`) for the same reason.
    max_completion_tokens: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<String>,
}

#[derive(Serialize)]
struct OpenAiMessage {
    role: &'static str,
    content: String,
}

#[derive(Deserialize, Debug)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Deserialize, Debug)]
struct StreamChoice {
    #[serde(default)]
    delta: Option<Delta>,
}

#[derive(Deserialize, Debug)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
}

/// Non-reversible key fingerprint for logs — first 8 hex of blake3(key).
/// Never logs any real bytes of the secret. Mirrors `openrouter::fingerprint`
/// (private there; duplicated rather than widening that module's surface).
fn fingerprint(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    let hash = blake3::hash(trimmed.as_bytes());
    format!("hash:{}", &hash.to_hex().as_str()[..8])
}

async fn stream_chat_impl<R: tauri::Runtime>(
    client: &Client,
    app: &tauri::AppHandle<R>,
    api_key: &str,
    model: &str,
    messages: Vec<ChatMessage>,
    system_context: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let url = format!("{}/chat/completions", OPENAI_BASE);

    tracing::info!(
        model = model,
        key_fingerprint = %fingerprint(api_key),
        key_len = api_key.trim().len(),
        "openai: dispatching chat"
    );

    let mut chat: Vec<OpenAiMessage> = Vec::with_capacity(messages.len() + 1);
    if let Some(ctx) = system_context {
        if !ctx.is_empty() {
            chat.push(OpenAiMessage {
                role: "system",
                content: ctx,
            });
        }
    }
    // Tool results become user text; empty turns dropped; roles alternate.
    for m in plain_text_turns(messages) {
        chat.push(OpenAiMessage {
            role: match m.role {
                ChatRole::User => "user",
                ChatRole::Model => "assistant",
                // Legacy path inlines tool results as user turns, same as
                // openrouter.rs. The native path uses the proper "tool" role.
                ChatRole::Tool => "user",
            },
            content: m.content,
        });
    }

    let body = ChatRequest {
        model,
        messages: chat,
        stream: true,
        max_completion_tokens: completion_token_cap(model),
        stop: legacy_stop(model),
    };

    // `bearer_auth` marks the value sensitive; a hand-built Authorization
    // header does not (AK-9).
    let response = client
        .post(&url)
        .bearer_auth(api_key)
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
            "openai: request rejected"
        );
        return Err(format!("OpenAI API error ({}): {}", status, body_text));
    }

    let mut events = SseEvents::new(response.bytes_stream(), cancel.clone());
    let mut full_text = String::new();

    while let Some(event) = events.next_event().await? {
        for line in event.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let resp: StreamChunk = match serde_json::from_str(data) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if let Some(err) = resp.error {
                events::AiError(err.message.clone()).emit(app).ok();
                return Err(err.message);
            }
            let Some(text) = resp
                .choices
                .first()
                .and_then(|c| c.delta.as_ref())
                .and_then(|d| d.content.as_deref())
            else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            // AT-6: bounded; past the cap the reply is stopped.
            push_capped(&mut full_text, text, MAX_STREAMED_TEXT_BYTES, "text")?;
            events::AiChunk(text.to_string()).emit(app).ok();
        }
    }

    events::AiDone(full_text.clone()).emit(app).ok();
    Ok(full_text)
}

/// Native function-calling path. Builds the OpenAI-compat request and
/// hands the response to the shared drain (`spawn_openai_compat_chat`).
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
    // GPT-6+ can't call tools on Chat Completions; say so plainly instead of
    // passing OpenAI's raw 400 through. Nothing is sent.
    if !tools.is_empty() && needs_responses_api_for_tools(&model) {
        return Err(GPT6_TOOLS_UNSUPPORTED.to_string());
    }

    let url = format!("{}/chat/completions", OPENAI_BASE);

    tracing::info!(
        model = %model,
        key_fingerprint = %fingerprint(&api_key),
        key_len = api_key.trim().len(),
        tools = tools.len(),
        "openai: dispatching chat_with_tools"
    );

    let chat = build_openai_messages(system_context, &messages);
    let body = ChatToolsRequest {
        model: &model,
        messages: chat,
        stream: true,
        // GPT-5.x rejects `temperature` and `max_tokens`; `max_completion_tokens`
        // is accepted by both the GPT-4.x and GPT-5.x lines, so use it
        // universally and omit the other two. See module docs.
        temperature: None,
        max_tokens: None,
        max_completion_tokens: Some(completion_token_cap(&model)),
        reasoning_effort: request_reasoning_effort(&model, tools.len()),
        tools: build_openai_tools(&tools),
    };

    let response = client
        .post(&url)
        .bearer_auth(api_key.as_ref())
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
            "openai: request rejected"
        );
        return Err(format!("OpenAI API error ({}): {}", status, body_text));
    }

    Ok(spawn_openai_compat_chat(response, app, cancel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_request_serializes_with_openai_schema() {
        let req = ChatRequest {
            model: "gpt-5.5",
            messages: vec![
                OpenAiMessage {
                    role: "system",
                    content: "sys".into(),
                },
                OpenAiMessage {
                    role: "user",
                    content: "hi".into(),
                },
            ],
            stream: true,
            max_completion_tokens: completion_token_cap("gpt-5.5"),
            stop: legacy_stop("gpt-5.5"),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["model"], "gpt-5.5");
        assert_eq!(json["stream"], true);
        assert_eq!(json["messages"][0]["role"], "system");
        assert_eq!(json["max_completion_tokens"], REASONING_COMPLETION_TOKENS);
        // GPT-5.x rejects these — must be absent.
        assert!(json.get("temperature").is_none());
        assert!(json.get("max_tokens").is_none());
        assert!(json.get("stop").is_none());
    }

    #[test]
    fn stream_chunk_parses_content_delta() {
        let raw = r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"}}]}"#;
        let parsed: StreamChunk = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed
                .choices
                .first()
                .and_then(|c| c.delta.as_ref())
                .and_then(|d| d.content.as_deref()),
            Some("Hi")
        );
    }

    #[test]
    fn stream_chunk_surfaces_error_envelope() {
        let raw = r#"{"error":{"message":"invalid_api_key"}}"#;
        let parsed: StreamChunk = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.error.unwrap().message, "invalid_api_key");
    }

    #[test]
    fn fingerprint_never_leaks_key_bytes() {
        let fp = fingerprint("sk-secret-value-1234567890");
        assert!(fp.starts_with("hash:"));
        assert!(!fp.contains("secret"));
        assert_eq!(fingerprint("").as_str(), "<empty>");
    }

    #[test]
    fn base_url_is_openai() {
        assert_eq!(OPENAI_BASE, "https://api.openai.com/v1");
    }

    // Regression (2026-12 provider audit): the default model `gpt-5.5` has a
    // default reasoning effort of `medium`, and OpenAI documents that "Starting
    // with GPT-5.4, Chat Completions does not support tool calling with
    // `reasoning_effort` values other than `none`". Corvux sent tools with no
    // `reasoning_effort`, i.e. a request OpenAI doesn't support, on every agent
    // turn with the default OpenAI model.

    #[test]
    fn gpt_5_4_and_later_get_effort_none_with_tools() {
        for m in [
            "gpt-5.4",
            "gpt-5.4-nano",
            "gpt-5.4-mini",
            "gpt-5.5",
            "gpt-5.5-2026-04-23",
            "gpt-5.10",
            "GPT-5.5",
            " gpt-5.5 ",
        ] {
            assert_eq!(tool_reasoning_effort(m), Some("none"), "{m:?}");
            assert_eq!(request_reasoning_effort(m, 3), Some("none"), "{m:?}");
        }
    }

    #[test]
    fn older_or_non_reasoning_models_never_get_a_reasoning_effort() {
        // gpt-4o / 4.1 / o-series reject the parameter outright.
        for m in [
            "gpt-4o",
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-3.5-turbo",
            "o3",
            "o4-mini",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5.1",
            "gpt-5.2",
            "gpt-5.3-codex",
            // Pro models are Responses-only and take medium/high/xhigh only.
            "gpt-5.5-pro",
            "gpt-6.2-astra-pro",
            // Non-reasoning chat variant.
            "gpt-5.2-chat-latest",
            "",
            "gpt-",
            "gpt-x",
            "claude-sonnet-5",
        ] {
            assert_eq!(tool_reasoning_effort(m), None, "{m:?}");
        }
    }

    #[test]
    fn gpt_6_is_refused_for_tools_and_never_sent_effort_none() {
        // GPT-6 Astra returns 400 on `none`; 6.1 Sol and 6.2 reject it; Astra
        // and Sol need the Responses API for tools. Sending `none` (the old
        // behaviour for major >= 6) was a guaranteed 400 on every agent turn.
        for m in [
            "gpt-6-luna",
            "gpt-6.1-terra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
            "GPT-6.3-Astra",
        ] {
            assert_eq!(tool_reasoning_effort(m), None, "{m:?}");
            assert!(needs_responses_api_for_tools(m), "{m:?}");
        }
        for m in [
            "gpt-5.5",
            "gpt-5.4-nano",
            "gpt-4o",
            "o3",
            "claude-sonnet-5",
            "",
        ] {
            assert!(!needs_responses_api_for_tools(m), "{m:?}");
        }
        assert!(GPT6_TOOLS_UNSUPPORTED.contains("GPT-5.5"));
    }

    #[test]
    fn reasoning_models_get_a_big_cap_and_no_stop_sequence() {
        // `max_completion_tokens` includes reasoning tokens (OpenAI: reserve at
        // least 25,000), and reasoning models refuse `stop` — both broke the
        // agent's final no-tool answer on GPT-5.x.
        for m in [
            "gpt-5.5",
            "gpt-5.4-nano",
            "gpt-5",
            "gpt-5-mini",
            "o3",
            "o4-mini",
            "gpt-6.3-astra",
        ] {
            assert!(completion_token_cap(m) >= 25_000, "{m:?}");
            assert!(legacy_stop(m).is_empty(), "{m:?}");
        }
        // gpt-4o's output ceiling is 16,384: keep the old cap and stop sequence.
        for m in ["gpt-4o", "gpt-4.1-mini", "gpt-3.5-turbo"] {
            assert_eq!(completion_token_cap(m), 8192, "{m:?}");
            assert_eq!(legacy_stop(m), vec!["</tool_call>".to_string()], "{m:?}");
        }
        // Not mistaken for the o-series.
        assert!(!is_reasoning_model("omni-something"));
    }

    #[test]
    fn a_tool_less_request_keeps_the_models_default_effort() {
        assert_eq!(request_reasoning_effort("gpt-5.5", 0), None);
    }

    #[test]
    fn reasoning_effort_reaches_the_wire_only_when_set() {
        use crate::ai::tool_translator::openai_compat::ChatToolsRequest;
        let make = |effort| {
            serde_json::to_value(ChatToolsRequest {
                reasoning_effort: effort,
                model: "gpt-5.5",
                messages: Vec::new(),
                stream: true,
                temperature: None,
                max_tokens: None,
                max_completion_tokens: Some(8192),
                tools: Vec::new(),
            })
            .unwrap()
        };
        assert_eq!(make(Some("none"))["reasoning_effort"], "none");
        assert!(make(None).get("reasoning_effort").is_none());
    }
}
