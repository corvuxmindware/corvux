//! "Test connection" IPCs for the Settings → AI panel.
//!
//! Both probes hit each provider's `/models` endpoint with the user-
//! supplied key. That validates authentication WITHOUT spending any
//! generation tokens — the request is metered as a list call (free
//! tier on Gemini, no charge on OpenRouter even on a paid key).
//!
//! Why we don't reuse the existing `LLMProvider::stream` path: that
//! requires building an entire `Vec<ChatMessage>` + a system prompt and
//! consuming the first SSE chunk before we know whether auth worked.
//! It would also burn 1+ output tokens per click. The /models probe
//! returns a definitive 200 / 401 / 403 in one round-trip.
//!
//! Result shape is intentionally narrow — `ok` + `latency_ms` +
//! `error_message` + a small descriptive `summary`. Frontend renders
//! green/red inline, doesn't try to parse the summary.
//!
//! Privacy: the IPC takes the key the user just typed. When that field is
//! empty ("test the key I already saved") the backend substitutes the saved
//! key itself — the webview never holds a saved key (sharp-edges F11). A saved
//! key is only ever sent to the provider's own fixed host, or, for Ollama, to
//! the saved server address. No persistence, no logging —
//! `tracing::debug!` only logs the latency + status, never the key or
//! response body.
//!
//! Every probe here uses the no-redirect client (`ai::http::no_redirect_client`,
//! review AK-1/AK-6): reqwest strips `Authorization` on a cross-host redirect
//! but NOT the `x-goog-api-key` / `x-api-key` headers, and for Ollama the
//! address itself is renderer-supplied. Every probe has a total timeout, and
//! every body — success or error — is read with a size cap.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::State;

use super::ollama_models::{
    authorize_ollama_probe, resolve_ollama_probe, saved_settings, OLLAMA_PROBE_TIMEOUT,
    PROBE_APPROVALS,
};
use super::settings::effective_probe_key;
use super::types::SettingsState;
use crate::ai::http::{
    bounded_json, error_body, no_redirect_client, redirect_refused, MAX_MODEL_LIST_BYTES,
    MAX_SMALL_JSON_BYTES,
};
use crate::commands::native_confirm::OsDialog;

/// Total budget for a cloud-provider key probe (connect to last body byte).
/// Generous enough for OpenRouter's full catalogue on a slow mobile link.
const CLOUD_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ConnectionTestResult {
    /// True when the probe got a 200 from the provider's models endpoint.
    pub ok: bool,
    /// Round-trip wall-clock to the first byte. Useful for spotting
    /// "it's slow but working" vs. "it's failing fast" — different
    /// triage paths.
    #[specta(type = u32)]
    pub latency_ms: u64,
    /// Short human-readable label the panel shows next to the latency.
    /// On success: number of models the provider exposes for this key.
    /// On failure: a one-liner derived from the HTTP status / error.
    pub summary: String,
    /// Populated only when `ok` is false. Contains the raw error
    /// (status line, network error message) so the user can include
    /// it in a bug report — but kept narrow enough to render in a
    /// settings panel without scrolling.
    pub error_message: Option<String>,
}

impl ConnectionTestResult {
    fn ok_with(latency_ms: u64, summary: String) -> Self {
        Self {
            ok: true,
            latency_ms,
            summary,
            error_message: None,
        }
    }
    fn fail(latency_ms: u64, summary: String, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            latency_ms,
            summary,
            error_message: Some(error.into()),
        }
    }
}

/// The model-catalogue shapes the cloud probes read: how many models the key
/// reaches, and their ids, so the probe can say whether the SAVED model is one
/// of them (a green key with a retired or mistyped model still fails on the
/// first message).
#[derive(Debug, Default, Deserialize)]
struct ModelCatalogue {
    /// Gemini: `{"models": [{"name": "models/gemini-3.8-flash"}, ...]}`.
    #[serde(default)]
    models: Vec<CatalogueEntry>,
    /// OpenRouter / OpenAI / Anthropic: `{"data": [{"id": "..."}, ...]}`.
    #[serde(default)]
    data: Vec<CatalogueEntry>,
    /// Gemini: present when more pages follow.
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
    /// Anthropic: `true` when more pages follow.
    #[serde(default)]
    has_more: bool,
}

