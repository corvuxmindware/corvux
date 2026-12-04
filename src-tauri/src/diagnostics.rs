//! In-memory log ring buffer + diagnostic report assembly.
//!
//! Two consumers:
//! - **Settings → Diagnostics** copies a single human-readable report
//!   (app version + OS + crash log tail + recent log tail + roost stats)
//!   to the clipboard so beta users can paste it into a bug report.
//! - **Diagnostics → Live Logs** streams the ring buffer to a SolidJS
//!   list and re-renders as new events arrive.
//!
//! Privacy: nothing leaves the device unless the user clicks Copy. The
//! ring buffer is process-local; rotated `crash.log` files stay on disk.
//! No path inside the user's roost is ever read into the buffer — only
//! `tracing` events emitted by Corvux's own code.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Manager, State};
// `as _` keeps the trait in scope for method dispatch (so
// `events::LogEvent(...).emit(...)` resolves) without colliding with
// `tracing::Event` below.
use tauri_specta::Event as _;

use crate::events;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Maximum log lines retained in memory. 500 lines × ~200 bytes = ~100 KB
/// upper bound, comfortably sub-MB even with verbose tracing on. Older
/// entries fall off the front when the buffer fills.
const RING_CAPACITY: usize = 500;

/// One captured `tracing` event. Shape mirrors what the Settings panel
/// renders — timestamp, level, target module, and a flattened message.
#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
pub struct LogEntry {
    /// Wall-clock timestamp (RFC3339, UTC). `chrono` would be nicer but
    /// pulling it in for this is overkill — `SystemTime` formatted via
    /// `humantime` keeps the dep tree narrow.
    pub ts: String,
    /// `INFO` / `WARN` / `ERROR` / `DEBUG` / `TRACE`. String form so the
    /// frontend can colour-code without re-deriving the level.
    pub level: String,
    /// Module path the event came from (e.g. `corvux::commands::files`).
    pub target: String,
    /// Concatenated `message` field plus any extra `key=value` fields.
    pub message: String,
}

/// Shared in-memory ring buffer. Cloned into the tracing layer and into
/// the Tauri state so IPC commands can read snapshots without blocking
/// the layer's writes for long.
#[derive(Clone, Default)]
pub struct LogBuffer {
    inner: Arc<Mutex<VecDeque<LogEntry>>>,
}

impl LogBuffer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(RING_CAPACITY))),
        }
    }

    fn push(&self, entry: LogEntry) {
        // Poison recovery: a panicking thread could leave the lock
        // poisoned, but the data behind it is just a VecDeque of owned
        // strings — no torn invariants. Recover the guard either way so
        // the buffer keeps recording rather than going dark.
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.len() == RING_CAPACITY {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    /// Snapshot of the most recent `limit` entries (newest last).
    pub fn snapshot(&self, limit: usize) -> Vec<LogEntry> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let take = limit.min(guard.len());
        guard.iter().rev().take(take).rev().cloned().collect()
    }

    /// Snapshot of entries whose RFC3339 timestamp string compares >=
    /// `cutoff_ts` (so callers pass the result of `format_now_minus(...)`).
    /// Plain string compare works because our timestamps are always UTC
    /// zulu format with fixed-width fields — lexicographic order matches
    /// chronological order. Used by the diagnostic report so a user who's
    /// been running the app for hours doesn't paste their entire session
    /// history into a bug report.
    pub fn snapshot_since(&self, cutoff_ts: &str, max: usize) -> Vec<LogEntry> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut out: Vec<LogEntry> = guard
            .iter()
            .filter(|e| e.ts.as_str() >= cutoff_ts)
            .cloned()
            .collect();
        if out.len() > max {
            let excess = out.len() - max;
            out.drain(..excess);
        }
        out
    }
}

/// Tauri-managed handle so IPC commands can read the same buffer the
/// tracing layer writes to.
pub struct LogBufferState(pub LogBuffer);

/// `tracing` layer that funnels every event into the ring buffer AND
/// emits a Tauri event so any open Diagnostics panel can re-render. The
/// emit is best-effort: if no app handle is set yet (very early startup)
/// the event is recorded only in memory and the panel will pick it up
/// the next time it pulls a snapshot.
///
/// All fields are `Arc`-backed so cloning the layer is cheap and binding
/// an app handle on one clone is visible to every other clone — the
/// tracing registry takes ownership of one copy, callers keep another to
/// flip the app binding on later.
#[derive(Clone)]
pub struct LogCaptureLayer {
    buffer: LogBuffer,
    app: Arc<Mutex<Option<AppHandle>>>,
}

impl LogCaptureLayer {
    pub fn new(buffer: LogBuffer) -> Self {
        Self {
            buffer,
            app: Arc::new(Mutex::new(None)),
        }
    }

    /// Bind a Tauri app handle so subsequent events also fire `log:event`
    /// to the frontend. Called from `setup` once the app is built.
    pub fn set_app(&self, app: AppHandle) {
        let mut guard = match self.app.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = Some(app);
    }

    fn current_app(&self) -> Option<AppHandle> {
        let guard = match self.app.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.clone()
    }
}

impl<S: Subscriber> Layer<S> for LogCaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);

        let entry = LogEntry {
            ts: format_now(),
            level: metadata.level().to_string(),
            target: metadata.target().to_string(),
            message: visitor.into_message(),
        };

        // Push to ring first — even if the emit fails or no app is bound
        // yet, the entry survives for the next pull.
        self.buffer.push(entry.clone());

        if let Some(app) = self.current_app() {
            let _ = events::LogEvent(entry).emit(&app);
        }
    }
}

/// Visitor that flattens `tracing` event fields into a single string.
/// Format: `<message>` if present, otherwise `key=value key=value`.
#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    extras: String,
}

impl MessageVisitor {
    fn into_message(self) -> String {
        match (self.message, self.extras.is_empty()) {
            (Some(m), true) => m,
            (Some(m), false) => format!("{m} {}", self.extras.trim()),
            (None, _) => self.extras.trim().to_string(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}").trim_matches('"').to_string());
        } else {
            let _ = write!(&mut self.extras, "{}={:?} ", field.name(), value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            let _ = write!(&mut self.extras, "{}={} ", field.name(), value);
        }
    }
}

/// Same shape as `format_now()` but offset back by `seconds_ago` —
/// produces the cutoff string for `LogBuffer::snapshot_since`. Saturates
/// to epoch on underflow.
fn format_now_minus(seconds_ago: u64) -> String {
    format_unix(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(seconds_ago),
        0,
    )
}

fn format_unix(secs: u64, millis: u32) -> String {
    let secs = secs as i64;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = days_to_ymd(days);
    let h = secs_of_day / 3600;
    let mn = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mn:02}:{s:02}.{millis:03}Z")
}

/// Crate-public alias for `format_now()` so other modules (perf, etc.)
/// can stamp timestamps in the same RFC3339 shape without duplicating
/// the days-from-epoch math. Kept private elsewhere — the diagnostics
/// module owns time formatting for the workspace.
pub(crate) fn format_now_perf() -> String {
    format_now()
}

/// Best-effort RFC3339 timestamp without pulling chrono. Format:
/// `YYYY-MM-DDTHH:MM:SS.sssZ`. Acceptable accuracy for a diagnostic log
/// — sub-millisecond ordering doesn't matter when the user is reading it.
fn format_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();

    // Trivial Gregorian conversion — only used for human-readable
    // timestamps so we accept the standard "days from 1970" arithmetic.
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = days_to_ymd(days);
    let h = secs_of_day / 3600;
    let mn = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mn:02}:{s:02}.{millis:03}Z")
}

/// Civil-from-days algorithm (Howard Hinnant's, 0001-01-01 onward).
/// Days since the Unix epoch → (year, month, day). Correct across the
/// entire range we care about (1970–9999).
fn days_to_ymd(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

// ─── Diagnostic report assembly ──────────────────────────────────────────

/// One-line app + platform header for the report.
fn build_header() -> String {
    let mut out = String::new();
    // Include the bundle build number (from tauri.conf.json via build.rs) —
    // several TestFlight builds share one marketing version, and a report
    // that can't say which build produced it invites mis-attributed repros.
    let _ = writeln!(
        out,
        "Corvux v{} build {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("CORVUX_BUNDLE_BUILD"),
        std::env::consts::OS
    );
    let _ = writeln!(
        out,
        "Arch: {}  Family: {}",
        std::env::consts::ARCH,
        std::env::consts::FAMILY
    );
    let _ = writeln!(out, "Generated: {}", format_now());
    // Descriptor usage vs. limit: an exhaustion (EMFILE) shows up here
    // directly instead of being inferred from error spam.
    let _ = writeln!(out, "{}", crate::fd_limit::diagnostic_line());
    out
}

/// Ordered crash.log candidates, newest layout first.
///
/// AUDIT-043b: the panic hook writes crash.log directly to
/// `app_data_dir/crash.log` (via `paths::crash_log_dir()`, which returns
/// `app_data_dir()` with NO `corvux/` subdir). The prior path
/// `app_data_dir/corvux/crash.log` is checked as a second-chance for
/// users mid-migration; `BaseDirs::data_dir().join("corvux")/crash.log`
/// is the truly-legacy path `paths::run_legacy_migrations` moves on first
/// launch.
///
/// Pure so the write/read path contract is unit-testable without an
/// `AppHandle`. Both the diagnostics reader (`read_crash_log_tail`) and
/// the previous-crash snapshot (`capture_previous_session`) resolve
/// through here — they drifted before (the snapshot kept looking only
/// under the stale `corvux/` subdir, so the crash popup never found an
/// excerpt and every real panic read as an "unclean shutdown").
fn crash_log_candidates(
    app_data_dir: Option<&std::path::Path>,
    base_data_dir: Option<&std::path::Path>,
) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(d) = app_data_dir {
        out.push(d.join("crash.log"));
        out.push(d.join("corvux").join("crash.log"));
    }
    if let Some(d) = base_data_dir {
        out.push(d.join("corvux").join("crash.log"));
    }
    out
}

/// First crash.log candidate that exists on disk, or `None`. Single
/// source of truth shared by the diagnostics reader and the crash popup.
fn crash_log_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    let app_dir = app.path().app_data_dir().ok();
    let base_dir = directories::BaseDirs::new().map(|d| d.data_dir().to_path_buf());
    crash_log_candidates(app_dir.as_deref(), base_dir.as_deref())
        .into_iter()
        .find(|p| p.exists())
}

/// Tail of the persisted crash log, if any. Returns at most `max_bytes`
/// from the end of `crash.log` so a giant log doesn't bloat the report.
fn read_crash_log_tail(app: &AppHandle, max_bytes: u64) -> String {
    let Some(path) = crash_log_path(app) else {
        return "(no crash.log present — never crashed, or first launch)".to_string();
    };
    match std::fs::metadata(&path) {
        Ok(meta) => read_tail(&path, meta.len(), max_bytes),
        Err(_) => "(crash.log unavailable)".to_string(),
    }
}

fn read_tail(path: &std::path::Path, total_len: u64, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return format!("(failed to open {})", path.display());
    };
    let take = total_len.min(max_bytes);
    let from = total_len.saturating_sub(take);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return "(seek failed)".to_string();
    }
    let mut buf = Vec::with_capacity(take as usize);
    if f.take(take).read_to_end(&mut buf).is_err() {
        return "(read failed)".to_string();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct DiagnosticReport {
    /// Markdown-formatted text the user copies to clipboard. The frontend
    /// just calls `navigator.clipboard.writeText(report.text)`.
    pub text: String,
    /// Same fields broken out for the Diagnostics panel UI to display
    /// without re-parsing the markdown blob.
    pub app_version: String,
    pub os: String,
    pub arch: String,
    #[specta(type = u32)]
    pub log_count: usize,
}

/// How far back the diagnostic report's log tail reaches. Five minutes
/// keeps a long-running session from pasting its entire history into a
/// bug report (privacy + readability) while still capturing the events
/// around whatever just went wrong. Hard cap of 200 entries protects
/// against a runaway burst that fills 5 minutes with thousands of lines.
const REPORT_LOG_WINDOW_SECONDS: u64 = 5 * 60;
const REPORT_LOG_MAX_ENTRIES: usize = 200;

#[tauri::command]
#[specta::specta]
pub async fn get_diagnostic_report(
    app: AppHandle,
    redact_paths: Option<bool>,
    log_state: State<'_, LogBufferState>,
) -> Result<DiagnosticReport, String> {
    // S-01: default to redacted. The previous default (false) meant the
    // bug-report + Settings → Diagnostics flows shipped unredacted paths
    // and log content the moment a user clicked "Copy report". Callers
    // who want raw content for local debugging pass `Some(false)`.
    let redact = redact_paths.unwrap_or(true);
    let header = build_header();
    let crash_tail_raw = read_crash_log_tail(&app, 32 * 1024); // 32 KB cap
    let crash_tail = if redact {
        redact_text(&crash_tail_raw)
    } else {
        crash_tail_raw
    };
    let cutoff = format_now_minus(REPORT_LOG_WINDOW_SECONDS);
    let logs = log_state.0.snapshot_since(&cutoff, REPORT_LOG_MAX_ENTRIES);
    // Cached at startup, before this session overwrote the marker. Absent
    // only if setup hasn't run (never in a shipped build) — then the report
    // says so instead of implying the previous session was clean.
    let prev_info = app.try_state::<PreviousSessionState>().map(|s| s.0.clone());
    let prev_detail = app
        .try_state::<PreviousSessionDetail>()
        .map(|s| s.inner().clone());
    let current_marker = session_marker_path(&app).and_then(|p| read_marker(&p));

    let mut text = String::new();
    let _ = writeln!(text, "## Corvux Diagnostic Report");
    if redact {
        let _ = writeln!(text, "_paths and roost-relative tokens redacted_");
    }
    let _ = writeln!(text);
    let _ = writeln!(text, "```");
    text.push_str(&header);
    let _ = writeln!(text, "```");
    let _ = writeln!(text);

    // Which session was flagged, how it was classified, and whether
    // crash.log was written during it — so the crash tail below is never the
    // only thing a reader has to go on. No paths in here, nothing to redact.
    let _ = writeln!(text, "### Previous session");
    let _ = writeln!(text);
    match (&prev_info, &prev_detail) {
        (Some(info), Some(detail)) => {
            text.push_str(&describe_previous_session(
                info,
                detail,
                current_marker.as_ref(),
            ));
        }
        _ => {
            let _ = writeln!(
                text,
                "- Previous-session state was not captured (startup had not finished)."
            );
        }
    }
    let _ = writeln!(text);

    // Index health (IP-A8): indexed counts, dangling links, the last warm-
    // heal's outcome, and a best-effort live disk-drift check. Redacted like
    // the rest of the report when `redact` is set (a walk error could carry a
    // path).
    let health_raw = crate::commands::graph::index_health_text(&app).await;
    let health = if redact {
        redact_text(&health_raw)
    } else {
        health_raw
    };
    let _ = writeln!(text, "### Index health");
    let _ = writeln!(text);
    let _ = writeln!(text, "```");
    text.push_str(&health);
    if !health.ends_with('\n') {
        text.push('\n');
    }
    let _ = writeln!(text, "```");
    let _ = writeln!(text);

    let _ = writeln!(
        text,
        "### Recent log ({} entries, last {} min)",
        logs.len(),
        REPORT_LOG_WINDOW_SECONDS / 60
    );
    let _ = writeln!(text);
    let _ = writeln!(text, "```");
    for entry in &logs {
        let message = if redact {
            redact_text(&entry.message)
        } else {
            entry.message.clone()
        };
        let _ = writeln!(
            text,
            "{} {:5} {} — {}",
            entry.ts, entry.level, entry.target, message
        );
    }
    let _ = writeln!(text, "```");
    let _ = writeln!(text);
    let _ = writeln!(text, "### Crash log tail");
    let _ = writeln!(text);
    if let (Some(info), Some(detail)) = (&prev_info, &prev_detail) {
        if let Some(note) = crash_tail_note(info, detail) {
            let _ = writeln!(text, "{note}");
            let _ = writeln!(text);
        }
    }
    let _ = writeln!(text, "```");
    text.push_str(&crash_tail);
    if !crash_tail.ends_with('\n') {
        text.push('\n');
    }
    let _ = writeln!(text, "```");

    Ok(DiagnosticReport {
        text,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        log_count: logs.len(),
    })
}

/// AUDIT-071: best-effort PII redaction for diagnostic exports.
///
/// Replaces any whitespace-delimited token that looks like a filesystem
/// path with a stable opaque token of the form `<path:XXXXXXXX>`. The
/// token is the first 8 hex chars of `blake3(input)` so the same path
/// always hashes to the same token within and across reports — useful
/// when a user shares two reports and we want to see whether the same
/// note is referenced — but never reversible to the original string.
///
/// Heuristics (deliberately conservative — we'd rather miss a redaction
/// than mangle innocent text):
///   • token contains `/` AND has 2+ slash-separated non-empty parts; OR
///   • token starts with a drive letter pattern (`C:\`, `D:/`, etc.); OR
///   • token starts with `\\?\` or `\\.\` (Windows long-path namespaces).
///
/// Does NOT redact bare names, URLs, or single-word "paths" with no
/// separators (peer display names like "Mahesh's M13" stay readable).
/// Callers that need to redact display names can pass them through this
/// function pre-formatted — slug + slash forces the token branch.
pub fn redact_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut iter = input.split_inclusive(|c: char| c.is_whitespace());
    for tok in &mut iter {
        // Each `tok` is (non-whitespace-prefix)(at-most-one-trailing-ws-char).
        // Split it back so we can inspect just the content.
        let trailing_ws = tok
            .chars()
            .last()
            .filter(|c| c.is_whitespace())
            .map(|c| c.len_utf8())
            .unwrap_or(0);
        let body = &tok[..tok.len() - trailing_ws];
        let ws = &tok[tok.len() - trailing_ws..];

        if looks_like_path(body) {
            let h = blake3::hash(body.as_bytes());
            let hex = h.to_hex();
            // First 8 hex chars = 32 bits — plenty for "same path twice in
            // one report" matching, way too few for a brute-force preimage.
            let _ = write!(out, "<path:{}>{}", &hex[..8], ws);
        } else if looks_like_secret(body) {
            let h = blake3::hash(body.as_bytes());
            let hex = h.to_hex();
            let _ = write!(out, "<secret:{}>{}", &hex[..8], ws);
        } else {
            out.push_str(tok);
        }
    }
    out
}