/// One catalogue row; only the id is read (`id`, or Gemini's `name`).
#[derive(Debug, Default, Deserialize)]
struct CatalogueEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

impl ModelCatalogue {
    /// The list is the key's whole catalogue (no further page). Only then can
    /// "not in the list" be trusted.
    fn is_complete(&self) -> bool {
        self.next_page_token.as_deref().is_none_or(str::is_empty) && !self.has_more
    }
}

/// Whether `model` is in the catalogue. Gemini lists `models/<id>`; Anthropic
/// lists dated snapshots (`claude-haiku-4-5-20251001`) that an undated alias
/// (`claude-haiku-4-5`) points at, so `<model>-<date>` counts too — but only a
/// whole date ([`is_snapshot_date`]): `claude-sonnet` must not match
/// `claude-sonnet-5`, nor `claude-haiku-4` match `claude-haiku-4-5-20251001`.
fn model_listed(entries: &[CatalogueEntry], model: &str) -> bool {
    let want = model.trim().strip_prefix("models/").unwrap_or(model.trim());
    entries.iter().any(|e| {
        let Some(id) = e.id.as_deref().or(e.name.as_deref()) else {
            return false;
        };
        let id = id.strip_prefix("models/").unwrap_or(id);
        if id == want {
            return true;
        }
        id.strip_prefix(want)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(is_snapshot_date)
    })
}

/// A snapshot date suffix: `20251001` (Anthropic) or `2026-04-23` (OpenAI).
fn is_snapshot_date(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: &[u8]| r.iter().all(u8::is_ascii_digit);
    (b.len() == 8 && digits(b))
        || (b.len() == 10
            && digits(&b[..4])
            && b[4] == b'-'
            && digits(&b[5..7])
            && b[7] == b'-'
            && digits(&b[8..]))
}