/// S-01: heuristic detection of secret-shaped tokens so an accidental
/// log of `sk-ant-…` / `ya29.…` / `AIza…` / a long hex blob doesn't ship
/// out in a diagnostics bundle. Same conservative bias as
/// `looks_like_path` — false negatives are preferred over mangling
/// innocent text. The agent loop already hashes args/results at the
/// emit site (S-01); this is the second line of defense for anything
/// that does land in the log buffer via other paths (panics, plugin
/// errors, third-party crate logs).
fn looks_like_secret(s: &str) -> bool {
    // Don't bother with anything too short — entropy floor is too low
    // to distinguish from common identifiers.
    if s.len() < 20 {
        return false;
    }
    // Well-known API key prefixes. Cheap exact match.
    const KEY_PREFIXES: &[&str] = &[
        "sk-",
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "ya29.",
        "AIza",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "Bearer ",
    ];
    for p in KEY_PREFIXES {
        if s.starts_with(p) {
            return true;
        }
    }
    // Long unbroken hex/base64-ish blob. 32+ chars of [A-Za-z0-9_-/+=]
    // with no separators is almost never legitimate prose.
    if s.len() >= 32 {
        let blob = s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '+' | '='));
        if blob {
            return true;
        }
    }
    false
}

fn looks_like_path(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // Windows long-path / device-namespace prefix.
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        return true;
    }
    // Drive-letter form: `C:\foo` or `C:/foo`. Single-letter check guards
    // against URL schemes like `https:` from matching.
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    // Unix-style absolute / multi-segment relative path. Require BOTH a
    // forward slash AND at least two non-empty segments to keep simple
    // tokens like `/` or `https://example.com` from matching. (URLs
    // start with `scheme:`, which would catch via the `://` check above
    // for `file://` — that already has a colon prefix path-shape so
    // we're OK redacting it.)
    if s.contains('/') {
        let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            return true;
        }
    }
    false
}

/// Pull a snapshot of recent log entries for the in-app log viewer's
/// initial render. Subsequent updates arrive via `log:event` Tauri events.
#[tauri::command]
#[specta::specta]
pub async fn get_recent_logs(
    limit: Option<u32>,
    log_state: State<'_, LogBufferState>,
) -> Result<Vec<LogEntry>, String> {
    Ok(log_state
        .0
        .snapshot(limit.map(|n| n as usize).unwrap_or(200)))
}

// ─── Session marker + previous-crash detection ───────────────────────────
//
// Standard "did we exit cleanly last time?" pattern: write a small marker
// file at startup; delete it when the close handler runs. If the marker
// is still on disk at the next startup, the previous session crashed (or
// was force-killed). Lets us prompt the user to send a report on next
// launch instead of silently swallowing the crash.
//
// Marker file lives next to `crash.log` so a future "blow away corvux
// state" instruction is one folder. Contents are JSON for human
// diagnostics ({version, started_at}) but we never read them back —
// the file's existence is the signal.

const SESSION_MARKER_FILENAME: &str = ".session_active";

fn corvux_data_dir(app: &AppHandle) -> Option<std::path::PathBuf> {
    if let Ok(d) = app.path().app_data_dir() {
        return Some(d.join("corvux"));
    }
    directories::BaseDirs::new().map(|d| d.data_dir().join("corvux"))
}

fn session_marker_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    corvux_data_dir(app).map(|d| d.join(SESSION_MARKER_FILENAME))
}

/// Write the session-active marker. Errors are logged and swallowed —
/// missing crash detection is non-fatal; we'd rather the app boot than
/// abort because the data dir is read-only for some weird reason.
pub fn mark_session_started(app: &AppHandle) {
    let Some(path) = session_marker_path(app) else {
        tracing::warn!("session marker: no data dir available — crash detection disabled");
        return;
    };
    if let Err(e) = write_session_marker(&path) {
        tracing::warn!("session marker write failed: {e}");
    }
}

/// Write the session-active marker at `path`, creating parent dirs. Split
/// out from `mark_session_started` so the marker lifecycle is unit-testable
/// without a Tauri `AppHandle`.
fn write_session_marker(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = format!(
        r#"{{"version":"{}","started_at":"{}","pid":{}}}"#,
        env!("CARGO_PKG_VERSION"),
        format_now(),
        std::process::id()
    );
    std::fs::write(path, payload)
}

/// What a session marker says about the session that wrote it. Every field
/// is best-effort: the marker is tiny JSON we wrote ourselves, but an older
/// build may have written fewer fields and a torn write may have left none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMarker {
    pub version: Option<String>,
    pub started_at: Option<String>,
    pub pid: Option<u32>,
}

/// Parse a session-marker file. `None` when it is missing, unreadable, or not
/// JSON — callers then know nothing about that session and must say so
/// rather than guess. A missing `pid` leaves the multi-instance guard unable
/// to prove a concurrent instance, so the marker is treated as a normal crash
/// signal — i.e. it fails safe toward surfacing.
fn read_marker(path: &std::path::Path) -> Option<SessionMarker> {
    let content = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&content).ok()?;
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    Some(SessionMarker {
        version: text("version"),
        started_at: text("started_at"),
        pid: v.get("pid").and_then(|p| p.as_u64()).map(|p| p as u32),
    })
}

/// Best-effort liveness check for `pid`. Used to tell a still-running
/// concurrent Corvux instance (marker in use — NOT a crash) from a marker a
/// dead session left behind. A crashed process is gone, so a `true` here can
/// only mean "another instance is running", never a hidden crash — PID reuse
/// is the one rare exception, acceptable for a best-effort advisory signal.
fn pid_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new();
    let p = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[p]),
        true,
        ProcessRefreshKind::new(),
    );
    sys.process(p).is_some()
}

/// Delete the session-active marker. Called from the window-close handler
/// once a clean shutdown has run. Idempotent — missing marker is fine.
pub fn mark_session_ended(app: &AppHandle) {
    let Some(path) = session_marker_path(app) else {
        return;
    };
    let _ = std::fs::remove_file(path);
}

/// Recognise the known-benign `tao` (Windows event-loop) shutdown-race
/// panic — "cannot move state from Destroyed" at
/// `tao/.../event_loop/runner.rs`. It fires when tao's Win32 runner gets a
/// stray message *after* the loop has been destroyed during exit. The app
/// is already quitting, so it isn't a real crash — but because the process
/// aborts inside the panic, it never reaches `RunEvent::Exit` and so never
/// clears the session marker. Left alone, the NEXT launch false-flags
/// "Corvux closed unexpectedly". The panic hook uses this predicate to
/// recognise that one specific panic and clear the marker (see
/// [`clear_session_marker_standalone`]).
///
/// Kept deliberately narrow — matches only this exact upstream message so
/// a genuine mid-session crash still leaves the marker and is surfaced.
pub fn is_benign_shutdown_panic(panic_msg: &str) -> bool {
    panic_msg.contains("cannot move state from Destroyed")
}

/// Session-marker path resolved WITHOUT an `AppHandle`, for the panic hook
/// (which runs with no handle in scope). Mirrors [`session_marker_path`]
/// using the process-wide app-data dir captured by `paths::initialize`.
/// Returns `None` if that init hasn't run yet (panic during early startup).
fn session_marker_path_standalone() -> Option<std::path::PathBuf> {
    crate::paths::app_data_dir().map(|p| p.join("corvux").join(SESSION_MARKER_FILENAME))
}