/// The probe's one-line summary: how many models the key reaches, plus a
/// warning when the saved model is not among them.
fn catalogue_summary(
    catalogue: &ModelCatalogue,
    field: CatalogueField,
    saved_model: &str,
) -> String {
    let entries = match field {
        CatalogueField::Models => &catalogue.models,
        CatalogueField::Data => &catalogue.data,
    };
    let count = entries.len();
    let base = format!(
        "{count} model{} reachable",
        if count == 1 { "" } else { "s" }
    );
    let saved = saved_model.trim();
    if saved.is_empty() || entries.is_empty() || !catalogue.is_complete() {
        return base;
    }
    if model_listed(entries, saved) {
        base
    } else {
        format!(
            "{base} — but the saved model \"{}\" isn't one of them; chat will fail until you pick another",
            truncate(saved.to_string(), 80)
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum CatalogueField {
    Models,
    Data,
}

/// Send one fixed-host key probe and turn the answer into a result. Shared by
/// the four cloud probes so the timeout, redirect refusal and body caps cannot
/// drift between them.
async fn run_catalogue_probe(
    name: &'static str,
    req: reqwest::RequestBuilder,
    field: CatalogueField,
    saved_model: &str,
) -> ConnectionTestResult {
    let started = Instant::now();
    match req.timeout(CLOUD_PROBE_TIMEOUT).send().await {
        Ok(resp) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status();
            if let Some(msg) = redirect_refused(status) {
                tracing::warn!(latency_ms, status = %status, probe = name, "connection probe: redirect refused");
                return ConnectionTestResult::fail(
                    latency_ms,
                    "Redirected — not followed".into(),
                    msg,
                );
            }
            if status.is_success() {
                // An unreadable or oversized list still proves the key works.
                let catalogue: ModelCatalogue =
                    bounded_json(resp, MAX_MODEL_LIST_BYTES, CLOUD_PROBE_TIMEOUT)
                        .await
                        .unwrap_or_default();
                tracing::debug!(latency_ms, probe = name, "connection probe: ok");
                ConnectionTestResult::ok_with(
                    latency_ms,
                    catalogue_summary(&catalogue, field, saved_model),
                )
            } else {
                let body_excerpt = error_body(resp).await;
                tracing::warn!(latency_ms, status = %status, probe = name, "connection probe: rejected");
                ConnectionTestResult::fail(
                    latency_ms,
                    explain_status(status.as_u16()),
                    truncate(body_excerpt, 240),
                )
            }
        }
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            tracing::warn!(latency_ms, error = %e, probe = name, "connection probe: network error");
            ConnectionTestResult::fail(latency_ms, "Network error".into(), e.to_string())
        }
    }
}

/// Probe the Gemini API key against `models.list`. Hits
/// `GET https://generativelanguage.googleapis.com/v1beta/models` with
/// the key in the `x-goog-api-key` header — same auth pattern the
/// chat + embed providers use, so a successful probe == the same
/// auth surface chat will use.
#[tauri::command]
#[specta::specta]
pub async fn test_gemini_connection(
    api_key: String,
    settings_state: State<'_, SettingsState>,
) -> Result<ConnectionTestResult, String> {
    let (saved, saved_model) = settings_state
        .settings
        .lock()
        .map(|g| (g.gemini_api_key.clone(), g.model.clone()))
        .unwrap_or((None, String::new()));
    let key = effective_probe_key(&api_key, &saved);
    let key = key.as_str();
    if key.is_empty() {
        return Ok(ConnectionTestResult::fail(
            0,
            "No key provided".into(),
            "API key field is empty",
        ));
    }
    // pageSize=1000 (the maximum) so the whole catalogue fits one page and the
    // saved-model check sees every id.
    let url = "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000";
    let client = no_redirect_client()?;
    // AK-9: the key header is marked sensitive (kept out of Debug output).
    let req = crate::ai::http::secret_header(client.get(url), "x-goog-api-key", key)?;
    Ok(run_catalogue_probe("gemini", req, CatalogueField::Models, &saved_model).await)
}

/// Probe the OpenRouter key against `GET /api/v1/models` with
/// `Authorization: Bearer …`. Anonymous-shape endpoint, returns the
/// full model catalogue on success.
#[tauri::command]
#[specta::specta]
pub async fn test_openrouter_connection(
    api_key: String,
    settings_state: State<'_, SettingsState>,
) -> Result<ConnectionTestResult, String> {
    let (saved, saved_model) = settings_state
        .settings
        .lock()
        .map(|g| (g.openrouter_api_key.clone(), g.openrouter_model.clone()))
        .unwrap_or((None, String::new()));
    let key = effective_probe_key(&api_key, &saved);
    let key = key.as_str();
    if key.is_empty() {
        return Ok(ConnectionTestResult::fail(
            0,
            "No key provided".into(),
            "API key field is empty",
        ));
    }
    // Cheap structural pre-check — catches the paste-truncation footgun
    // before we even hit the network. Mirrors the inline validator on
    // the OpenRouter input.
    if !key.starts_with("sk-or-v1-") {
        return Ok(ConnectionTestResult::fail(
            0,
            "Key prefix wrong".into(),
            "Expected key to start with `sk-or-v1-`. Re-paste the full key from openrouter.ai/keys.",
        ));
    }

    let client = no_redirect_client()?;
    let req = client
        .get(format!("{}/models", crate::ai::openrouter::OPENROUTER_BASE))
        .bearer_auth(key);
    Ok(run_catalogue_probe("openrouter", req, CatalogueField::Data, &saved_model).await)
}

/// Ollama's `/api/version` answer. Only the version string is read.
#[derive(Debug, Deserialize)]
struct OllamaVersion {
    #[serde(default)]
    version: Option<String>,
}

/// GET `{base}/api/version` with the no-redirect client, a total timeout and
/// bounded reads. `base` has already been validated and, where needed,
/// confirmed by the user.
async fn probe_ollama_version(
    client: &reqwest::Client,
    base: &str,
    key: Option<&str>,
) -> ConnectionTestResult {
    let url = format!("{}/api/version", base);
    let started = Instant::now();
    let mut req = client.get(&url).timeout(OLLAMA_PROBE_TIMEOUT);
    if let Some(key) = key {
        req = req.bearer_auth(key);
    }

    match req.send().await {
        Ok(resp) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status();
            if let Some(msg) = redirect_refused(status) {
                tracing::warn!(latency_ms, status = %status, "test_ollama: redirect refused");
                return ConnectionTestResult::fail(
                    latency_ms,
                    "Redirected — not followed".into(),
                    msg,
                );
            }
            if status.is_success() {
                let version =
                    bounded_json::<OllamaVersion>(resp, MAX_SMALL_JSON_BYTES, OLLAMA_PROBE_TIMEOUT)
                        .await
                        .ok()
                        .and_then(|v| v.version)
                        .unwrap_or_else(|| "unknown".to_string());
                let version = truncate(version, 64);
                tracing::debug!(latency_ms, "test_ollama: ok");
                ConnectionTestResult::ok_with(latency_ms, format!("Ollama {} reachable", version))
            } else {
                let body_excerpt = error_body(resp).await;
                tracing::warn!(latency_ms, status = %status, "test_ollama: rejected");
                ConnectionTestResult::fail(
                    latency_ms,
                    explain_status(status.as_u16()),
                    truncate(body_excerpt, 240),
                )
            }
        }
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            tracing::warn!(latency_ms, error = %e, "test_ollama: network error");
            // The likely error is "not running" — call that out explicitly
            // so the user knows to start `ollama serve` rather than chase
            // a generic network gremlin.
            let hint = if e.is_connect() || e.is_timeout() {
                format!("Couldn't reach Ollama at {base}. Make sure `ollama serve` is running.")
            } else {
                "Network error".to_string()
            };
            ConnectionTestResult::fail(latency_ms, hint, e.to_string())
        }
    }
}

/// Probe a user's Ollama server. Hits `GET {base}/api/version` —
/// the cheapest reachability check, doesn't require any model to be
/// loaded, and returns `{"version": "0.x.y"}` on success. A 3s timeout
/// keeps the UI snappy when Ollama is down (default reqwest timeout
/// would hang ~30s).
///
/// `api_key` is optional — supplied only when the user fronts Ollama
/// with an auth proxy. Localhost setups leave it `None`.
///
/// Same policy as `list_ollama_models` (review AK-1): desktop only; the address
/// is validated like `save_settings`; an internet host that is not the saved
/// server needs the user's native confirmation; redirects are not followed.
#[tauri::command]
#[specta::specta]
pub async fn test_ollama_connection(
    app: tauri::AppHandle,
    base_url: String,
    api_key: Option<String>,
    settings_state: State<'_, SettingsState>,
) -> Result<ConnectionTestResult, String> {
    // Same address policy as save_settings; the saved token only ever goes to
    // the saved server (see `resolve_ollama_probe`).
    let probe = match resolve_ollama_probe(
        &base_url,
        api_key.as_deref(),
        &saved_settings(&settings_state),
    ) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ConnectionTestResult::fail(
                0,
                "Server address can't be used".into(),
                e,
            ))
        }
    };
    // Same rule as chat and the model list: a phone never dials plaintext
    // http:// from Rust (Audit 2026-06-08, LOW-9); https:// (Ollama Cloud) is
    // fine anywhere.
    if !crate::ai::ollama::ollama_allowed(probe.plaintext) {
        return Err(crate::ai::ollama::OLLAMA_MOBILE_NEEDS_HTTPS.into());
    }
    authorize_ollama_probe(&probe, &OsDialog(app), &PROBE_APPROVALS).await?;
    let client = no_redirect_client()?;
    Ok(probe_ollama_version(&client, &probe.url, probe.key.as_deref()).await)
}

/// Probe an OpenAI key against `GET /v1/models` with `Authorization:
/// Bearer …`. Returns the model catalogue count on success — same auth
/// surface the chat provider uses, so a green probe means chat will
/// authenticate too.
#[tauri::command]
#[specta::specta]
pub async fn test_openai_connection(
    api_key: String,
    settings_state: State<'_, SettingsState>,
) -> Result<ConnectionTestResult, String> {
    let (saved, saved_model) = settings_state
        .settings
        .lock()
        .map(|g| (g.openai_api_key.clone(), g.openai_model.clone()))
        .unwrap_or((None, String::new()));
    let key = effective_probe_key(&api_key, &saved);
    let key = key.as_str();
    if key.is_empty() {
        return Ok(ConnectionTestResult::fail(
            0,
            "No key provided".into(),
            "API key field is empty",
        ));
    }
    let client = no_redirect_client()?;
    let req = client
        .get(format!("{}/models", crate::ai::openai::OPENAI_BASE))
        .bearer_auth(key);
    Ok(run_catalogue_probe("openai", req, CatalogueField::Data, &saved_model).await)
}