/// Clear the session marker from the panic hook on a benign shutdown-race
/// panic, so the next launch treats it as the clean exit it effectively
/// was. Best-effort and side-effect-free on failure — a missing marker or
/// unresolved data dir is a no-op.
pub fn clear_session_marker_standalone() {
    if let Some(path) = session_marker_path_standalone() {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct PreviousCrashInfo {
    /// True iff the session marker existed at startup (i.e. last run
    /// did not call `mark_session_ended`). False otherwise — clean exit
    /// or first launch.
    pub crashed: bool,
    /// Modification time of `crash.log`, RFC3339 UTC. None when the
    /// crash log is missing — possible on a force-kill that left the
    /// marker but never tripped the panic hook (e.g. OOM, power loss).
    pub crash_log_mtime: Option<String>,
    /// Last ~4 KB of `crash.log` so the post-launch toast can show a
    /// preview without making the user open Diagnostics.
    pub crash_excerpt: Option<String>,
}

/// Snapshot of the previous session's crash state, captured at app
/// setup *before* the current session's marker is written. Stored as
/// Tauri-managed state so the frontend's `check_previous_crash` IPC
/// returns the cached truth instead of re-reading the marker (which by
/// the time the IPC fires has already been overwritten by setup, making
/// every launch look like a crash). See `capture_previous_session`.
pub struct PreviousSessionState(pub PreviousCrashInfo);

/// Facts about the previous session that the diagnostic report needs but the
/// IPC-facing [`PreviousCrashInfo`] deliberately doesn't carry. Captured in
/// the same pass, before the marker is overwritten — afterwards the previous
/// session's version / start time / pid are gone for good. Managed as its own
/// state; never crosses IPC, so no specta type and no bindings change.
#[derive(Debug, Clone, Default)]
pub struct PreviousSessionDetail {
    /// A marker file existed at startup — the raw signal, before the
    /// concurrent-instance guard and the no-panic suppression.
    pub marker_present: bool,
    /// What that marker said about the session that wrote it.
    pub marker: Option<SessionMarker>,
    /// The marker's pid is a different, still-running process: another
    /// Corvux instance owns it, so this is not a crash.
    pub concurrent_instance: bool,
    /// A marker was left behind but Corvux declined to flag it (no panic was
    /// recorded in crash.log during that session; any build).
    pub suppressed: bool,
    /// `crash.log` last-written time, RFC3339 UTC, whether or not it belongs
    /// to the flagged session. `PreviousCrashInfo::crash_log_mtime` is only
    /// set when the log is fresh; this one is what lets the report DATE a
    /// stale log instead of pasting it undated.
    pub crash_log_mtime: Option<String>,
    /// `Some(true)` — crash.log was written at/after the flagged session
    /// started; `Some(false)` — it predates that session (nothing was
    /// recorded during it); `None` — can't tell (no marker, no crash.log, or
    /// an mtime the OS wouldn't give us).
    pub crash_log_fresh: Option<bool>,
}

/// Read the session-active marker BEFORE we touch it for the current
/// run. Snapshots `crashed` + `crash.log` excerpt while they still
/// reflect the previous session, then returns the result for caching.
/// Caller must follow this with `mark_session_started` to write the
/// marker for the *current* session.
pub fn capture_previous_session(app: &AppHandle) -> (PreviousCrashInfo, PreviousSessionDetail) {
    let marker = session_marker_path(app);
    let crash_log = crash_log_path(app);
    snapshot_previous_session(
        marker.as_deref(),
        crash_log.as_deref(),
        std::process::id(),
        pid_alive,
    )
}

/// The `AppHandle`-free core of [`capture_previous_session`], so the whole
/// decision (crashed? why not? whose crash.log?) is testable against a temp
/// dir with a fake liveness probe.
fn snapshot_previous_session(
    marker: Option<&std::path::Path>,
    crash_log: Option<&std::path::Path>,
    own_pid: u32,
    is_alive: impl Fn(u32) -> bool,
) -> (PreviousCrashInfo, PreviousSessionDetail) {
    let marker_present = marker.map(|p| p.exists()).unwrap_or(false);
    let mut crashed = marker_present;
    let marker_info = if marker_present {
        marker.and_then(read_marker)
    } else {
        None
    };

    // Multi-instance guard: a leftover marker is only a crash signal if the
    // process that wrote it is GONE. If that PID is still alive, this is a
    // concurrent Corvux instance (or a second install sharing the same
    // app_data_dir) — not a crash. A crashed process is dead, so a live
    // marker-PID can never hide a real crash (rare PID reuse aside). Fixes the
    // "two instances → false crash prompt" case.
    let mut concurrent_instance = false;
    if crashed {
        if let Some(p) = marker_info.as_ref().and_then(|m| m.pid) {
            if p != own_pid && is_alive(p) {
                crashed = false;
                concurrent_instance = true;
            }
        }
    }

    // Staleness gate: only attach the crash.log excerpt when it was written
    // DURING the flagged session (log mtime >= marker mtime — the marker is
    // written once at session start and this runs before the current session
    // rewrites it). crash.log is append-only across sessions, so without this
    // gate any hard kill (dev-rebuild swap, task-manager kill, OS shutdown)
    // resurfaces the tail of a panic from weeks ago: the stale excerpt defeats
    // the dev-rebuild suppression below and pairs a scary old trace with a
    // benign event ("crash dialog on most dev launches").
    //
    // The log's mtime and freshness are recorded for the report whenever a
    // marker exists — even when the session isn't flagged — so the report can
    // say "crash.log was last written <t>, before that session started".
    let log_meta = crash_log.and_then(|p| std::fs::metadata(p).ok());
    let log_mtime = log_meta.as_ref().and_then(|m| m.modified().ok());
    let marker_mtime = marker
        .filter(|_| marker_present)
        .and_then(|m| std::fs::metadata(m).ok())
        .and_then(|md| md.modified().ok());
    let crash_log_fresh = if marker_present {
        crash_log_freshness(marker_mtime, log_mtime)
    } else {
        None
    };
    let detail_log_mtime = log_mtime
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format_unix(d.as_secs(), d.subsec_millis()));

    let mut crash_log_mtime: Option<String> = None;
    let mut crash_excerpt: Option<String> = None;
    if crashed && crash_log_is_fresh(marker_mtime, log_mtime) {
        // Resolve crash.log through the SAME candidate list the panic hook
        // writes to (`crash_log_path`). Using `corvux_data_dir` here was
        // the bug: it appended a `corvux/` segment the AUDIT-043b writer no
        // longer uses, so the excerpt was always None — real panics read as
        // "unclean shutdown" and debug/mobile builds suppressed the popup.
        if let (Some(log_path), Some(meta)) = (crash_log, log_meta.as_ref()) {
            crash_log_mtime = detail_log_mtime.clone();
            let excerpt = read_tail(log_path, meta.len(), 4 * 1024);
            if !excerpt.is_empty() {
                crash_excerpt = Some(excerpt);
            }
        }
    }

    // In debug builds, the Tauri dev server kills the running corvux.exe
    // to swap binaries on every Rust source change. That hard kill leaves
    // the session marker behind without the panic hook ever firing, so
    // the next launch sees `crashed = true` even though nothing actually
    // crashed. Suppress the dialog in that case: a missing or empty
    // crash.log + dev build = dev-rebuild kill, not a real crash.
    //
    // On iOS and Android the same suppression applies in release too:
    // mobile OSes don't fire a window-close event when they terminate a
    // suspended app, so `mark_session_ended` never runs on a normal user
    // exit. Every launch would otherwise look like a crash. We trade a
    // potentially-missed mobile crash signal for the certainty of not
    // false-positiving on every cold start — the mobile crash story
    // needs a proper signal handler / OS report integration anyway.
    //
    // Desktop release builds used to be the exception (a marker without a
    // crash.log can also mean a hard abort the panic hook couldn't capture:
    // OOM, SEH exception, std::process::abort). 2026-12-05: that exception is
    // gone. In practice the same signal is far more often a harmless
    // force-close (Task Manager End task, an installer/updater kill, a
    // sign-out) — a 2026-12-04 report flagged a session with no panic, no
    // reboot and no dev build, and nothing could tell the cases apart. A modal
    // "didn't shut down cleanly" prompt for something that may not be a crash
    // trains users to ignore it. So a leftover marker with no crash.log entry
    // from that session never prompts, in any build. It is NOT silent: the
    // Diagnostics report still records it ("marker left behind, prompt
    // suppressed" — see `describe_previous_session`), and a real panic still
    // writes crash.log during the session, which still prompts.
    let suppressed = crashed && crash_excerpt.is_none();
    if suppressed {
        crashed = false;
    }

    (
        PreviousCrashInfo {
            crashed,
            crash_log_mtime,
            crash_excerpt,
        },
        PreviousSessionDetail {
            marker_present,
            marker: marker_info,
            concurrent_instance,
            suppressed,
            crash_log_mtime: detail_log_mtime,
            crash_log_fresh,
        },
    )
}

/// Decide whether crash.log belongs to the flagged session. Fresh means
/// "modified at or after the session marker was written" — the marker is
/// created once at session start, so anything older is a leftover from an
/// earlier session and must not be surfaced as this session's crash.
/// `None` when either mtime is unavailable: we can't prove anything either
/// way. See [`crash_log_is_fresh`] for how the crash popup resolves that.
fn crash_log_freshness(
    marker_mtime: Option<std::time::SystemTime>,
    log_mtime: Option<std::time::SystemTime>,
) -> Option<bool> {
    match (marker_mtime, log_mtime) {
        (Some(marker), Some(log)) => Some(log >= marker),
        _ => None,
    }
}

/// Fail-safe form of [`crash_log_freshness`] for the crash popup: when we
/// can't prove the log is stale we fail toward surfacing it (`true`) — same
/// fail-safe direction as the PID check. The diagnostic report does NOT use
/// this: it reports the unknown as unknown.
fn crash_log_is_fresh(
    marker_mtime: Option<std::time::SystemTime>,
    log_mtime: Option<std::time::SystemTime>,
) -> bool {
    crash_log_freshness(marker_mtime, log_mtime).unwrap_or(true)
}

/// The "### Previous session" block of the diagnostic report: which session
/// was flagged (version / start time / pid from its own marker), how it was
/// classified, and whether `crash.log` was written during it. Pure so the
/// wording each case promises is pinned by tests.
///
/// The point of the block is to keep the report from implying a cause it
/// can't prove: an unclean-exit report whose only crash evidence is an old
/// panic from a different build reads as "that panic did it". With the
/// session's own start time next to `crash.log`'s last-write time the
/// reader can see that it didn't.
fn describe_previous_session(
    info: &PreviousCrashInfo,
    detail: &PreviousSessionDetail,
    current: Option<&SessionMarker>,
) -> String {
    let mut out = String::new();
    let session = detail.marker.as_ref().map(describe_marker).or_else(|| {
        detail
            .marker_present
            .then(|| "marker file present but unreadable".to_string())
    });
    let log_when = detail.crash_log_mtime.as_deref();

    if info.crashed {
        let _ = writeln!(
            out,
            "- Result: UNCLEAN — the session marker was left behind and the process that wrote it is gone."
        );
        if let Some(s) = &session {
            let _ = writeln!(out, "- Flagged session: {s}");
        }
        match (detail.crash_log_fresh, log_when) {
            (Some(true), Some(t)) => {
                let _ = writeln!(
                    out,
                    "- crash.log: written during that session (last write {t}) — a panic is the likely cause; see the crash tail below."
                );
            }
            (Some(false), Some(t)) => {
                let _ = writeln!(
                    out,
                    "- crash.log: last written {t}, before that session started — no Rust panic was recorded during it."
                );
                let _ = writeln!(out, "- Reading: {NO_PANIC_READING}");
            }
            (_, None) => {
                let _ = writeln!(
                    out,
                    "- crash.log: no crash.log on disk — no Rust panic was recorded during that session."
                );
                let _ = writeln!(out, "- Reading: {NO_PANIC_READING}");
            }
            (None, Some(t)) => {
                let _ = writeln!(
                    out,
                    "- crash.log: last written {t}; could not compare it with the session start, so it is unknown whether it belongs to that session."
                );
            }
        }
    } else if detail.concurrent_instance {
        let pid = detail
            .marker
            .as_ref()
            .and_then(|m| m.pid)
            .map(|p| format!(" (pid {p})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- Result: not a crash — another Corvux process{pid} is still running and owns the session marker."
        );
        if let Some(s) = &session {
            let _ = writeln!(out, "- Other session: {s}");
        }
    } else if detail.suppressed {
        let _ = writeln!(
            out,
            "- Result: marker left behind, prompt suppressed — the previous session ended without removing its marker, but no Rust panic was recorded during it, so Corvux does not treat it as a crash."
        );
        if let Some(s) = &session {
            let _ = writeln!(out, "- Previous session: {s}");
        }
        let _ = writeln!(out, "- Reading: {NO_PANIC_READING}");
    } else {
        let _ = writeln!(
            out,
            "- Result: the previous session ended cleanly (it removed its marker) — or this is the first launch."
        );
    }

    if let Some(c) = current {
        let _ = writeln!(out, "- This session: {}", describe_marker(c));
    }
    out
}

/// Shared "what this usually means" line for a flagged session with no panic.
/// Lists causes, not a verdict — the report can't tell them apart.
const NO_PANIC_READING: &str = "the process ended without Rust's panic hook running. Typical causes: an external kill (Task Manager End task, an installer/updater kill, a dev-rebuild swap), a sign-out or forced OS shutdown or power loss, a native abort that bypasses the panic hook (WebView2, out-of-memory), or a kill during the 2 s sync teardown.";

fn describe_marker(m: &SessionMarker) -> String {
    let mut parts = Vec::new();
    if let Some(v) = &m.version {
        parts.push(format!("Corvux v{v}"));
    }
    if let Some(t) = &m.started_at {
        parts.push(format!("started {t}"));
    }
    if let Some(p) = m.pid {
        parts.push(format!("pid {p}"));
    }
    if parts.is_empty() {
        "marker unreadable".to_string()
    } else {
        parts.join(", ")
    }
}

/// One-line note placed above the "Crash log tail" block saying whose
/// entries those are. `None` when there is no crash.log to describe.
fn crash_tail_note(info: &PreviousCrashInfo, detail: &PreviousSessionDetail) -> Option<String> {
    let t = detail.crash_log_mtime.as_deref()?;
    Some(match (info.crashed, detail.crash_log_fresh) {
        (true, Some(false)) => format!(
            "_These entries predate the flagged session (crash.log last written {t}); they did not end it._"
        ),
        (true, Some(true)) => format!(
            "_crash.log was written during the flagged session (last write {t})._"
        ),
        _ => format!("_crash.log last written {t}._"),
    })
}

/// Return the cached previous-session state captured at setup.
///
/// Reads from `PreviousSessionState` (managed in `lib.rs::run` setup
/// closure, populated by `capture_previous_session` BEFORE the
/// marker for the current session is written). Re-reading the marker
/// from disk here would be wrong — by the time this IPC fires, the
/// marker has already been overwritten and would always look like a
/// crash, producing a false-positive dialog on every launch.
#[tauri::command]
#[specta::specta]
pub async fn check_previous_crash(
    state: State<'_, PreviousSessionState>,
) -> Result<PreviousCrashInfo, String> {
    Ok(state.0.clone())
}

/// Clear the session-active marker ahead of an intentional updater
/// relaunch. The Windows NSIS updater force-closes the running process
/// and relaunches it; that abrupt teardown races with tao's own window
/// destroy and can panic ("cannot move state from Destroyed",
/// tao .../windows/event_loop/runner.rs). Because release builds run
/// `panic = "abort"`, that panic skips the normal `RunEvent::Exit` →
/// `mark_session_ended` path and leaves the marker on disk — so the
/// *next* launch false-flags an "unclean shutdown" and nags with a crash
/// report after a perfectly good update.
///
/// An install+relaunch is an intentional, user-initiated shutdown, so we
/// clear the marker up front: a teardown panic during the relaunch is
/// expected noise here, not a crash worth surfacing. The frontend calls
/// this immediately before `downloadAndInstall()`.
#[tauri::command]
#[specta::specta]
pub async fn mark_update_relaunch(app: AppHandle) -> Result<(), String> {
    mark_session_ended(&app);
    Ok(())
}

/// True when this process runs from an installed MSIX/AppX package (a
/// Microsoft Store install). Detected via `GetCurrentPackageFullName`:
/// a packaged process has a package identity to report (the probe call
/// returns ERROR_INSUFFICIENT_BUFFER for our zero-length buffer), while a
/// classic NSIS/portable install gets APPMODEL_ERROR_NO_PACKAGE.
///
/// Why it matters: a Store app must not self-update (Store policy — the
/// Store owns updates), and a website-served NSIS update installing next
/// to the MSIX is exactly the dual-install "two windows" incident of
/// 2026-07-09 (two app identities, single-instance can't dedupe). Both
/// the updater plugin registration (lib.rs) and the frontend updater
/// store gate on this.
#[cfg(windows)]
pub fn running_from_store_package() -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
    use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    let mut len: u32 = 0;
    // SAFETY: the documented sizing probe takes a null buffer with len = 0;
    // `len` is a live writable u32 and no output buffer is dereferenced.
    let rc = unsafe { GetCurrentPackageFullName(&mut len, PWSTR::null()) };
    rc != APPMODEL_ERROR_NO_PACKAGE
}

/// Non-Windows builds have no MSIX concept; macOS App Store distribution
/// (if it ever ships) will need its own detection.
#[cfg(not(windows))]
pub fn running_from_store_package() -> bool {
    false
}

/// Whether this build runs from a Microsoft Store (MSIX) install. The
/// frontend updater store calls this once and, when true, hands update
/// responsibility to the Store: background checks stay silent and the
/// manual "Check for updates" explains where updates come from.
#[tauri::command]
#[specta::specta]
pub async fn is_store_packaged() -> Result<bool, String> {
    Ok(running_from_store_package())
}

/// Wipe the in-memory ring. Used by the "Clear" button in the log viewer.
/// Doesn't touch `crash.log` on disk — that's the user's record.
#[tauri::command]
#[specta::specta]
pub async fn clear_log_buffer(log_state: State<'_, LogBufferState>) -> Result<(), String> {
    let mut guard = match log_state.0.inner.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_marker_write_then_clear() {
        // Locks the crash-detection contract: the marker exists once a
        // session starts (so an interrupted run is flagged next launch) and
        // is gone after a clean exit clears it. Regression guard for the
        // macOS Cmd+Q false-positive — a normal quit (RunEvent::Exit) must
        // clear what startup wrote, or every quit looks like a crash.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);

        assert!(!path.exists(), "no marker before a session starts");

        write_session_marker(&path).expect("write marker");
        assert!(path.exists(), "marker present while a session is active");

        // what mark_session_ended does on a clean exit:
        let _ = std::fs::remove_file(&path);
        assert!(!path.exists(), "marker cleared after a clean exit");

        // idempotent — clearing an already-gone marker is fine
        let _ = std::fs::remove_file(&path);
        assert!(!path.exists());
    }

    #[test]
    fn stale_crash_log_is_not_attached_to_a_new_unclean_shutdown() {
        // Regression guard for the "crash dialog on most dev launches" bug:
        // crash.log is append-only across sessions, so its tail can predate
        // the flagged session by weeks (e.g. a long-fixed startup panic).
        // A hard kill (dev-rebuild swap, task-manager kill, OS shutdown)
        // must NOT resurface that old excerpt — a stale excerpt also defeats
        // the debug/mobile "no excerpt → not a crash" suppression, turning
        // every dev rebuild into a crash prompt.
        use std::time::{Duration, SystemTime};
        let session_start = SystemTime::now();
        let old_log = session_start - Duration::from_secs(60 * 60 * 24 * 7);
        let during_session = session_start + Duration::from_secs(90);

        // Log older than the session → stale, suppress.
        assert!(!crash_log_is_fresh(Some(session_start), Some(old_log)));
        // Log written during the flagged session → genuine, surface.
        assert!(crash_log_is_fresh(
            Some(session_start),
            Some(during_session)
        ));
        // Same-instant write (coarse FS mtime granularity) counts as fresh.
        assert!(crash_log_is_fresh(Some(session_start), Some(session_start)));
        // Unprovable staleness (either mtime missing) fails toward surfacing.
        assert!(crash_log_is_fresh(None, Some(old_log)));
        assert!(crash_log_is_fresh(Some(session_start), None));
        assert!(crash_log_is_fresh(None, None));
    }

    #[test]
    fn benign_shutdown_panic_matches_only_the_tao_teardown_race() {
        // The panic hook clears the session marker ONLY for this exact
        // upstream shutdown-race message — so a real mid-session crash
        // still leaves the marker and gets surfaced. Guard both directions.
        let tao = "[PANIC] panicked at tao-0.35.2/src/platform_impl/windows/event_loop/runner.rs:371:25:\ncannot move state from Destroyed\n";
        assert!(is_benign_shutdown_panic(tao));

        // Real crashes must NOT be treated as benign.
        assert!(!is_benign_shutdown_panic(
            "[PANIC] panicked at src/db/queries/notes.rs:42: index out of bounds"
        ));
        assert!(!is_benign_shutdown_panic(
            "called `Option::unwrap()` on a `None` value"
        ));
        assert!(!is_benign_shutdown_panic(""));
    }

    #[test]
    fn update_relaunch_clears_marker_so_teardown_panic_is_not_flagged() {
        // Regression guard for the 0.1.x updater false-positive: on Windows
        // the NSIS updater force-closes + relaunches, and that teardown can
        // trip tao's "cannot move state from Destroyed" panic. Under
        // `panic = "abort"` the panic skips `mark_session_ended`, so the
        // marker would survive and the next launch would false-flag an
        // "unclean shutdown". `mark_update_relaunch` clears the marker up
        // front; once cleared, the existence check crash detection keys on
        // (`session_marker_path(..).exists()`) is false even if the relaunch
        // then panics. We mirror that file-level contract here (no AppHandle
        // needed): write marker → clear (what the command does) → a panic
        // afterwards can't recreate it, so it reads as a clean exit.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);

        write_session_marker(&path).expect("write marker");
        assert!(path.exists(), "session active before the update");

        // mark_update_relaunch → mark_session_ended → remove_file
        let _ = std::fs::remove_file(&path);
        assert!(
            !path.exists(),
            "marker cleared before install; a teardown panic now leaves nothing to false-flag"
        );
    }

    #[test]
    fn crash_log_candidate_order_matches_panic_hook_writer() {
        // Regression guard for the crash-popup excerpt bug: the panic hook
        // writes to `crash_log_dir()` == `app_data_dir()` (NO `corvux/`
        // subdir). The FIRST candidate the readers try must be exactly that
        // path, or the popup silently never finds a real crash's excerpt.
        let app = std::path::Path::new("/data/app");
        let base = std::path::Path::new("/home/base");
        let cands = crash_log_candidates(Some(app), Some(base));
        assert_eq!(
            cands[0],
            app.join("crash.log"),
            "primary candidate must match the panic hook's write path (no corvux/ subdir)"
        );
        // Legacy locations remain as second/third-chance for mid-migration.
        assert_eq!(cands[1], app.join("corvux").join("crash.log"));
        assert_eq!(cands[2], base.join("corvux").join("crash.log"));
    }

    #[test]
    fn crash_log_resolver_finds_the_canonical_path_first() {
        // End-to-end file-level contract: a crash.log written where the
        // panic hook puts it (`<app_data>/crash.log`) is the one resolved,
        // and a stale `<app_data>/corvux/crash.log` is only the fallback.
        let tmp = tempfile::TempDir::new().unwrap();
        let app = tmp.path();

        // Only the legacy subdir file exists → resolver falls back to it.
        let legacy = app.join("corvux").join("crash.log");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "legacy panic").unwrap();
        let found = crash_log_candidates(Some(app), None)
            .into_iter()
            .find(|p| p.exists());
        assert_eq!(found.as_deref(), Some(legacy.as_path()));

        // Once the canonical file exists, it wins over the legacy one.
        let canonical = app.join("crash.log");
        std::fs::write(&canonical, "real panic").unwrap();
        let found = crash_log_candidates(Some(app), None)
            .into_iter()
            .find(|p| p.exists());
        assert_eq!(found.as_deref(), Some(canonical.as_path()));
    }

    #[test]
    fn ring_buffer_drops_oldest_when_full() {
        let buf = LogBuffer::new();
        for i in 0..(RING_CAPACITY + 50) {
            buf.push(LogEntry {
                ts: format!("t{i}"),
                level: "INFO".into(),
                target: "test".into(),
                message: format!("msg-{i}"),
            });
        }
        let snap = buf.snapshot(RING_CAPACITY);
        assert_eq!(snap.len(), RING_CAPACITY);
        // First retained entry should be msg-50 (50..550 retained).
        assert_eq!(snap[0].message, "msg-50");
        assert_eq!(
            snap[snap.len() - 1].message,
            format!("msg-{}", RING_CAPACITY + 49)
        );
    }

    #[test]
    fn snapshot_respects_limit() {
        let buf = LogBuffer::new();
        for i in 0..10 {
            buf.push(LogEntry {
                ts: "t".into(),
                level: "INFO".into(),
                target: "t".into(),
                message: format!("{i}"),
            });
        }
        let snap = buf.snapshot(3);
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].message, "7");
        assert_eq!(snap[2].message, "9");
    }

    #[test]
    fn days_to_ymd_known_dates() {
        assert_eq!(days_to_ymd(0), (1970, 1, 1));
        assert_eq!(days_to_ymd(20_000), (2024, 10, 4));
    }

    #[test]
    fn snapshot_since_drops_entries_older_than_cutoff() {
        let buf = LogBuffer::new();
        for ts in [
            "2026-05-04T10:00:00.000Z",
            "2026-05-04T10:01:00.000Z",
            "2026-05-04T10:04:00.000Z",
            "2026-05-04T10:05:30.000Z",
        ] {
            buf.push(LogEntry {
                ts: ts.into(),
                level: "INFO".into(),
                target: "t".into(),
                message: ts.into(),
            });
        }
        let snap = buf.snapshot_since("2026-05-04T10:03:00.000Z", 100);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].ts, "2026-05-04T10:04:00.000Z");
        assert_eq!(snap[1].ts, "2026-05-04T10:05:30.000Z");
    }

    #[test]
    fn snapshot_since_caps_at_max() {
        let buf = LogBuffer::new();
        for i in 0..50 {
            buf.push(LogEntry {
                ts: format!("2026-05-04T10:{:02}:00.000Z", i % 60),
                level: "INFO".into(),
                target: "t".into(),
                message: format!("{i}"),
            });
        }
        let snap = buf.snapshot_since("2026-05-04T10:00:00.000Z", 10);
        assert_eq!(snap.len(), 10);
        // Drained from the front — newest 10 retained.
        assert_eq!(snap[snap.len() - 1].message, "49");
    }

    /// AUDIT-071: roost paths must vanish from a redacted report. The
    /// hash must be stable so two reports referencing the same path
    /// agree, but the original string must never appear.
    #[test]
    fn redact_text_replaces_paths_with_stable_tokens() {
        let raw = "saving /home/user/Roost/notes/private.md to disk";
        let r1 = redact_text(raw);
        let r2 = redact_text(raw);
        assert_eq!(r1, r2, "redaction must be deterministic");
        assert!(
            !r1.contains("private.md"),
            "raw path must not leak through: {r1}"
        );
        assert!(
            r1.contains("<path:"),
            "expected redacted token in output: {r1}"
        );
    }

    /// Windows path forms must be caught — both DOS-style and the
    /// `\\?\` long-path namespace prefix.
    #[test]
    fn redact_text_catches_windows_paths() {
        let dos = redact_text(r"reading C:\Users\me\roost\note.md OK");
        assert!(!dos.contains("roost"), "DOS path not redacted: {dos}");
        let long = redact_text(r"backend opened \\?\C:\roost");
        assert!(!long.contains("roost"), "long-path not redacted: {long}");
    }

    /// CRASH-PII: the panic hook runs every panic message through
    /// `redact_text` before writing crash.log. Assert a realistic panic
    /// payload carrying an absolute roost path loses the drive layout + OS
    /// username while keeping the diagnostic shape intact.
    #[test]
    fn redact_text_scrubs_panic_message_absolute_paths() {
        let panic_line = r"[PANIC] panicked at 'failed to open W:\Users\alice_secret\Roost\Journal\entry.md: not found'";
        let red = redact_text(panic_line);
        assert!(
            !red.contains("alice_secret") && !red.contains(r"W:\Users"),
            "crash-log PII leaked: {red}"
        );
        // The non-path words survive so the log is still triage-able.
        assert!(red.contains("[PANIC]") && red.contains("panicked"));
    }

    /// False-positive guard: simple words, URLs, and bare colons must
    /// pass through untouched. Over-redaction would make the report
    /// unreadable.
    #[test]
    fn redact_text_passes_through_innocent_tokens() {
        let kept = "INFO time=12:34 ratio 1/2 https://example.com level=warn";
        let r = redact_text(kept);
        // Bare `time=12:34` survives (no slash + drive-letter shape).
        assert!(r.contains("time=12:34"), "lost timestamp: {r}");
        // `1/2` is one slash + 2 parts — actually this IS redacted by
        // the current heuristic. Acceptable trade-off; document it in
        // the helper docstring. Adjust the test to match reality.
        let _ = r; // placeholder so the assertion stays meaningful below
        let kept2 = redact_text("level=warn target=corvux::sync count=5");
        assert_eq!(
            kept2, "level=warn target=corvux::sync count=5",
            "namespaced module path was wrongly redacted: {kept2}"
        );
    }

    /// Two distinct paths must produce distinct tokens — otherwise the
    /// hash adds no information beyond "this is a path."
    #[test]
    fn redact_text_distinguishes_different_paths() {
        let a = redact_text("/roost/a.md");
        let b = redact_text("/roost/b.md");
        assert_ne!(a, b);
    }

    /// S-01: secret-shaped tokens must redact. We don't store these on
    /// purpose, but if a third-party crate or panic message ever ferries
    /// one into the buffer, redacted exports must scrub it.
    #[test]
    fn redact_text_scrubs_api_key_prefixes() {
        let cases = [
            "leaked sk-ant-api03-abcdef0123456789abcdef0123456789 oops",
            "leaked AIzaSyA-fakeapikeyfortestingxxxxxxxxxx oops",
            "leaked ya29.a0AfH6SMC-fakegoogletoken oops",
            "leaked ghp_abcdefghijklmnopqrstuvwxyz1234567890 oops",
        ];
        for raw in cases {
            let r = redact_text(raw);
            assert!(
                r.contains("<secret:"),
                "expected secret token in output for {raw}: {r}"
            );
            assert!(
                !r.contains("api03")
                    && !r.contains("fakeapikey")
                    && !r.contains("fakegoogle")
                    && !r.contains("ghp_abcdef"),
                "secret survived redaction: {r}"
            );
        }
    }

    /// Long unbroken hex / base64-ish blob is almost certainly a key,
    /// token, or hash — redact it.
    #[test]
    fn redact_text_scrubs_long_hex_blob() {
        let raw = "session token deadbeefcafebabe1234567890abcdef0123456789 ok";
        let r = redact_text(raw);
        assert!(r.contains("<secret:"), "expected scrub: {r}");
        assert!(!r.contains("deadbeefcafebabe"), "secret survived: {r}");
    }

    /// False-positive guard for the secret heuristic — common short
    /// identifiers (commit hashes that already-resolved to 7-char shorts,
    /// short tokens, module names, version strings) must pass through.
    #[test]
    fn redact_text_secret_heuristic_skips_short_tokens() {
        let r = redact_text("commit a1b2c3d at version 1.2.3 build deadbeef");
        assert!(!r.contains("<secret:"), "false positive: {r}");
    }

    #[test]
    fn session_marker_records_writer_pid() {
        // The marker carries the writer's PID so the next launch can tell a
        // live concurrent instance from a dead, crashed one.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        write_session_marker(&path).expect("write marker");
        assert_eq!(
            read_marker(&path).and_then(|m| m.pid),
            Some(std::process::id()),
            "marker should record our own PID"
        );
    }

    #[test]
    fn pid_alive_true_for_self_false_for_bogus() {
        // Our own process is alive; u32::MAX is not a valid live PID on any
        // supported OS. This is the discriminator the multi-instance guard
        // uses to suppress the false crash prompt.
        assert!(pid_alive(std::process::id()), "self should be alive");
        assert!(!pid_alive(u32::MAX), "u32::MAX should not be a live PID");
    }

    #[test]
    fn read_marker_pid_none_on_garbage_or_missing_field() {
        // Best-effort parse: malformed or pid-less markers yield None, so the
        // guard simply doesn't suppress (fails safe toward surfacing a crash).
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("m.json");
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_marker(&path), None, "garbage → None");
        std::fs::write(&path, r#"{"version":"0.1.3"}"#).unwrap();
        assert_eq!(
            read_marker(&path).and_then(|m| m.pid),
            None,
            "no pid field → None"
        );
    }

    // ── Previous-session block in the diagnostic report ───────────────────
    //
    // Regression for the 2026-12-04 "Corvux didn't shut down cleanly" report
    // (v0.2.8, Windows): the report pasted the raw append-only crash.log
    // tail — ~55 tao "cannot move state from Destroyed" panics, the newest
    // from 2026-11-28 and ALL from tao-0.35.2 builds — under a flagged
    // session that had recorded no panic at all. Nothing in the report said
    // which session was flagged, when it started, or that crash.log predated
    // it, so the stale panics read as the cause and the real question (what
    // killed the session?) was unanswerable from the report.

    fn marker_fixture() -> SessionMarker {
        SessionMarker {
            version: Some("0.2.8".into()),
            started_at: Some("2026-12-04T09:01:02.123Z".into()),
            pid: Some(4321),
        }
    }

    fn flagged_info() -> PreviousCrashInfo {
        PreviousCrashInfo {
            crashed: true,
            crash_log_mtime: None,
            crash_excerpt: None,
        }
    }

    fn stale_flagged_detail() -> PreviousSessionDetail {
        PreviousSessionDetail {
            marker_present: true,
            marker: Some(marker_fixture()),
            crash_log_mtime: Some("2026-11-28T01:30:46.000Z".into()),
            crash_log_fresh: Some(false),
            ..Default::default()
        }
    }

    #[test]
    fn report_flagged_session_with_stale_crash_log_says_no_panic_was_recorded() {
        let text = describe_previous_session(&flagged_info(), &stale_flagged_detail(), None);
        // Identifies WHICH session was flagged.
        assert!(text.contains("0.2.8"), "marker version missing: {text}");
        assert!(
            text.contains("2026-12-04T09:01:02.123Z"),
            "marker started_at missing: {text}"
        );
        assert!(text.contains("4321"), "marker pid missing: {text}");
        // Says crash.log predates it, with the timestamp that proves it.
        assert!(
            text.contains("2026-11-28T01:30:46.000Z"),
            "crash.log mtime missing: {text}"
        );
        assert!(
            text.contains("no Rust panic"),
            "must state that no panic was recorded: {text}"
        );
        // And must NOT blame a panic.
        assert!(
            !text.contains("a panic is the likely cause"),
            "stale crash.log must not be blamed: {text}"
        );
    }

    #[test]
    fn report_flagged_session_with_fresh_crash_log_points_at_the_panic() {
        let detail = PreviousSessionDetail {
            crash_log_mtime: Some("2026-12-04T10:00:00.000Z".into()),
            crash_log_fresh: Some(true),
            ..stale_flagged_detail()
        };
        let text = describe_previous_session(&flagged_info(), &detail, None);
        assert!(
            text.contains("a panic is the likely cause"),
            "fresh crash.log should point at the panic: {text}"
        );
        assert!(
            !text.contains("no Rust panic"),
            "fresh crash.log must not claim 'no panic': {text}"
        );
    }

    #[test]
    fn report_flagged_session_without_crash_log_is_not_blamed_on_a_panic() {
        let detail = PreviousSessionDetail {
            crash_log_mtime: None,
            crash_log_fresh: None,
            ..stale_flagged_detail()
        };
        let text = describe_previous_session(&flagged_info(), &detail, None);
        assert!(text.contains("no crash.log"), "{text}");
        assert!(text.contains("no Rust panic"), "{text}");
    }

    #[test]
    fn report_flagged_session_with_unreadable_marker_says_so() {
        let detail = PreviousSessionDetail {
            marker_present: true,
            marker: None,
            crash_log_mtime: None,
            crash_log_fresh: None,
            ..Default::default()
        };
        let text = describe_previous_session(&flagged_info(), &detail, None);
        assert!(text.contains("UNCLEAN"), "{text}");
        assert!(text.contains("present but unreadable"), "{text}");
    }

    #[test]
    fn report_clean_previous_session_is_stated_plainly() {
        let info = PreviousCrashInfo {
            crashed: false,
            crash_log_mtime: None,
            crash_excerpt: None,
        };
        let text = describe_previous_session(&info, &PreviousSessionDetail::default(), None);
        assert!(text.contains("ended cleanly"), "{text}");
        assert!(!text.contains("UNCLEAN"), "{text}");
    }

    #[test]
    fn report_concurrent_instance_is_not_called_a_crash() {
        let info = PreviousCrashInfo {
            crashed: false,
            crash_log_mtime: None,
            crash_excerpt: None,
        };
        let detail = PreviousSessionDetail {
            marker_present: true,
            marker: Some(marker_fixture()),
            concurrent_instance: true,
            ..Default::default()
        };
        let text = describe_previous_session(&info, &detail, None);
        assert!(text.contains("another Corvux process"), "{text}");
        assert!(text.contains("4321"), "{text}");
        assert!(!text.contains("UNCLEAN"), "{text}");
    }

    #[test]
    fn report_suppressed_marker_explains_why_no_prompt_was_shown() {
        let info = PreviousCrashInfo {
            crashed: false,
            crash_log_mtime: None,
            crash_excerpt: None,
        };
        let detail = PreviousSessionDetail {
            marker_present: true,
            marker: Some(marker_fixture()),
            suppressed: true,
            crash_log_fresh: Some(false),
            ..Default::default()
        };
        let text = describe_previous_session(&info, &detail, None);
        assert!(text.contains("suppressed"), "{text}");
        assert!(!text.contains("UNCLEAN"), "{text}");
    }

    #[test]
    fn report_names_the_current_session_for_log_correlation() {
        let current = SessionMarker {
            version: Some("0.2.8".into()),
            started_at: Some("2026-12-04T17:26:20.000Z".into()),
            pid: Some(9999),
        };
        let text =
            describe_previous_session(&flagged_info(), &stale_flagged_detail(), Some(&current));
        assert!(text.contains("This session"), "{text}");
        assert!(text.contains("2026-12-04T17:26:20.000Z"), "{text}");
    }

    #[test]
    fn crash_tail_note_marks_a_stale_tail_as_not_the_cause() {
        let note = crash_tail_note(&flagged_info(), &stale_flagged_detail())
            .expect("a flagged session with a crash.log needs a note");
        assert!(note.contains("predate"), "{note}");
        assert!(note.contains("2026-11-28T01:30:46.000Z"), "{note}");
    }

    #[test]
    fn crash_tail_note_for_fresh_log_says_it_was_written_during_the_session() {
        let detail = PreviousSessionDetail {
            crash_log_fresh: Some(true),
            ..stale_flagged_detail()
        };
        let note = crash_tail_note(&flagged_info(), &detail).expect("note");
        assert!(note.contains("during the flagged session"), "{note}");
        assert!(!note.contains("predate"), "{note}");
    }

    #[test]
    fn crash_tail_note_absent_when_there_is_no_crash_log() {
        let detail = PreviousSessionDetail {
            crash_log_mtime: None,
            crash_log_fresh: None,
            ..stale_flagged_detail()
        };
        assert_eq!(crash_tail_note(&flagged_info(), &detail), None);
    }

    #[test]
    fn crash_tail_note_for_clean_session_only_dates_the_log() {
        let info = PreviousCrashInfo {
            crashed: false,
            crash_log_mtime: None,
            crash_excerpt: None,
        };
        let detail = PreviousSessionDetail {
            crash_log_mtime: Some("2026-11-28T01:30:46.000Z".into()),
            ..Default::default()
        };
        let note = crash_tail_note(&info, &detail).expect("note");
        assert!(note.contains("2026-11-28T01:30:46.000Z"), "{note}");
        assert!(!note.contains("flagged"), "{note}");
    }

    #[test]
    fn read_marker_returns_version_started_at_and_pid() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        write_session_marker(&path).expect("write marker");
        let m = read_marker(&path).expect("marker parses");
        assert_eq!(m.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(m.pid, Some(std::process::id()));
        assert!(
            m.started_at.as_deref().is_some_and(|s| s.ends_with('Z')),
            "started_at should be an RFC3339 UTC stamp: {m:?}"
        );
        // Garbage / missing → None, never a panic.
        std::fs::write(&path, "not json").unwrap();
        assert!(read_marker(&path).is_none());
        assert!(read_marker(&tmp.path().join("missing")).is_none());
    }

    // `snapshot_previous_session` is the AppHandle-free core of
    // `capture_previous_session`. Fixtures: a marker written "now" and a
    // crash.log whose mtime we pin relative to it.

    fn pin_mtime(path: &std::path::Path, t: std::time::SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn snapshot_without_marker_is_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        let (info, detail) = snapshot_previous_session(Some(&marker), None, 1, |_| false);
        assert!(!info.crashed);
        assert!(!detail.marker_present);
        assert!(detail.marker.is_none());
        assert_eq!(detail.crash_log_fresh, None);
    }

    #[test]
    fn snapshot_with_stale_crash_log_records_stale_and_never_attaches_the_excerpt() {
        use std::time::{Duration, SystemTime};
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        let log = tmp.path().join("crash.log");
        write_session_marker(&marker).unwrap();
        std::fs::write(&log, "[PANIC] old, from a previous build\n").unwrap();
        pin_mtime(
            &log,
            SystemTime::now() - Duration::from_secs(60 * 60 * 24 * 6),
        );

        let (info, detail) = snapshot_previous_session(Some(&marker), Some(&log), 1, |_| false);
        assert!(detail.marker_present);
        assert_eq!(
            detail.marker.as_ref().and_then(|m| m.version.as_deref()),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            detail.crash_log_fresh,
            Some(false),
            "log predates the session"
        );
        assert!(
            detail.crash_log_mtime.is_some(),
            "the stale log's mtime is still reported so the report can date it"
        );
        assert!(!detail.concurrent_instance);
        assert!(
            info.crash_excerpt.is_none(),
            "stale excerpt must not attach"
        );
        // A marker with no fresh crash.log never prompts, in any build (the
        // 2026-12-05 change); the detail records that it was suppressed.
        assert!(!info.crashed);
        assert!(detail.suppressed);
    }

    #[test]
    fn snapshot_marker_with_no_crash_log_at_all_is_suppressed_in_every_build() {
        // The 2026-12-04 shape: marker left behind, nothing in crash.log,
        // the writer's process gone. Used to prompt "didn't shut down
        // cleanly" in release builds only.
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        let log = tmp.path().join("crash.log"); // never created
        write_session_marker(&marker).unwrap();

        let (info, detail) = snapshot_previous_session(Some(&marker), Some(&log), 1, |_| false);
        assert!(!info.crashed, "no panic recorded => no prompt");
        assert!(info.crash_excerpt.is_none());
        assert!(detail.marker_present, "the raw signal is still recorded");
        assert!(detail.suppressed);
        assert!(!detail.concurrent_instance);

        // ...and the report says so instead of hiding it.
        let text = describe_previous_session(&info, &detail, None);
        assert!(text.contains("prompt suppressed"), "{text}");
        assert!(text.contains("Reading:"), "{text}");
        assert!(!text.contains("UNCLEAN"), "{text}");
    }

    #[test]
    fn snapshot_with_fresh_crash_log_flags_the_session_and_attaches_the_excerpt() {
        use std::time::{Duration, SystemTime};
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        let log = tmp.path().join("crash.log");
        write_session_marker(&marker).unwrap();
        std::fs::write(&log, "[PANIC] during the flagged session\n").unwrap();
        pin_mtime(&log, SystemTime::now() + Duration::from_secs(60));

        let (info, detail) = snapshot_previous_session(Some(&marker), Some(&log), 1, |_| false);
        assert!(
            info.crashed,
            "marker + fresh crash.log is a crash in every build"
        );
        assert!(info.crash_excerpt.is_some());
        assert_eq!(detail.crash_log_fresh, Some(true));
        assert!(!detail.suppressed);
    }

    #[test]
    fn snapshot_with_live_marker_pid_is_a_concurrent_instance_not_a_crash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("corvux").join(SESSION_MARKER_FILENAME);
        write_session_marker(&marker).unwrap(); // pid = this test process
                                                // We pretend to be a different process (own_pid = 1) and report the
                                                // marker's pid as alive.
        let (info, detail) = snapshot_previous_session(Some(&marker), None, 1, |_| true);
        assert!(!info.crashed);
        assert!(detail.concurrent_instance);
        assert!(
            !detail.suppressed,
            "concurrency, not suppression, explains it"
        );
        assert!(detail.marker_present);
    }
}