/// Probe an Anthropic (Claude) key against `GET /v1/models` with the
/// native `x-api-key` + `anthropic-version` headers — the same auth the
/// Messages API chat provider uses.
#[tauri::command]
#[specta::specta]
pub async fn test_anthropic_connection(
    api_key: String,
    settings_state: State<'_, SettingsState>,
) -> Result<ConnectionTestResult, String> {
    let (saved, saved_model) = settings_state
        .settings
        .lock()
        .map(|g| (g.anthropic_api_key.clone(), g.anthropic_model.clone()))
        .unwrap_or((None, String::new()));
    let key = effective_probe_key(&api_key, &saved);
    let key = key.as_str();
    if key.is_empty() {
        return Ok(ConnectionTestResult::fail(
            0,
            "No key provided".into(),
            "API key field is empty",
        ));
    }
    let client = no_redirect_client()?;
    // AK-9: the key header is marked sensitive (kept out of Debug output).
    let req = crate::ai::http::secret_header(
        // limit=1000 (the maximum; the default page is 20) so the saved-model
        // check sees every id.
        client.get(format!(
            "{}/models?limit=1000",
            crate::ai::anthropic::ANTHROPIC_BASE
        )),
        "x-api-key",
        key,
    )?
    .header(
        "anthropic-version",
        crate::ai::tool_translator::anthropic::ANTHROPIC_VERSION,
    );
    Ok(run_catalogue_probe("anthropic", req, CatalogueField::Data, &saved_model).await)
}

/// Translate the HTTP status into a one-line summary the user can act on.
/// Falls through to the raw status code for anything we haven't seen.
fn explain_status(code: u16) -> String {
    match code {
        400 => "Bad request — key format may be malformed".into(),
        401 => "Unauthorized — key is invalid or revoked".into(),
        403 => "Forbidden — key lacks permission for this endpoint".into(),
        404 => "Not found — endpoint path may have changed".into(),
        429 => "Rate-limited — too many requests on this key".into(),
        500..=599 => format!("Provider error (HTTP {code}) — try again shortly"),
        other => format!("Unexpected status (HTTP {other})"),
    }
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    crate::ai::tools::truncate_utf8_with(&mut s, max, "…");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::http::test_server::{assert_never_dialed, redirect_trap, serve_once, wire};

    #[tokio::test]
    async fn the_ollama_probe_reports_a_redirect_and_never_follows_it() {
        let (first, target, hits) = redirect_trap().await;
        let client = no_redirect_client().unwrap();
        let r = probe_ollama_version(&client, &format!("http://{first}"), None).await;
        assert!(!r.ok);
        let err = r.error_message.unwrap_or_default();
        assert!(err.contains("redirect") && err.contains("302"), "{err}");
        assert!(!err.contains(&target.to_string()), "{err}");
        assert_never_dialed(&hits).await;
    }

    #[tokio::test]
    async fn a_key_probe_never_carries_its_header_through_a_redirect() {
        // reqwest strips `Authorization` on a cross-host hop but not
        // `x-api-key` / `x-goog-api-key` — with no redirect there is no hop.
        let (first, _target, hits) = redirect_trap().await;
        let client = no_redirect_client().unwrap();
        let req = client
            .get(format!("http://{first}/v1/models"))
            .header("x-api-key", "sk-ant-secret");
        let r = run_catalogue_probe("test", req, CatalogueField::Data, "").await;
        assert!(!r.ok);
        assert_eq!(r.summary, "Redirected — not followed");
        assert_never_dialed(&hits).await;
    }

    #[tokio::test]
    async fn probe_bodies_are_bounded() {
        let client = no_redirect_client().unwrap();

        // Error body: capped, then cut to one line for the panel.
        let addr = serve_once(wire("401 Unauthorized", &[b'x'; 100_000], true)).await;
        let r = run_catalogue_probe(
            "test",
            client.get(format!("http://{addr}/models")),
            CatalogueField::Data,
            "",
        )
        .await;
        assert!(!r.ok);
        assert!(r.error_message.unwrap_or_default().len() <= 240 + 3);

        // Success body over the cap: refused (counted as 0), never buffered.
        let addr = serve_once(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_MODEL_LIST_BYTES + 1
            )
            .into_bytes(),
        )
        .await;
        let r = run_catalogue_probe(
            "test",
            client.get(format!("http://{addr}/models")),
            CatalogueField::Data,
            "",
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.summary, "0 models reachable");

        // Normal catalogue still counts.
        let addr = serve_once(wire(
            "200 OK",
            br#"{"data":[{"id":"a"},{"id":"b"}]}"#,
            false,
        ))
        .await;
        let r = run_catalogue_probe(
            "test",
            client.get(format!("http://{addr}/models")),
            CatalogueField::Data,
            "",
        )
        .await;
        assert_eq!(r.summary, "2 models reachable");

        // Ollama version: an oversized /api/version reads as "unknown", and a
        // long version string is cut.
        let addr = serve_once(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_SMALL_JSON_BYTES + 1
            )
            .into_bytes(),
        )
        .await;
        let r = probe_ollama_version(&client, &format!("http://{addr}"), None).await;
        assert_eq!(r.summary, "Ollama unknown reachable");
        let long = format!(r#"{{"version":"{}"}}"#, "9".repeat(5_000));
        let addr = serve_once(wire("200 OK", long.as_bytes(), false)).await;
        let r = probe_ollama_version(&client, &format!("http://{addr}"), None).await;
        assert!(r.ok && r.summary.len() < 100, "{}", r.summary);
    }

    #[test]
    fn truncates_provider_errors_at_utf8_boundaries() {
        assert_eq!(
            super::truncate("\u{754c}".repeat(100), 239),
            format!("{}\u{2026}", "\u{754c}".repeat(79))
        );
        assert_eq!(super::truncate("\u{1f600}".into(), 0), "\u{2026}");
    }

    fn catalogue(json: serde_json::Value) -> ModelCatalogue {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn the_probe_flags_a_saved_model_the_key_cannot_reach() {
        // Gemini lists `models/<id>`; gemini-2.5-flash was shut down 2026-12-01.
        let g = catalogue(serde_json::json!({"models":[
            {"name":"models/gemini-3.8-flash"},{"name":"models/gemini-3.5-flash-lite"}
        ]}));
        let ok = catalogue_summary(&g, CatalogueField::Models, "gemini-3.8-flash");
        assert_eq!(ok, "2 models reachable");
        let bad = catalogue_summary(&g, CatalogueField::Models, "gemini-2.5-flash");
        assert!(
            bad.contains("isn't one of them") && bad.contains("gemini-2.5-flash"),
            "{bad}"
        );

        // Anthropic lists dated snapshots; the undated alias still counts.
        let a = catalogue(serde_json::json!({"data":[
            {"id":"claude-haiku-4-5-20251001"},{"id":"claude-sonnet-5"}
        ],"has_more":false}));
        assert!(!catalogue_summary(&a, CatalogueField::Data, "claude-haiku-4-5").contains("isn't"));
        assert!(!catalogue_summary(&a, CatalogueField::Data, "claude-sonnet-5").contains("isn't"));
        // ...but a shorter name is not a snapshot of a longer one.
        assert!(catalogue_summary(&a, CatalogueField::Data, "claude-sonnet").contains("isn't"));
        assert!(catalogue_summary(&a, CatalogueField::Data, "claude-haiku-4").contains("isn't"));
        // OpenAI dated snapshot form.
        let o = catalogue(serde_json::json!({"data":[{"id":"gpt-5.5-2026-04-23"}]}));
        assert!(!catalogue_summary(&o, CatalogueField::Data, "gpt-5.5").contains("isn't"));
    }

    #[test]
    fn a_partial_list_or_no_saved_model_never_warns() {
        let paged = catalogue(serde_json::json!({"data":[{"id":"gpt-5.5"}],"has_more":true}));
        assert_eq!(
            catalogue_summary(&paged, CatalogueField::Data, "gpt-6.3-astra"),
            "1 model reachable"
        );
        let gpaged = catalogue(serde_json::json!({
            "models":[{"name":"models/a"}],"nextPageToken":"x"
        }));
        assert!(!catalogue_summary(&gpaged, CatalogueField::Models, "b").contains("isn't"));
        let full = catalogue(serde_json::json!({"data":[{"id":"gpt-5.5"}]}));
        assert_eq!(
            catalogue_summary(&full, CatalogueField::Data, ""),
            "1 model reachable"
        );
        // An unreadable body still proves the key: no warning.
        assert_eq!(
            catalogue_summary(&ModelCatalogue::default(), CatalogueField::Data, "x"),
            "0 models reachable"
        );
    }
}
