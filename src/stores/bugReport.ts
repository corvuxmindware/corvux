import { createSignal, createRoot } from "solid-js";
import { commands, isTauri, unwrap } from "../lib/invoke";
import { errMsg } from "../lib/error";
import { log, type LogEntry } from "../lib/log";
import {
  DETAILS_SEP,
  DETAILS_SEP_BYTES,
  MAX_ENTRY_BYTES,
  MAX_SCOPE_BYTES,
  REPORT_BUDGET_BYTES,
  SECTION_BUDGET_BYTES,
  isPlainErrorInstance,
  omittedOverLimitText,
  omittedText,
  safeSerializeDetails,
  utf8ByteLength,
} from "../lib/diagnostic-limits";
import { settingsStore } from "./settings";

/**
 * Bug-report flow — captures a user description, bundles the diagnostic
 * report, and routes the whole thing through the user's configured
 * support endpoint (mailto: or https:// URL).
 *
 * Two reasons to open the modal:
 *   - User-initiated from Settings → Diagnostics or a toast "Report" button
 *     (`open()` with no args).
 *   - Post-crash, after `check_previous_crash` returns `crashed: true` on
 *     next launch (`open({ context: "previous-crash", excerpt })`). In that
 *     case the modal pre-fills "Corvux closed unexpectedly during the
 *     previous session" so the user only types the *what were you doing?*
 *     part.
 *
 * Routing strategy:
 *   1. Build the diagnostic report via `get_diagnostic_report` IPC.
 *   2. Concatenate `userDescription + "\n\n---\n\n" + diagnosticReport`.
 *   3. Always copy the full payload to clipboard — it's longer than most
 *      mailto: clients accept inline, and clipboard delivery is universal.
 *   4. If `support_endpoint` is `mailto:...`: open with a *summary* body
 *      saying "Diagnostic report copied to clipboard — paste below."
 *   5. If it's `https://...`: open the URL in a new tab; user pastes the
 *      report into whatever form is on the other side.
 *   6. If unset: skip step 4/5, just confirm the copy succeeded and tell
 *      the user where to paste it.
 *
 * No outbound HTTP from the app — the user's choice of mail client or
 * browser is what does the network I/O. Honors the local-first stance.
 */

interface DiagnosticReport {
  text: string;
  app_version: string;
  os: string;
  arch: string;
  log_count: number;
}

export interface BugReportContext {
  /** What surfaced the modal — drives the pre-filled headline. */
  kind: "manual" | "toast-error" | "previous-crash";
  /** Initial user-description text. Pre-fill for the post-crash path so
   *  the user only adds repro details. */
  initialDescription?: string;
  /** Crash log excerpt to pre-include in the description. Only used by
   *  the "previous-crash" path. */
  crashExcerpt?: string;
}

export interface BugReportSubmitResult {
  /** True when the diagnostic report was successfully copied. The caller
   *  can show a different success message if false (the IPC failed). */
  copied: boolean;
  /** Which channel the user was routed to. `null` when no support
   *  endpoint is configured — caller should show a "paste into your
   *  channel" hint. */
  routed: "mailto" | "browser" | null;
  /** Friendly error message, when something went wrong end-to-end. */
  error?: string;
}

function createBugReportStore() {
  const [open, setOpen] = createSignal<BugReportContext | null>(null);
  const [submitting, setSubmitting] = createSignal(false);

  /** Surface the modal. Multiple calls collapse to the most recent
   *  context — there's only one bug-report modal at a time. */
  function show(ctx: BugReportContext = { kind: "manual" }) {
    setOpen(ctx);
  }

  function dismiss() {
    setOpen(null);
  }

  /** Build + copy + open. Returns a result the modal renders inline. */
  async function submit(userDescription: string): Promise<BugReportSubmitResult> {
    setSubmitting(true);
    try {
      let report: DiagnosticReport | null = null;
      if (isTauri) {
        try {
          // S-01: support / clipboard-bound path — always redacted.
          // Defaults to redacted server-side now, but pass explicit
          // `true` so the intent is obvious at the call site.
          report = await unwrap(commands.getDiagnosticReport(true));
        } catch (e) {
          // Diagnostic IPC failure shouldn't block the user from sending
          // their description — fall through with a stub report.
          log.warn("bug-report", "get_diagnostic_report failed", e);
        }
      }

      const ctx = open();
      const headline = headlineFor(ctx);
      // B3: snapshot the frontend ring buffer at submit time. Drains a
      // copy so future log calls (e.g. from the modal itself closing)
      // don't perturb what the user sees in their report.
      const frontendLogs = log.drain();
      const fullPayload = buildPayload({
        headline,
        userDescription,
        crashExcerpt: ctx?.crashExcerpt,
        report,
        frontendLogs,
      });

      let copied = false;
      try {
        await navigator.clipboard.writeText(fullPayload);
        copied = true;
      } catch {
        // Headless browser dev / clipboard permission denied — fall
        // back to the textarea trick, same shape as Toast.tsx.
        const ta = document.createElement("textarea");
        ta.value = fullPayload;
        document.body.appendChild(ta);
        ta.select();
        try {
          copied = document.execCommand("copy");
        } catch {
          copied = false;
        }
        document.body.removeChild(ta);
      }

      const endpoint = settingsStore.settings().support_endpoint?.trim() ?? "";
      let routed: BugReportSubmitResult["routed"] = null;
      if (endpoint) {
        const launched = launchSupportEndpoint({
          endpoint,
          headline,
          userDescription,
          appVersion: report?.app_version ?? "",
          os: report?.os ?? "",
        });
        routed = launched;
      }

      return { copied, routed };
    } catch (e) {
      const message = errMsg(e);
      return { copied: false, routed: null, error: message };
    } finally {
      setSubmitting(false);
    }
  }

  return { open, submitting, show, dismiss, submit };
}

function headlineFor(ctx: BugReportContext | null): string {
  if (!ctx) return "Bug report";
  switch (ctx.kind) {
    case "previous-crash":
      // Distinguish a real crash (we captured a crash.log excerpt) from an
      // unclean shutdown with no crash artifact — force-quit, OOM, power
      // loss. Don't over-claim "crash" for the latter.
      return ctx.crashExcerpt
        ? "Corvux crashed last time"
        : "Corvux didn't shut down cleanly";
    case "toast-error":
      return "Error in Corvux";
    case "manual":
    default:
      return "Bug report";
  }
}

interface PayloadInput {
  headline: string;
  userDescription: string;
  crashExcerpt?: string;
  report: DiagnosticReport | null;
  frontendLogs: readonly LogEntry[];
}

/** Markdown-formatted blob the user pastes into their support channel.
 *  Order: headline → user narrative → auto-generated diagnostics (crash
 *  excerpt when relevant → backend diagnostic report → frontend log ring B3).
 *
 *  Size policy: the headline and the user's own description stay intact. ALL
 *  auto-generated diagnostics together (crash excerpt, backend report,
 *  frontend logs, headings, fences, separators and omission notices) stay
 *  within `REPORT_BUDGET_BYTES` (256 KiB UTF-8). Frontend entries are
 *  formatted and redacted newest-first until the remaining budget is full,
 *  stopping before touching older entries that would be dropped. */
export function buildPayload(input: PayloadInput): string {
  const headerLines: string[] = [`# ${input.headline}`, ""];
  if (input.userDescription.trim()) {
    headerLines.push("## What happened");
    headerLines.push(input.userDescription.trim());
    headerLines.push("");
  }

  const diagnostics = buildDiagnosticsBlock({
    crashExcerpt: input.crashExcerpt,
    report: input.report,
    frontendLogs: input.frontendLogs,
  });
  return headerLines.join("\n") + "\n" + diagnostics;
}

/** Bound `text` to at most `budget` bytes by keeping head + tail whole lines
 *  with `notice` in between (mirroring Rust `bounded_panic_text`). Returns
 *  `text` unchanged when it already fits. */
function boundHeadTailLines(text: string, budget: number, label: string): string {
  const totalBytes = utf8ByteLength(text);
  if (totalBytes <= budget) return text;
  if (budget <= 0) return "";
  const lines = text.split("\n");
  const placeholderNotice = `\n[… ${label} cut: ${totalBytes} bytes left out …]\n`;
  const noticeReserve = utf8ByteLength(placeholderNotice);
  if (budget <= noticeReserve) {
    const fallback = `[… ${label} omitted (${totalBytes} bytes) …]`;
    return utf8ByteLength(fallback) <= budget ? fallback : "";
  }
  const usable = budget - noticeReserve;
  const half = Math.floor(usable / 2);

  let headEnd = 0;
  let headBytes = 0;
  while (headEnd < lines.length) {
    const lineBytes = utf8ByteLength(lines[headEnd]) + (headEnd > 0 ? 1 : 0);
    if (headBytes + lineBytes > half) break;
    headBytes += lineBytes;
    headEnd += 1;
  }

  let tailStart = lines.length;
  let tailBytes = 0;
  while (tailStart > headEnd) {
    const lineBytes = utf8ByteLength(lines[tailStart - 1]) + (tailStart < lines.length ? 1 : 0);
    if (tailBytes + lineBytes > usable - headBytes) break;
    tailBytes += lineBytes;
    tailStart -= 1;
  }

  const leftOut = Math.max(0, totalBytes - headBytes - tailBytes);
  const notice = `[… ${label} cut: ${leftOut} bytes left out …]`;
  const parts: string[] = [];
  if (headEnd > 0) parts.push(lines.slice(0, headEnd).join("\n"));
  parts.push(notice);
  if (tailStart < lines.length) parts.push(lines.slice(tailStart).join("\n"));
  const result = parts.join("\n");
  if (utf8ByteLength(result) <= budget) return result;
  return utf8ByteLength(notice) <= budget ? notice : "";
}

/** Trim a backend diagnostic report to at most `budget` UTF-8 bytes on a
 *  whole-line boundary, closing an open code fence if the cut fell inside one. */
function boundBackendReport(text: string, budget: number): string {
  const totalBytes = utf8ByteLength(text);
  if (totalBytes <= budget) return text;
  if (budget <= 0) return "";
  const lines = text.split("\n");
  const maxNotice = `\n\`\`\`\n[… backend report cut: ${totalBytes} bytes left out to keep diagnostics within 256 KiB …]`;
  const reserve = utf8ByteLength(maxNotice);
  if (budget <= reserve) {
    const tiny = `[… backend report omitted (${totalBytes} bytes) …]`;
    return utf8ByteLength(tiny) <= budget ? tiny : "";
  }
  const usable = budget - reserve;
  let kept = 0;
  let keptBytes = 0;
  let fences = 0;
  while (kept < lines.length) {
    const lb = utf8ByteLength(lines[kept]) + (kept > 0 ? 1 : 0);
    if (keptBytes + lb > usable) break;
    keptBytes += lb;
    if (lines[kept].trimStart().startsWith("```")) fences += 1;
    kept += 1;
  }
  const leftOut = Math.max(0, totalBytes - keptBytes);
  const closeFence = fences % 2 === 1 ? "```\n" : "";
  const notice = `${closeFence}[… backend report cut: ${leftOut} bytes left out to keep diagnostics within 256 KiB …]`;
  return kept > 0 ? `${lines.slice(0, kept).join("\n")}\n${notice}` : notice;
}

function frontendLogsHeading(kept: number, total: number): string {
  if (kept === total) return `## Frontend Logs (last ${total} entries)`;
  return `## Frontend Logs (${kept} of ${total} entries; the oldest ${total - kept} are left out to keep diagnostics within 256 KiB)`;
}

function buildDiagnosticsBlock(input: {
  crashExcerpt?: string;
  report: DiagnosticReport | null;
  frontendLogs: readonly LogEntry[];
}): string {
  const sections: string[] = [];
  let usedBytes = 0;

  const pushSection = (section: string) => {
    const sep = sections.length > 0 ? 2 : 0; // "\n\n"
    usedBytes += sep + utf8ByteLength(section);
    sections.push(section);
  };

  if (input.crashExcerpt && input.crashExcerpt.trim()) {
    const prefix = "## Crash excerpt\n```\n";
    const suffix = "\n```";
    const wrapperBytes = utf8ByteLength(prefix) + utf8ByteLength(suffix);
    const maxBody = Math.min(SECTION_BUDGET_BYTES, REPORT_BUDGET_BYTES - wrapperBytes);
    // Bound raw excerpt FIRST so GroupTable/QuoteIndex never run over a giant
    // payload, then redact LINE BY LINE so an unclosed quote on one line never
    // swallows `Location:` or the next line (twin of Rust `crash_tail`).
    const preBounded = boundHeadTailLines(
      input.crashExcerpt.trim(),
      Math.max(0, maxBody * 2),
      "crash excerpt",
    );
    const redactedLines = preBounded
      .split("\n")
      .map((line) => redactDiagnosticText(line))
      .join("\n");
    const bounded = boundHeadTailLines(redactedLines, Math.max(0, maxBody), "crash excerpt");
    if (bounded) {
      pushSection(`${prefix}${bounded}${suffix}`);
    }
  }

  const backendRaw = input.report
    ? input.report.text.trim()
    : "_(diagnostic report unavailable — IPC failed or running in browser dev)_";
  const backendSep = sections.length > 0 ? 2 : 0;
  const backendBudget = Math.max(0, REPORT_BUDGET_BYTES - usedBytes - backendSep);
  const backendText = boundBackendReport(backendRaw, backendBudget);
  if (backendText) {
    pushSection(backendText);
  }

  // B3: frontend log ring snapshot. Walk newest-to-oldest and stop as soon as
  // the remaining shared budget is exhausted — never format or redact older
  // entries that will be left out.
  const total = input.frontendLogs.length;
  if (total > 0) {
    const sep = sections.length > 0 ? 2 : 0;
    const avail = REPORT_BUDGET_BYTES - usedBytes - sep;
    const fenceBytes = utf8ByteLength("\n```\n\n```");
    const keptLinesRev: string[] = [];
    let bodyBytes = 0;

    for (let i = total - 1; i >= 0; i--) {
      const line = renderBoundedLogEntry(input.frontendLogs[i]);
      const lineBytes = utf8ByteLength(line) + (keptLinesRev.length > 0 ? 1 : 0);
      const nextCount = keptLinesRev.length + 1;
      const headingBytes = utf8ByteLength(frontendLogsHeading(nextCount, total));
      if (headingBytes + fenceBytes + bodyBytes + lineBytes > avail) {
        break;
      }
      keptLinesRev.push(line);
      bodyBytes += lineBytes;
    }

    if (keptLinesRev.length > 0) {
      const kept = keptLinesRev.length;
      const heading = frontendLogsHeading(kept, total);
      const body = keptLinesRev.reverse().join("\n");
      pushSection(`${heading}\n\`\`\`\n${body}\n\`\`\``);
    } else {
      const notice = `_(${total} frontend log ${total === 1 ? "entry" : "entries"} left out to keep diagnostics within 256 KiB)_`;
      if (utf8ByteLength(notice) <= avail) {
        pushSection(notice);
      }
    }
  }

  return sections.join("\n\n");
}

/** Privacy boundary for renderer-owned diagnostic fragments. The backend
 * report is redacted server-side, but the frontend log ring and crash-popup
 * excerpt never cross that boundary before we append them to the clipboard.
 * Keep recognizable structure while removing paths, note names, credentials
 * and network addresses.
 *
 * TWIN of the Rust redactor in `src-tauri/src/diagnostics.rs`. The rules are
 * kept in step function for function, and checked against the same inputs:
 * - pass 1 (`redactValues`) is field-aware: a value behind a sensitive key
 *   (`path=`, `note_id:`, `{"pin":"…"}`), quoted or not, and a quote or
 *   bracket that never closes takes the rest of the entry with it; a quoted
 *   string that is itself a path; and a bare Windows path — even one with
 *   spaces, whose last segment may run over the following words;
 * - pass 2 (`redactTokensTracked`) goes token by token: a path (whole,
 *   including glued unclosed quotes), both the addresses AND the secret-shaped
 *   runs in it (never skipping secrets when an IP also matches).
 *
 * One deliberate difference: Rust replaces a path or note id with a digest
 * keyed per report. The renderer has no such key, so EVERYTHING here is a
 * fixed `<redacted:…>` mask and nothing is ever hashed — a hash of a 6-digit
 * PIN is the PIN.
 *
 * Size: `redactDiagnosticText` omits any line over 8 KiB (UTF-8) whole before
 * and after masking (used for multi-line blobs like crash excerpts).
 * `redactSingleEntry` applies the same 8 KiB limit to one complete log entry
 * across line breaks. `buildPayload` keeps ALL auto-generated diagnostics
 * together within `REPORT_BUDGET_BYTES` (256 KiB UTF-8), leaving the user's
 * own headline and description intact. */
export function redactDiagnosticText(input: string): string {
  return capLines(redactDiagnosticTextUncapped(capLines(input)));
}

/** Both passes with no size limit. For the linearity tests only — everything
 * that leaves the app goes through `redactDiagnosticText`. If pass 2 replaces
 * an address or secret immediately before an identifier character or quote
 * (e.g. `10.0.0.5%253A80note="My Diary"` -> `<redacted:addr>note="My Diary"`),
 * run pass 1 once more so the newly exposed field/quote is masked on the first
 * call and redaction stays idempotent. */
export function redactDiagnosticTextUncapped(input: string): string {
  const afterValues = redactValues(input);
  const [afterTokens, exposedBoundary] = redactTokensTracked(afterValues);
  return exposedBoundary ? redactValues(afterTokens) : afterTokens;
}

/** Redact ONE complete log entry (possibly multi-line), applying the 8 KiB
 *  UTF-8 limit to the WHOLE entry before and after redaction so a multiline
 *  entry cannot slip past the cap half at a time. */
function redactSingleEntry(body: string): string {
  const bytes = utf8ByteLength(body);
  if (bytes > MAX_ENTRY_BYTES) return omittedText(bytes);
  const redacted = redactDiagnosticTextUncapped(body);
  const redBytes = utf8ByteLength(redacted);
  return redBytes > MAX_ENTRY_BYTES ? omittedText(redBytes) : redacted;
}

/** `text` with every line longer than `MAX_ENTRY_BYTES` replaced by the
 * stand-in. Line breaks are kept, so nothing is ever cut mid-line. */
function capLines(text: string): string {
  if (text.length * 3 <= MAX_ENTRY_BYTES) return text;
  const lines = text.split("\n");
  let changed = false;
  for (let i = 0; i < lines.length; i++) {
    const bytes = utf8ByteLength(lines[i]);
    if (bytes > MAX_ENTRY_BYTES) {
      lines[i] = omittedText(bytes);
      changed = true;
    }
  }
  return changed ? lines.join("\n") : text;
}

// ── Pass 1: field-aware redaction (twin of `redact_values` in Rust) ────────
//
// Everything below works on JS string indices; every delimiter it looks for
// is ASCII, so a non-ASCII character inside a value can never be mistaken
// for one. Masks are `<redacted:kind>` with kind ∈ path | note | secret | addr.

type FieldKind = "path" | "note" | "secret" | "addr";

interface FieldValue {
  start: number;
  end: number;
  kind: FieldKind;
  quoted: boolean;
}

/** A mask, in either twin's shape: this side's `<redacted:kind>`, and the
 *  backend's `<path:1a2b3c4d>` / `<secret:redacted>` (a crash excerpt reaches
 *  this side after the backend wrote one). A mask is never looked inside. */
const PLACEHOLDER =
  /^(?:<redacted:(?:path|note|secret|addr)>|<(?:path|note):[0-9a-fA-F]{8}>|<(?:secret|addr):redacted>)$/;

// The four lists mirror `field_kind` in diagnostics.rs. Keep them identical.
const SECRET_EXACT = new Set([
  "ticket", "token", "pin", "secret", "password", "passwd", "passphrase",
  "authorization", "proxy_authorization", "auth_header", "cookie", "set_cookie",
  "pairing_code", "pair_code", "passcode", "otp", "totp", "invite_code",
  "apikey", "api_key", "accesskey", "access_key", "queue_key", "secret_key",
  "private_key", "session_key", "signing_key", "encryption_key", "pair_key",
  "resumption_token", "pairing_secret", "ticket_secret",
]);
const SECRET_SUFFIX = [
  "_ticket", "_token", "_secret", "_password", "_pass_word", "_passwd", "_passphrase",
  "_pass_phrase", "_passcode", "_pass_code", "_pairing_code", "_pair_code", "_invite_code",
  "_cookie", "_otp", "_totp", "_pin",
  "_api_key", "_access_key", "_queue_key", "_session_key", "_private_key", "_signing_key",
  "_encryption_key", "_pair_key", "_apikey", "_accesskey", "_queuekey", "_sessionkey",
  "_privatekey", "_signingkey", "_encryptionkey", "_pairkey",
];
const NOTE_EXACT = new Set([
  "note", "note_id", "noteid", "note_title", "note_name", "title", "doc_id",
  "docid", "old_title", "new_title", "source_note", "target_note", "spellings",
]);
/** A field about one note among several (`old_note_id`, `current_note_title`). */
const NOTE_SUFFIX = [
  "_note_id", "_noteid", "_note_title", "_note_name", "_doc_id", "_docid",
];
const PATH_EXACT = new Set([
  "path", "paths", "file", "filename", "file_name", "folder", "folder_name", "dir",
  "dir_name", "directory", "directory_name", "cwd", "home", "roost", "roost_name", "vault", "vault_name",
  "rel", "prefix", "rel_prefix", "app_data",
]);
const PATH_SUFFIX = [
  "_path", "_paths", "_file", "_filename", "_dir", "_folder", "_directory",
  "_prefix", "_file_name", "_folder_name", "_dir_name", "_directory_name",
];
const ADDRESS_EXACT = new Set([
  "addr", "addrs", "address", "addresses", "remote_addr", "local_addr",
  "peer_addr", "relay_url", "relay_urls", "proxy_url", "hostname",
  "device_name", "peer_name",
  // The field Corvux itself uses for a device's name (peer status, discovery
  // events, logged details objects).
  "display_name",
  "remote_ip", "client_ip", "peer_ip",
]);
const ADDRESS_SUFFIX = [
  "_addr", "_address", "_addresses", "_hostname", "_host_name", "_device_name", "_devicename",
  "_peer_name", "_peername", "_display_name", "_displayname",
];
const KEY_EXACT_LISTS = [SECRET_EXACT, NOTE_EXACT, PATH_EXACT, ADDRESS_EXACT];
/** Each list entry under its letters alone; the first list wins, as in Rust. */
const KEYS_BY_LETTERS: ReadonlyMap<string, string> = new Map(
  KEY_EXACT_LISTS.flatMap((list) => [...list])
    .reverse()
    .map((entry) => [entry.replace(/_/g, ""), entry]),
);

/** The key lists, for the test that spells every entry every way. */
export const FIELD_KEY_LISTS = {
  secret: { exact: [...SECRET_EXACT], suffix: SECRET_SUFFIX },
  note: { exact: [...NOTE_EXACT], suffix: NOTE_SUFFIX },
  path: { exact: [...PATH_EXACT], suffix: PATH_SUFFIX },
  addr: { exact: [...ADDRESS_EXACT], suffix: ADDRESS_SUFFIX },
} as const;

function endsWithAny(s: string, suffixes: readonly string[]): boolean {
  return suffixes.some((suffix) => s.endsWith(suffix));
}

/** One spelling for a key, for every lookup (Rust `normalize_key`): the last
 *  dotted segment (`peer.display_name` -> `display_name`) in snake_case. A
 *  word boundary is `-`, a lower-case letter or digit before a capital
 *  (`oldPath`), or the last capital of an acronym (`userAPIKey` ->
 *  `user_api_key`). Splitting alone would lose the keys the lists spell as
 *  one word (`hostName` is still `hostname`), so a key whose letters spell a
 *  list entry is that entry. */
function normalizeKey(key: string): string {
  const dot = key.lastIndexOf(".");
  const tail = dot === -1 || dot === key.length - 1 ? key : key.slice(dot + 1);
  const isUpper = (c: number): boolean => c >= 65 && c <= 90;
  const isLower = (c: number): boolean => c >= 97 && c <= 122;
  let out = "";
  for (let i = 0; i < tail.length; i++) {
    const c = tail.charCodeAt(i);
    if (isUpper(c) && i > 0) {
      const p = tail.charCodeAt(i - 1);
      const nextIsLower = i + 1 < tail.length && isLower(tail.charCodeAt(i + 1));
      if (isLower(p) || (p >= 48 && p <= 57) || (isUpper(p) && nextIsLower)) out += "_";
    }
    out += c === 0x2d ? "_" : isUpper(c) ? String.fromCharCode(c + 32) : tail[i];
  }
  if (KEY_EXACT_LISTS.some((list) => list.has(out))) return out;
  return KEYS_BY_LETTERS.get(out.replace(/_/g, "")) ?? out;
}

/** What a recognised field name says about its value. */
function fieldKind(key: string): FieldKind | null {
  const k = normalizeKey(key);
  if (SECRET_EXACT.has(k) || endsWithAny(k, SECRET_SUFFIX)) return "secret";
  if (NOTE_EXACT.has(k) || endsWithAny(k, NOTE_SUFFIX)) return "note";
  if (PATH_EXACT.has(k) || endsWithAny(k, PATH_SUFFIX)) return "path";
  if (ADDRESS_EXACT.has(k) || endsWithAny(k, ADDRESS_SUFFIX)) return "addr";
  return null;
}

const isIdentChar = (c: string): boolean => /[A-Za-z0-9_.-]/.test(c);
const isSpace = (c: string): boolean => c === " " || c === "\t";

/** Rust `char::is_whitespace` (the Unicode White_Space property). JS `\s`
 *  also matches U+FEFF, which Rust does not count: the twins follow Rust. */
function isWsCode(code: number): boolean {
  return (
    (code >= 0x09 && code <= 0x0d) ||
    code === 0x20 ||
    code === 0x85 ||
    code === 0xa0 ||
    code === 0x1680 ||
    (code >= 0x2000 && code <= 0x200a) ||
    code === 0x2028 ||
    code === 0x2029 ||
    code === 0x202f ||
    code === 0x205f ||
    code === 0x3000
  );
}

const isWs = (c: string): boolean => isWsCode(c.charCodeAt(0));

/** Rust `str::trim`: White_Space on both ends, nothing else. */
function trimWs(s: string): string {
  let a = 0;
  let b = s.length;
  while (a < b && isWsCode(s.charCodeAt(a))) a++;
  while (b > a && isWsCode(s.charCodeAt(b - 1))) b--;
  return s.slice(a, b);
}

/** Rust `str::to_ascii_lowercase`: ASCII letters only. */
function asciiLower(s: string): string {
  return s.replace(/[A-Z]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 32));
}

/** `C:\`, `C:/`, `\\server`, `\\?\` — a Windows root starting at `offset`
 *  (zero-allocation, matching Rust `char::is_whitespace` rather than JS `\s`). */
function startsWindowsRoot(t: string, offset = 0): boolean {
  if (t.length - offset < 3) return false;
  const c0 = t.charCodeAt(offset);
  const c1 = t.charCodeAt(offset + 1);
  const c2 = t.charCodeAt(offset + 2);
  const drive = isAlphaCode(c0) && c1 === CH_COLON && (c2 === CH_BACKSLASH || c2 === CH_SLASH);
  const unc = c0 === CH_BACKSLASH && c1 === CH_BACKSLASH && !isWsCode(c2);
  return drive || unc;
}

const isAlphaCode = (c: number): boolean => (c >= 65 && c <= 90) || (c >= 97 && c <= 122);

/** A complete `<redacted:…>` mask starting exactly at `pos`, else null. */
function placeholderAt(s: string, pos: number): number | null {
  if (s[pos] !== "<") return null;
  // A mask is at most 24 characters: bound the lookahead (linear scans).
  const gt = s.slice(pos, pos + 24).indexOf(">");
  if (gt === -1) return null;
  return PLACEHOLDER.test(s.slice(pos, pos + gt + 1)) ? gt + 1 : null;
}

function looksLikePath(s: string): boolean {
  if (!s) return false;
  // Windows long-path / device-namespace prefix, or a UNC share
  // (`\\server\share`).
  if (s.startsWith("\\\\") && s.length > 2) return true;
  // Drive-letter form: `C:\foo` or `C:/foo`.
  if (/^[A-Za-z]:[\\/]/.test(s)) return true;
  // Unix-style absolute / multi-segment relative path: `/` with two
  // non-empty segments (`/a/b`, `a/b`, `./x`, `~/x`), or one segment after a
  // leading `/` (`/vault`, `/etc/`).
  if (s.includes("/")) {
    const parts = s.split("/").filter((p) => p !== "").length;
    if (parts >= 2 || (parts === 1 && s.startsWith("/"))) return true;
  }
  // A relative Windows path (`.\x`, `..\x`, `Notes\Diary.md`).
  return backslashSeparated(s);
}

/** A relative Windows path: a `\` between two non-empty runs. A token with a
 *  double quote is escaped prose — unless at the very end (`Notes\x.md\"`).
 *  An apostrophe surrounded by alphanumerics (`Notes\Alice's Diary.md`) is
 *  kept as part of the path; any other `'` rejects the token. */
function backslashSeparated(s: string): boolean {
  const core = s.endsWith('\\"')
    ? s.slice(0, -2)
    : s.endsWith("\\'")
      ? s.slice(0, -2)
      : s;
  if (!core.includes("\\") || core.includes('"')) return false;
  for (let i = 0; i < core.length; i++) {
    if (core[i] === "'") {
      const prevOk = i > 0 && isAlnumCode(core.charCodeAt(i - 1));
      const nextOk = i + 1 < core.length && isAlnumCode(core.charCodeAt(i + 1));
      if (!prevOk || !nextOk) return false;
    }
  }
  return core.split("\\").filter((p) => p !== "").length >= 2;
}

/** Words after an unquoted path that are prose, not the path's last segment
 *  (`C:\Users\me\My Notes is locked` ends at `is`). English only; a folder
 *  named like one of them (`C:\Notes and Ideas`) loses the words after it.
 *  Same list as Rust. */
const PATH_STOP_WORDS: ReadonlySet<string> = new Set([
  "a", "an", "the", "and", "or", "but", "nor", "so", "yet", "for", "if", "then", "else", "when",
  "while", "until", "since", "because", "as", "than", "that", "this", "these", "those", "it",
  "its", "is", "are", "was", "were", "be", "been", "being", "am", "has", "have", "had", "do",
  "does", "did", "will", "would", "shall", "should", "can", "could", "may", "might", "must",
  "not", "no", "yes", "of", "in", "on", "at", "by", "to", "from", "with", "without", "into",
  "onto", "upon", "over", "under", "up", "down", "out", "off", "about", "after", "before",
  "during", "through", "between", "among", "across", "per", "via", "each", "every", "all",
  "any", "some", "such", "own", "same", "too", "very", "just", "also", "again", "once", "here",
  "there", "i", "we", "you", "he", "she", "they", "them", "his", "her", "their", "our", "your",
  "my", "me", "him", "us", "who", "whom", "whose", "which", "what", "where", "why", "how", "ok",
  "okay", "done", "failed", "failure", "error", "err", "denied", "skipped", "succeeded",
  "success", "errno", "complete", "completed", "finished", "found", "missing", "locked", "already",
  "still", "never", "always", "now",
]);

/** How many words after a path may join it as its last segment. */
const MAX_JOINED_WORDS = 3;

function isStopWord(w: string): boolean {
  return PATH_STOP_WORDS.has(asciiLower(w));
}

/** `name.ext`: a last segment that is a file, so the path is complete
 *  (`Private.md`, `x.xlsx`); a folder (`My`, `Notes`, `v2.0`) is not. Requires
 *  at least one ASCII letter in the extension so `v2.0` stays joinable. */
function hasFileExtension(segment: string): boolean {
  const dot = segment.lastIndexOf(".");
  if (dot <= 0 || dot === segment.length - 1) return false;
  const ext = segment.slice(dot + 1);
  if (ext.length > 8) return false;
  let hasLetter = false;
  for (let i = 0; i < ext.length; i++) {
    const c = ext.charCodeAt(i);
    if (isAlphaCode(c)) hasLetter = true;
    else if (!isDigitCode(c)) return false;
  }
  return hasLetter;
}

const isControlCode = (c: number): boolean => c <= 0x1f || (c >= 0x7f && c <= 0x9f);

/** Trailing punctuation / directional delimiters stripped in O(tail) with no
 *  backtracking regex. */
function isTrailingBoundaryCode(c: number): boolean {
  return (
    c === 0x2e ||
    c === 0x2c ||
    c === 0x3b ||
    c === 0x3a ||
    c === 0x21 ||
    c === 0x2190 ||
    c === 0x2192 ||
    c === 0x2191 ||
    c === 0x2193 ||
    c === 0x2194 ||
    c === 0x00ab ||
    c === 0x00bb ||
    c === 0x201c ||
    c === 0x201d ||
    c === 0x2018 ||
    c === 0x2019
  );
}

function isSimpleTrailingBoundaryCode(c: number): boolean {
  return (
    c === 0x2e ||
    c === 0x3a ||
    (c !== 0x2c && c !== 0x3b && c !== 0x21 && isTrailingBoundaryCode(c))
  );
}

function trimTrailingBoundary(s: string): string {
  let e = s.length;
  while (e > 0 && isTrailingBoundaryCode(s.charCodeAt(e - 1))) e--;
  return e === s.length ? s : s.slice(0, e);
}

function trimSimpleTrailingBoundary(s: string): string {
  let e = s.length;
  while (e > 0 && isSimpleTrailingBoundaryCode(s.charCodeAt(e - 1))) e--;
  return e === s.length ? s : s.slice(0, e);
}

function lastSegmentFrom(s: string, start: number, end: number): string {
  const f = s.lastIndexOf("/", end - 1);
  const b = s.lastIndexOf("\\", end - 1);
  const sep = Math.max(f, b);
  return sep >= start ? s.slice(sep + 1, end) : s.slice(start, end);
}

function hasControlChar(s: string): boolean {
  for (let i = 0; i < s.length; i++) {
    if (isControlCode(s.charCodeAt(i))) return true;
  }
  return false;
}

/** The part of the word after a path that may be the path's last segment:
 *  the word without trailing punctuation, when it is not a new field, a
 *  mask, a quote, a bracket, a separator, a control char or an ordinary prose
 *  word. Null when the path ends before it. */
function joinable(word: string): string | null {
  const core = trimTrailingBoundary(word);
  if (
    core === "" ||
    core.startsWith("<") ||
    core.startsWith("=") ||
    hasControlChar(core) ||
    /["'<>\[\]{}(),;|?*\\/=]/.test(core) ||
    isStopWord(core)
  ) {
    return null;
  }
  return core;
}

/** `input` as (body, trailing whitespace) pairs; concatenated, they give
 *  `input` back. Whitespace as Rust sees it (see `isWsCode`). */
function splitTokens(input: string): Array<[string, string]> {
  const toks: Array<[string, string]> = [];
  const n = input.length;
  let i = 0;
  while (i < n) {
    const bodyStart = i;
    while (i < n && isWsCode(input.charCodeAt(i))) i++;
    if (i > bodyStart) toks.push(["", input.slice(bodyStart, i)]);
    const start = i;
    while (i < n && !isWsCode(input.charCodeAt(i))) i++;
    const wsStart = i;
    while (i < n && isWsCode(input.charCodeAt(i))) i++;
    toks.push([input.slice(start, wsStart), input.slice(wsStart, i)]);
  }
  return toks;
}

const NO_POS = -1;

/** Closing quotes for ONE text, all answered from one table built in a single
 *  backward pass (twin of `QuoteIndex` in Rust). The search used to run
 *  forward from every quote, so a line full of quotes that never close cost
 *  quadratic time.
 *
 *  For a quote at `p`:
 *  - `onLine(p)` is what a forward search on the same line returns: the first
 *    unescaped matching quote, else the first matching quote of any kind (a
 *    Windows path may end in `\`, which looks like an escape), else `null`.
 *    An escaped quote is one preceded by an odd number of `\`.
 *  - `anywhere(p)` is the same over the whole text, for a value that
 *    continues on a later line.
 *  - `lineEnd(p)` is the next line break at or after `p`, else the end. */
class QuoteIndex {
  /** Three entries per index: `onLine`, `anywhere`, `lineEnd`. */
  private table: Int32Array | null = null;

  constructor(private readonly s: string) {}

  private build(): Int32Array {
    if (this.table) return this.table;
    const b = this.s;
    const n = b.length;
    const t = new Int32Array(3 * Math.max(n, 1)).fill(NO_POS);
    // Nearest quote of each kind (`"` then `'`) seen so far, to the right.
    let lineAny = [NO_POS, NO_POS];
    let lineUnescaped = [NO_POS, NO_POS];
    let allAny = [NO_POS, NO_POS];
    let allUnescaped = [NO_POS, NO_POS];
    let lineEnd = n;
    for (let i = n - 1; i >= 0; i--) {
      const c = b.charCodeAt(i);
      if (c === 10 || c === 13) {
        lineAny = [NO_POS, NO_POS];
        lineUnescaped = [NO_POS, NO_POS];
        lineEnd = i;
      }
      t[3 * i + 2] = lineEnd;
      const q = c === 34 ? 0 : c === 39 ? 1 : -1;
      if (q === -1) continue;
      t[3 * i] = lineUnescaped[q] !== NO_POS ? lineUnescaped[q] : lineAny[q];
      t[3 * i + 1] = allUnescaped[q] !== NO_POS ? allUnescaped[q] : allAny[q];
      // Is the quote at `i` itself escaped? Every `\` is looked at once per
      // quote that directly follows its run, so this stays linear.
      let k = i;
      while (k > 0 && b.charCodeAt(k - 1) === 0x5c) k--;
      lineAny[q] = i;
      allAny[q] = i;
      if ((i - k) % 2 === 0) {
        lineUnescaped[q] = i;
        allUnescaped[q] = i;
      }
    }
    this.table = t;
    return t;
  }

  private get(p: number, slot: number): number {
    const v = this.build()[3 * p + slot];
    return v === undefined ? NO_POS : v;
  }

  onLine(p: number): number | null {
    const v = this.get(p, 0);
    return v === NO_POS ? null : v;
  }

  anywhere(p: number): number | null {
    const v = this.get(p, 1);
    return v === NO_POS ? null : v;
  }

  lineEnd(p: number): number {
    const v = this.get(p, 2);
    return v === NO_POS ? this.s.length : v;
  }
}

/** Where an UNQUOTED path starting at `start` ends: walks over a space when
 *  the next word still has a separator (`C:\Team Notes\Private.md`), or when
 *  the path has no file name yet and the next word is not prose
 *  (`C:\Users\me\My Notes`, at most `MAX_JOINED_WORDS` of them). Stops at
 *  characters no Windows path holds, an unmatched `)` / `]` / `}` and at
 *  `, ` / `;`. Trailing punctuation and a `:line:col` suffix stay outside. */
function pathExtent(s: string, start: number): number {
  let i = start;
  if (s.startsWith("\\\\?\\", i) || s.startsWith("\\\\.", i)) i += 4;
  let end = i;
  let depth = 0;
  let joined = 0;
  while (i < s.length) {
    const c = s[i];
    if (c === "(") {
      depth++;
      i++;
      end = i;
      continue;
    }
    if (c === ")") {
      if (depth === 0) break;
      depth--;
      i++;
      end = i;
      continue;
    }
    if (c === "," || c === ";") {
      const next = s[i + 1];
      if (next === undefined || c === ";" || next === " " || next === "\t" || next === "\n" || next === "\r") break;
      i++;
      end = i;
      continue;
    }
    if (c === " ") {
      const wordStart = i + 1;
      let wordEnd = wordStart;
      while (wordEnd < s.length) {
        const wc = s.charCodeAt(wordEnd);
        if (isWsCode(wc) || isControlCode(wc)) break;
        wordEnd++;
      }
      const word = s.slice(wordStart, wordEnd);
      const firstSep = word.search(/[\\/]/);
      const eq = word.indexOf("=");
      // What has been walked so far ends in the path's last segment.
      const soFar = lastSegmentFrom(s, start, i);
      if (firstSep !== -1 && (eq === -1 || firstSep < eq)) {
        i = wordEnd;
        end = wordEnd;
        continue;
      }
      if (joined < MAX_JOINED_WORDS && !hasFileExtension(soFar)) {
        // The path's last segment continues after the space
        // (`C:\Users\me\My Notes`): take the word, not its punctuation.
        const core = joinable(word);
        if (core === null) break;
        i = wordStart + core.length;
        end = i;
        joined += 1;
        continue;
      }
      break;
    }
    if (isControlCode(s.charCodeAt(i)) || "\"<>|?*]}".includes(c)) break;
    i++;
    end = i;
  }
  let e = end;
  for (;;) {
    const trimmed = trimTrailingBoundary(s.slice(start, e));
    let next = start + trimmed.length;
    const colon = trimmed.lastIndexOf(":");
    if (colon >= 2 && colon + 1 < trimmed.length && /^\d+$/.test(trimmed.slice(colon + 1))) {
      next = start + colon;
    }
    if (next === e) break;
    e = next;
  }
  return e;
}

/** End of an unquoted NON-path value: whitespace, control char or a closing
 *  delimiter (Rust `simple_extent`; whitespace as Rust sees it). */
function simpleExtent(s: string, start: number): number {
  const n = s.length;
  let i = start;
  while (i < n) {
    const c = s.charCodeAt(i);
    if (
      isWsCode(c) ||
      isControlCode(c) ||
      c === 44 || // ,
      c === 59 || // ;
      c === 41 || // )
      c === 93 || // ]
      c === 125 || // }
      c === 62 || // >
      c === 34 || // "
      c === 39 // '
    ) {
      break;
    }
    i++;
  }
  return start + trimSimpleTrailingBoundary(s.slice(start, i)).length;
}

/** How many words may follow the first one in an unquoted value of several
 *  words (see `spacedValueExtent`). Same as Rust. */
const MAX_NAME_WORDS = 4;

/** The non-ASCII characters of Rust `is_name_char`: letters, digits and
 *  combining marks in any script, the zero-width joiners, `’`. */
const UNICODE_NAME_CHAR = /[\p{Alphabetic}\p{N}\p{M}\u200c\u200d\u2019]/u;

/** Code units of the character at `i` (2 outside the BMP). */
function codePointWidth(s: string, i: number): number {
  const c = s.charCodeAt(i);
  return c >= 0xd800 && c <= 0xdbff && i + 1 < s.length ? 2 : 1;
}

/** A character a personal name is made of (Rust `is_name_char`): letters,
 *  digits and combining marks in any script, `_`, `-`, an apostrophe, `.`,
 *  `+`, `&`. Anything
 *  else (`=`, `"`, `/`, a comma, a bracket…) is a delimiter or prose
 *  punctuation and ends the name. */
function isNameCodePoint(cp: number): boolean {
  return cp < 0x80
    ? isAlnumCode(cp) ||
      cp === 0x5f ||
      cp === 0x2d ||
      cp === 0x27 ||
      cp === 0x2e ||
      cp === 0x2b ||
      cp === 0x26
    : UNICODE_NAME_CHAR.test(String.fromCodePoint(cp));
}

function allNameChars(s: string): boolean {
  for (let i = 0; i < s.length; ) {
    if (!isNameCodePoint(s.codePointAt(i)!)) return false;
    i += codePointWidth(s, i);
  }
  return true;
}

/** Keys that hold a device's name ("Alex's iPhone"). */
function isNameKey(normKey: string): boolean {
  return ["device_name", "peer_name", "display_name"].some(
    (name) => normKey === name || normKey.endsWith(`_${name}`),
  );
}

/** Words that join the parts of a name (`Notes on therapy`). In a value
 *  behind a name or title key they belong to the name when a name word
 *  follows. */
const NAME_CONNECTORS: ReadonlySet<string> = new Set([
  "a", "an", "and", "at", "by", "for", "from", "in", "my", "of", "on", "the", "to", "with",
]);

/** A title or an initial whose full stop is part of the name (`Dr.`, `J.`). */
function isAbbreviation(word: string): boolean {
  return /^\p{Alphabetic}{1,2}$/u.test(word) || ["mrs", "prof"].includes(asciiLower(word));
}

/** Keys that hold personal text rather than an id: the title of a note. */
function isTitleKey(normKey: string): boolean {
  return (
    normKey === "title" ||
    normKey === "note_title" ||
    normKey === "old_title" ||
    normKey === "new_title" ||
    normKey === "note_name" ||
    normKey.endsWith("_note_title") ||
    normKey.endsWith("_note_name")
  );
}

/** How the words after the first one are taken into an unquoted value. */
type Join = "words" | "to-file-name";

/** Which unquoted values may run over several words (Rust `value_join`).
 *  `peer` is not among them on purpose: it stays readable for short peer
 *  ids (D10). */
function valueJoin(normKey: string, kind: FieldKind): Join | null {
  if (kind === "note") return isTitleKey(normKey) ? "words" : "to-file-name";
  if (kind === "addr" && isNameKey(normKey)) return "words";
  return null;
}

/** The part of a word that may follow the first one in an unquoted
 *  multi-word value: the word without its trailing punctuation, when it is
 *  plain name text and not prose. A label (`image:`) names what comes after
 *  it and is never part of a name. */
function nameJoinable(word: string): string | null {
  if (word.endsWith(":")) return null;
  let e = word.length;
  while (e > 0) {
    const c = word.charCodeAt(e - 1);
    if (isTrailingBoundaryCode(c) || c === 0x29 || c === 0x5d || c === 0x7b || c === 0x7d) e--;
    else break;
  }
  const core = word.slice(0, e);
  if (core === "" || isStopWord(core) || !allNameChars(core)) return null;
  return core;
}

/** End of the FIRST word of an unquoted multi-word value. Unlike
 *  `simpleExtent` an apostrophe is part of the word (`Sam's`), and the
 *  value is cut at whitespace, a control character, a comma, a semicolon, a
 *  bracket or a double quote. */
function nameFirstWordEnd(s: string, start: number): number {
  let i = start;
  while (i < s.length) {
    const c = s.charCodeAt(i);
    if (
      isWsCode(c) ||
      isControlCode(c) ||
      c === 0x2c || // ,
      c === 0x3b || // ;
      c === 0x29 || // )
      c === 0x5d || // ]
      c === 0x7b || // {
      c === 0x7d || // }
      c === 0x3e || // >
      c === 0x22 // "
    ) {
      break;
    }
    i++;
  }
  return start + trimSimpleTrailingBoundary(s.slice(start, i)).length;
}

/** Where an UNQUOTED value of several words ends (Rust `spaced_value_extent`):
 *  a device name behind `device_name`, a note title behind `title`, a file
 *  name behind `note`. Takes the first word and then up to
 *  `MAX_NAME_WORDS` more while each is plain name text and not prose
 *  (`nameJoinable`), and only from the same line. Prose, a new field, a
 *  mask, a bracket, a quote, a comma or a line break ends the value, and so
 *  does one that is already a complete file name (`Old Draft.md`). Trailing
 *  punctuation stays outside the span. With `"to-file-name"` the extra words
 *  count only when a user file name ends the run; otherwise the value is the
 *  first word alone.
 *
 *  In a value behind a name or title key, `Dr.`-style abbreviations and
 *  connector words (`Notes on therapy`) stay inside the name.
 *
 *  A mask an earlier pass left is the first word (`note=<redacted:note>
 *  Draft.md`), so a value that was once cut at its first space is taken
 *  whole on the next pass. After a mask only a word with a capital, or one in
 *  a script without case, continues a name: the prose after a value masked
 *  whole (`<addr> disconnected`) stays. */
function spacedValueExtent(s: string, start: number, join: Join): number {
  const mask = placeholderAt(s, start);
  let end = mask !== null ? start + mask : nameFirstWordEnd(s, start);
  const first = end;
  let joined = 0;
  const nextWord = (from: number): [number, number] | null => {
    let q = from;
    while (q < s.length && isSpace(s[q])) q++;
    if (q === from) return null;
    let rawEnd = q;
    while (rawEnd < s.length) {
      const c = s.charCodeAt(rawEnd);
      if (isWsCode(c) || isControlCode(c)) break;
      rawEnd++;
    }
    // A label (`peer_name:`) names the value after it; it is never part of
    // a name.
    if (s[rawEnd - 1] === ":") return null;
    // The word ends at its first delimiter, so a field glued to it
    // (`Device;note_title=…`) is not taken for part of the name.
    const wordEnd = nameFirstWordEnd(s, q);
    return wordEnd === q ? null : [q, wordEnd];
  };
  while (joined < MAX_NAME_WORDS && !hasFileExtension(s.slice(start, end))) {
    if (join === "words" && mask === null && s[end] === ".") {
      const head = s.slice(start, end);
      const last = head.slice(Math.max(head.lastIndexOf(" "), head.lastIndexOf("\t")) + 1);
      if (isAbbreviation(last) && nextWord(end + 1) !== null) end += 1;
    }
    const next = nextWord(end);
    if (next === null) break;
    const [q, wordEnd] = next;
    const word = s.slice(q, wordEnd);
    const core = nameJoinable(word);
    if (core !== null) {
      const mayBeAName = /(?!\p{Lowercase})\p{Alphabetic}/u.test(core);
      if (join === "words" && mask !== null && !mayBeAName) break;
      end = q + core.length;
      joined++;
      if (join === "to-file-name" && isUserFileName(core)) return end;
      continue;
    }
    let connector = false;
    if (
      join === "words" &&
      mask === null &&
      joined + 2 <= MAX_NAME_WORDS &&
      NAME_CONNECTORS.has(asciiLower(word))
    ) {
      const after = nextWord(wordEnd);
      connector = after !== null && nameJoinable(s.slice(after[0], after[1])) !== null;
    }
    if (!connector) break;
    end = wordEnd;
    joined++;
  }
  return join === "words" ? end : first;
}

/** Like `simpleExtent`, but a `[…]` / `{…}` group is taken whole and
 *  depth-aware: a LIST (`[fe80::1:5353, 10.0.0.3:1]`, `{10.0.0.3:1, …}`,
 *  `[[fe80::1]:5353, …]`) is ONE value, and a single bracketed socket
 *  address (`[fe80::1%13]:4000`) keeps its `:port`. */
function addrExtent(s: string, start: number, groups: GroupIndex): number {
  if (s[start] === "[" || s[start] === "{") {
    let end = groups.extent(start);
    if (end !== null) {
      if (s[start] === "[" && s[end] === ":") {
        let q = end + 1;
        while (q < s.length && s.charCodeAt(q) >= 0x30 && s.charCodeAt(q) <= 0x39) q++;
        end = q;
      }
      return end;
    }
  }
  return simpleExtent(s, start);
}

/** Span `[start, end)` of an identifying address inside a token; `next` is
 *  where scanning resumed: past a `/24`-style prefix length when one follows. */
interface IpSpan {
  start: number;
  end: number;
  next: number;
}

/** What matched at one start: the span to mask (`null` for loopback and
 *  unspecified addresses, which identify nothing), where the scan resumes,
 *  and where the address text itself ended. */
interface AddrHit {
  span: IpSpan | null;
  next: number;
  v4: boolean;
  textEnd: number;
}

const CH_COLON = 0x3a;
const CH_DOT = 0x2e;
const CH_PERCENT = 0x25;
const CH_SLASH = 0x2f;
const CH_BACKSLASH = 0x5c;
const CH_UNDERSCORE = 0x5f;
const CH_DASH = 0x2d;
const CH_OPEN_BRACKET = 0x5b;
const CH_CLOSE_BRACKET = 0x5d;
const CH_LT = 0x3c;

const isHexCode = (c: number): boolean =>
  (c >= 48 && c <= 57) || (c >= 65 && c <= 70) || (c >= 97 && c <= 102);
const isDigitCode = (c: number): boolean => c >= 48 && c <= 57;
const isAlnumCode = (c: number): boolean =>
  isDigitCode(c) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
const isHexLetterCode = (c: number): boolean => isHexCode(c) && !isDigitCode(c);
/** Zone id characters: an interface name or index (`eth0`, `13`, `Wi-Fi`). */
const isZoneCode = (c: number): boolean =>
  isAlnumCode(c) || c === CH_UNDERSCORE || c === CH_DASH || c === CH_DOT;

/** Longest text worth parsing as one address (IPv6 with a zone fits easily). */
const MAX_ADDR_LEN = 128;

/** Decimal digits at `i`, at most three. */
function digitRun(b: string, i: number): number {
  let n = 0;
  while (n < 3 && isDigitCode(b.charCodeAt(i + n))) n++;
  return n;
}

/** An IPv4 address at `i`: four decimal labels (`d{1,3}`, at most 255, no
 *  leading zero) that is not followed by `.` and a digit — a longer dotted
 *  number (`1.2.3.4.5`, `10.0.19041.3803`) is a version or build number.
 *  Its length, or -1. */
function ipv4Len(b: string, i: number): number {
  let p = i;
  for (let part = 0; part < 4; part++) {
    const d = digitRun(b, p);
    if (d === 0 || isHexLetterCode(b.charCodeAt(p + d)) || (d > 1 && b.charCodeAt(p) === 48)) {
      return -1;
    }
    let value = 0;
    for (let k = 0; k < d; k++) value = value * 10 + (b.charCodeAt(p + k) - 48);
    if (value > 255) return -1;
    p += d;
    if (part < 3) {
      if (b.charCodeAt(p) !== CH_DOT) return -1;
      p += 1;
    }
  }
  if (b.charCodeAt(p) === CH_DOT && isDigitCode(b.charCodeAt(p + 1))) return -1;
  return p - i;
}

/** Hex digits at `i`, at most five (so an over-long group is seen, not cut). */
function hexRun(b: string, i: number): number {
  let n = 0;
  while (n < 5 && isHexCode(b.charCodeAt(i + n))) n++;
  return n;
}

/** An IPv6 address text (no zone) at `i`: its length, or -1.
 *
 *  A real parse, the same grammar as Rust `std::net` (which the Rust twin is
 *  checked against by test): groups of 1–4 hex digits separated by `:`, at
 *  most one `::`, an optional trailing IPv4 (`::ffff:1.2.3.4`); exactly 8
 *  groups without `::`, at most 7 with it. The LONGEST valid prefix is taken,
 *  so in `1:2:3:4:5:6:7:8:9` the address ends after the eighth group and `:9`
 *  is left over. Work per start is bounded by the grammar (45 bytes at most).
 *
 *  An address with no decimal digit is not taken for one, so `abcd::ef`
 *  (valid hex!) is not masked and `dead::beef`-style text stays readable. */
function ipv6Len(b: string, i: number): number {
  let p = i;
  let dcolon = false;
  if (b.charCodeAt(p) === CH_COLON) {
    if (b.charCodeAt(p + 1) !== CH_COLON) return -1;
    dcolon = true;
    p += 2;
  }
  let groups = 0;
  let hasDigit = false;
  // Characters of separator in front of the next group: 1 for `:`, 2 for `::`.
  let sepLen = 0;
  for (;;) {
    // An IPv4 tail ends the address; it can only follow a `:`.
    if (p > i) {
      const len = ipv4Len(b, p);
      if (len !== -1) {
        groups += 2;
        p += len;
        hasDigit = true;
        break;
      }
    }
    const h = hexRun(b, p);
    if (h === 0 || h > 4) {
      // Nothing more follows a `::` (`::`, `fe80::`); any other gap is the
      // end of what could have been an address. A single `:` in front of the
      // gap is not part of it (`7::ffff:` is `7::ffff`).
      if (sepLen === 1) p -= 1;
      break;
    }
    groups += 1;
    for (let k = 0; k < h && !hasDigit; k++) {
      if (isDigitCode(b.charCodeAt(p + k))) hasDigit = true;
    }
    p += h;
    if (b.charCodeAt(p) !== CH_COLON) break;
    const cap = dcolon ? 7 : 8;
    if (b.charCodeAt(p + 1) === CH_COLON) {
      // A second `::`, or one after a full address, is not part of it.
      if (dcolon || groups === 8) break;
      dcolon = true;
      p += 2;
      sepLen = 2;
    } else {
      // Full: what follows the `:` is a port or other text.
      if (groups === cap) break;
      p += 1;
      sepLen = 1;
    }
  }
  const full = dcolon ? groups <= 7 : groups === 8;
  return full && hasDigit && p - i <= MAX_ADDR_LEN ? p - i : -1;
}

/** Loopback (`127.*`) and unspecified (`0.0.0.0`) addresses identify nothing. */
function identifyingV4(b: string, i: number, len: number): boolean {
  const text = b.slice(i, i + len);
  return text !== "0.0.0.0" && !text.startsWith("127.");
}

/** `::` and `::1` identify nothing. */
function identifyingV6(b: string, i: number, len: number): boolean {
  const text = b.slice(i, i + len);
  return text !== "::" && text !== "::1";
}

/** Length of a `/digits` prefix length at `slash`, or 0. It counts only at
 *  the end of the token or before a character that cannot continue a path or
 *  a word (`/24,` yes; `/2025-diary.md`, `/24/x`, `/10.0.0.6` no). */
function cidrLenAt(body: string, slash: number): number {
  if (body.charCodeAt(slash) !== CH_SLASH) return 0;
  let k = slash + 1;
  while (k < body.length && isDigitCode(body.charCodeAt(k))) k++;
  const digits = k - (slash + 1);
  const after = k < body.length ? body.charCodeAt(k) : -1;
  const continues =
    after !== -1 &&
    (isAlnumCode(after) ||
      after === CH_SLASH ||
      after === CH_BACKSLASH ||
      after === CH_UNDERSCORE ||
      after === CH_DASH ||
      after === CH_DOT);
  return digits === 0 || continues ? 0 : 1 + digits;
}

/** What follows an address text that ended at `end`: an optional `%zone`
 *  (IPv6), then an optional `:port` (any number of digits, value at most
 *  65535). The hit: the span to mask, and where the scan resumes (past a
 *  `/24`-style prefix length, when one follows). */
function addressHit(b: string, start: number, end: number, v6: boolean, identifying: boolean): AddrHit {
  const n = b.length;
  let e = end;
  if (v6 && b.charCodeAt(e) === CH_PERCENT) {
    let z = e + 1;
    while (z < n && isZoneCode(b.charCodeAt(z))) z++;
    // An empty zone, or one that starts with a character no zone id uses
    // (`fe80::1%`, `fe80::1%@home`), is not part of the address: it ends
    // before the `%` — and is still masked.
    if (z > e + 1) e = z;
  }
  const textEnd = e;
  let portEnd = e;
  if (b.charCodeAt(portEnd) === CH_COLON) {
    let d = 0;
    while (d < 20 && isDigitCode(b.charCodeAt(portEnd + 1 + d))) d++;
    let value = 0;
    let port = d > 0;
    for (let k = 0; k < d; k++) {
      value = value * 10 + (b.charCodeAt(portEnd + 1 + k) - 48);
      if (value > 65535) {
        // A "port" over 65535 is not one (`1.2.3.4:70000`): the address is
        // masked and the text stays.
        port = false;
        break;
      }
    }
    if (port) portEnd += 1 + d;
  }
  const next = portEnd + cidrLenAt(b, portEnd);
  return { span: identifying ? { start, end: portEnd, next } : null, next, v4: !v6, textEnd };
}

/** Inspect a maximal dot-separated decimal chain starting at `s` (`d+(.d+)*`).
 *  Handles long ambiguous numeric chains in O(n) so an IPv4 at the tail of
 *  `"1.".repeat(2000) + "10.0.0.5"` cannot slip past `ipv4Len` / `hostLabel`,
 *  while preserving genuine 5-label versions (`1.2.3.4.5`) and OIDs whose
 *  max consecutive valid-octet run is shorter than 4. Twin of Rust
 *  `numeric_chain_hit`. */
function numericChainHit(b: string, s: number, v4IsVersion: boolean): AddrHit | null {
  if (!isDigitCode(b.charCodeAt(s))) return null;
  let p = s;
  let labels = 0;
  let curValid = 0;
  let maxValid = 0;
  let firstLabelEnd = s;
  const n = b.length;
  for (;;) {
    const ls = p;
    while (p < n && isDigitCode(b.charCodeAt(p))) p++;
    const d = p - ls;
    if (d === 0) break;
    if (labels === 0) firstLabelEnd = p;
    labels += 1;
    const hexTrail = p < n && isHexLetterCode(b.charCodeAt(p));
    let validOctet = !hexTrail && d >= 1 && d <= 3 && !(d > 1 && b.charCodeAt(ls) === 48);
    if (validOctet) {
      let val = 0;
      for (let k = 0; k < d; k++) val = val * 10 + (b.charCodeAt(ls + k) - 48);
      if (val > 255) validOctet = false;
    }
    if (validOctet) {
      curValid += 1;
      if (curValid > maxValid) maxValid = curValid;
    } else {
      curValid = 0;
    }
    if (hexTrail) break;
    if (p < n && b.charCodeAt(p) === CH_DOT && p + 1 < n && isDigitCode(b.charCodeAt(p + 1))) {
      p += 1;
      continue;
    }
    break;
  }
  if (labels >= 6) {
    if (maxValid >= 4 && (labels >= 8 || (!v4IsVersion && !hasVersionSuffix(b, p)))) {
      return addressHit(b, s, p, false, true);
    }
    return { span: null, next: p, v4: true, textEnd: p };
  }
  // Avoid quadratic rescanning on a huge single non-octet numeric label
  // (`"9".repeat(500000) + ".10.0.0.5"`) while still letting `hostLabel`
  // fire on the segment after the dot.
  if (firstLabelEnd - s > 3) {
    return { span: null, next: firstLabelEnd, v4: false, textEnd: firstLabelEnd };
  }
  return null;
}

/** The address starting exactly at `s` as bare text (with an optional
 *  `%zone`, `:port` and `/digits` prefix length), or nothing. */
function bareAddrAt(b: string, s: number, v4IsVersion: boolean): AddrHit {
  let len = ipv6Len(b, s);
  if (len !== -1) {
    return addressHit(b, s, s + len, true, identifyingV6(b, s, len));
  }
  len = ipv4Len(b, s);
  if (len !== -1) {
    return addressHit(b, s, s + len, false, identifyingV4(b, s, len));
  }
  const chain = numericChainHit(b, s, v4IsVersion);
  if (chain !== null) return chain;
  return { span: null, next: s + 1, v4: false, textEnd: s };
}

/** A bracketed IPv6 (`[fe80::1%13]:4000`) starting at the `[` at `i`; null
 *  when it is not one (the caller then moves on by one character). */
function bracketedAddrAt(b: string, i: number): AddrHit | null {
  const n = b.length;
  const inner = i + 1;
  const len = ipv6Len(b, inner);
  if (len === -1) return null;
  let e = inner + len;
  if (b.charCodeAt(e) === CH_PERCENT) {
    let z = e + 1;
    while (z < n && isZoneCode(b.charCodeAt(z))) z++;
    if (z === e + 1) return null;
    e = z;
  }
  if (b.charCodeAt(e) !== CH_CLOSE_BRACKET) return null;
  return addressHit(b, i, e + 1, false, identifyingV6(b, inner, len));
}

/** Is the label that ends just before the dot at `dot` a host name rather
 *  than a version's number? It holds a letter (`a.`, `lib.`, `host2.`), or is
 *  a number too long for a version part (`1234.`), or is empty. */
function hostLabel(b: string, dot: number): boolean {
  let k = dot;
  while (k > 0 && isAlnumCode(b.charCodeAt(k - 1))) k--;
  const label = b.slice(k, dot);
  return label === "" || /[A-Za-z]/.test(label) || label.length > 3;
}

/** May an address start at `i`? At the start of a "word" — the token start,
 *  or after anything that is not a letter or digit (`:`, `.`, `%`, other
 *  punctuation) — or at the first digit after hex letters that open the word
 *  (`abc10.0.0.1`). After a dot only when the label in front of it is a host
 *  name, so a dotted number is never split from the inside (`1.2.3.4.5` is a
 *  version, not `1.` plus an address). */
function isCandidate(b: string, i: number): boolean {
  const c = b.charCodeAt(i);
  if (i === 0 || !isAlnumCode(b.charCodeAt(i - 1))) {
    if (i > 0 && b.charCodeAt(i - 1) === CH_DOT && !hostLabel(b, i - 1)) return false;
    return isHexCode(c) || c === CH_COLON;
  }
  if (!isDigitCode(c) || !isAlphaCode(b.charCodeAt(i - 1))) return false;
  let k = i - 1;
  while (k > 0 && isAlphaCode(b.charCodeAt(k - 1))) k--;
  return k === 0 || !isAlnumCode(b.charCodeAt(k - 1));
}

/** `1.2.3.4-rc1`, `1.2.3.4+build.7`: only genuine semver pre-release/build
 *  tags exempt a four-part number (`192.168.1.5-prod` stays masked). */
function hasVersionSuffix(b: string, textEnd: number): boolean {
  const c = b.charCodeAt(textEnd);
  if (c !== 45 && c !== 43) return false;
  let e = textEnd + 1;
  while (e < b.length && isAlphaCode(b.charCodeAt(e))) e++;
  if (e === textEnd + 1) return false;
  const tag = asciiLower(b.slice(textEnd + 1, e));
  return (
    tag === "rc" ||
    tag === "alpha" ||
    tag === "beta" ||
    tag === "dev" ||
    tag === "pre" ||
    tag === "nightly" ||
    tag === "snapshot" ||
    (c === 43 && tag === "build")
  );
}

/** Every identifying address in `b`, in order.
 *
 *  ONE left-to-right pass. At each place an address can start, the text is
 *  parsed once — work bounded by the address grammar itself (45 bytes, plus
 *  the zone and port) — and the scan resumes after what it found or tried.
 *  So the cost is linear in the token however long the runs of address-looking
 *  characters are. `raw` is `b` itself when it is the token as written (so
 *  our own masks are skipped as units), and null for a decoded view. */
function scanAddresses(b: string, raw: string | null, v4IsVersion: boolean): IpSpan[] {
  const spans: IpSpan[] = [];
  let v4Count = 0;
  const v4Candidates: Array<[number, number]> = [];
  const n = b.length;
  let i = 0;
  while (i < n) {
    const c = b.charCodeAt(i);
    if (c === CH_LT && raw !== null) {
      const len = placeholderAt(raw, i);
      if (len !== null) {
        i += len;
        continue;
      }
    }
    if (c === CH_OPEN_BRACKET) {
      const hit = bracketedAddrAt(b, i);
      if (hit) {
        if (hit.span) spans.push(hit.span);
        i = hit.next;
      } else {
        i += 1;
      }
      continue;
    }
    if (isCandidate(b, i)) {
      const hit = bareAddrAt(b, i, v4IsVersion);
      if (hit.v4) {
        v4Count += 1;
        if (hit.span !== null) {
          v4Candidates.push([spans.length, hit.textEnd]);
          spans.push(hit.span);
        }
      } else if (hit.span) {
        spans.push(hit.span);
      }
      i = hit.next;
      continue;
    }
    i += 1;
  }
  // Never exempt an IPv4 that carries a `:port`, is an 8+ label numeric
  // chain, or shares a token with another IPv4 (`version 192.168.1.5,10.0.0.9`
  // masks both addresses; genuine semver suffixes still exempt per-hit).
  const allowVersionLabel = v4IsVersion && v4Count === 1;
  const exempt = new Set<number>();
  for (const [idx, textEnd] of v4Candidates) {
    const sp = spans[idx];
    const hasPort = sp.end > textEnd;
    if (
      !hasPort &&
      !hasLongNumericChain(b, sp.start, textEnd) &&
      (allowVersionLabel || hasVersionSuffix(b, textEnd))
    ) {
      exempt.add(idx);
    }
  }
  return exempt.size === 0 ? spans : spans.filter((_, idx) => !exempt.has(idx));
}

function hexVal(c: number): number {
  if (c >= 48 && c <= 57) return c - 48;
  if (c >= 97 && c <= 102) return c - 87;
  if (c >= 65 && c <= 70) return c - 55;
  return -1;
}

/** `b` with every well-formed `%HH` decoded, again and again (up to four
 *  times: `%253A` is `%3A` is `:`), and for each unit of the result the
 *  offset where it starts in `b` (one entry more than there are units: the
 *  end). Null when nothing decodes. */
function decodedView(b: string): { view: string; starts: number[] } | null {
  let bytes = b;
  let starts: number[] = [];
  for (let k = 0; k <= b.length; k++) starts.push(k);
  let rounds = 0;
  while (rounds < 4) {
    const nextUnits: string[] = [];
    const nextStarts: number[] = [];
    let k = 0;
    while (k < bytes.length) {
      if (bytes.charCodeAt(k) === CH_PERCENT && k + 2 < bytes.length) {
        const h = hexVal(bytes.charCodeAt(k + 1));
        const l = hexVal(bytes.charCodeAt(k + 2));
        if (h !== -1 && l !== -1) {
          nextUnits.push(String.fromCharCode(h * 16 + l));
          nextStarts.push(starts[k]);
          k += 3;
          continue;
        }
      }
      nextUnits.push(bytes[k]);
      nextStarts.push(starts[k]);
      k += 1;
    }
    nextStarts.push(starts[bytes.length]);
    if (nextUnits.length === bytes.length) break; // nothing decoded this round
    bytes = nextUnits.join("");
    starts = nextStarts;
    rounds += 1;
  }
  return rounds > 0 ? { view: bytes, starts } : null;
}

/** Overlapping or touching spans become one. */
function mergeSpans(spans: IpSpan[]): IpSpan[] {
  spans.sort((a, b) => a.start - b.start || a.end - b.end);
  const out: IpSpan[] = [];
  for (const s of spans) {
    const cur = out[out.length - 1];
    if (cur && s.start <= cur.end) {
      cur.end = Math.max(cur.end, s.end);
      cur.next = Math.max(cur.next, s.next, cur.end);
    } else {
      out.push({ ...s });
    }
  }
  return out;
}

/** Every identifying IP address inside the whitespace-free token `body` —
 *  bare, `ip:port`, `[v6]:port`, with an optional `%zone`, or CIDR — in the
 *  text as written AND in the text with its percent-encoding decoded
 *  (`%2F192.168.1.5%3A4000` is `/192.168.1.5:4000`). Detection is by parsing,
 *  never by pattern, so `04:46:17`, `0.2.11`, `1.5s` and `a::b` are not
 *  addresses.
 *
 *  Policy: loopback and unspecified addresses stay readable. A four-part
 *  number is not masked when the token says it is a version (`v4IsVersion`)
 *  or it carries a pre-release / build suffix. */
function hasAsciiPrefixCi(s: string, prefix: string): boolean {
  return s.length >= prefix.length && asciiLower(s.slice(0, prefix.length)) === prefix;
}

function countNonEmptySplit(s: string, includeBackslash: boolean): number {
  let parts = 0;
  let inPart = false;
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === "/" || (includeBackslash && c === "\\")) {
      inPart = false;
    } else if (!inPart) {
      inPart = true;
      parts++;
    }
  }
  return parts;
}

/** True when percent-decoded text represents an identifiable local/share path
 *  rather than an ordinary `http(s)://` URL or a 1-segment `/ip:port` token
 *  (`%2F192.168.1.5%3A4000` stays `%2F<redacted:addr>`). Mirrors
 *  `encoded_looks_like_path` in diagnostics.rs. */
function encodedLooksLikePath(s: string): boolean {
  if (!s) return false;
  if (startsWindowsRoot(s) || hasAsciiPrefixCi(s, "file://") || hasAsciiPrefixCi(s, "smb://")) {
    return true;
  }
  if (hasAsciiPrefixCi(s, "http://") || hasAsciiPrefixCi(s, "https://")) return false;
  if (s.startsWith("/") || s.startsWith("~/") || s.startsWith("./") || s.startsWith("../")) {
    const parts = countNonEmptySplit(s, false);
    if (s.startsWith("//") && parts === 2) {
      const last = s.slice(s.lastIndexOf("/") + 1);
      let e = last.length;
      while (e > 0) {
        const c = last.charCodeAt(e - 1);
        if (isTrailingBoundaryCode(c) || c === 41 || c === 93 || c === 125) e--;
        else break;
      }
      return hasFileExtension(last.slice(0, e));
    }
    return parts >= 2;
  }
  if (s.startsWith("~\\") || s.startsWith(".\\") || s.startsWith("..\\")) {
    return countNonEmptySplit(s, true) >= 2;
  }
  if (backslashSeparated(s)) return true;
  if (s.includes("/")) {
    const parts = countNonEmptySplit(s, false);
    const lastIdx = s.lastIndexOf("/");
    const last = s.slice(lastIdx + 1);
    let e = last.length;
    while (e > 0) {
      const c = last.charCodeAt(e - 1);
      if (isTrailingBoundaryCode(c) || c === 41 || c === 93 || c === 125) e--;
      else break;
    }
    return parts >= 3 || (parts >= 2 && hasFileExtension(last.slice(0, e)));
  }
  return false;
}

function encodedPathSpan(view: string): [number, number] | null {
  const isWrap = (c: number): boolean =>
    c === 40 || // (
    c === 41 || // )
    c === 91 || // [
    c === 93 || // ]
    c === 123 || // {
    c === 125 || // }
    c === 34 || // "
    c === 39 || // '
    c === 44 || // ,
    c === 59 || // ;
    c === 33; // !
  let start = 0;
  while (start < view.length && isWrap(view.charCodeAt(start))) start++;
  let end = view.length;
  while (end > start && isWrap(view.charCodeAt(end - 1))) end--;
  if (start >= end) return null;
  const core = view.slice(start, end);
  if (hasAsciiPrefixCi(core, "http://") || hasAsciiPrefixCi(core, "https://")) return null;
  const eq = core.indexOf("=");
  if (eq !== -1) {
    const after = eq + 1;
    if (after < core.length && encodedLooksLikePath(core.slice(after))) {
      return [start + after, end];
    }
    return null;
  }
  return encodedLooksLikePath(core) ? [start, end] : null;
}

/** Detect sensitive fields, paths, and secret spans inside the bounded
 *  percent-decoded view and map ONLY their spans back to original `body`
 *  offsets via `starts`. Never emits decoded text. */
function encodedRedactionSpans(
  bodyLen: number,
  view: string,
  starts: number[],
): Array<{ start: number; end: number; kind: FieldKind }> {
  const groups = new GroupIndex(view);
  const quotes = new QuoteIndex(view);
  const out: Array<{ start: number; end: number; kind: FieldKind }> = [];
  const coveredFields: Array<[number, number]> = [];
  const pushMapped = (ds: number, de: number, kind: FieldKind): void => {
    const os = starts[ds];
    const oe = starts[de];
    if (os !== undefined && oe !== undefined && os < oe && oe <= bodyLen) {
      out.push({ start: os, end: oe, kind });
    }
  };

  // Pass A: sensitive `key=value` / `key: value` / `"key":"value"`.
  let i = 0;
  while (i < view.length) {
    const mask = placeholderAt(view, i);
    if (mask !== null) {
      i += mask;
      continue;
    }
    if (!(i > 0 && isIdentChar(view[i - 1]))) {
      const f = fieldValueSpan(view, i, groups, quotes);
      if (f) {
        if (placeholderAt(view, f.start) === f.end - f.start) {
          i = f.start;
          continue;
        }
        const value = view.slice(f.start, f.end);
        if (!isBenignValue(value, f.kind)) {
          const afterClose = f.quoted ? view.charCodeAt(f.end + 1) : -1;
          const keepQuotes =
            f.quoted &&
            afterClose >= 0 &&
            (isAlnumCode(afterClose) || afterClose === CH_UNDERSCORE);
          const vs = f.start - (f.quoted && !keepQuotes ? 1 : 0);
          const ve = f.end + (f.quoted && !keepQuotes ? 1 : 0);
          pushMapped(vs, ve, f.kind);
          coveredFields.push([vs, ve]);
        }
        i = f.end + (f.quoted ? 1 : 0);
        continue;
      }
    }
    i++;
  }

  // Pass B: standalone percent-encoded path (not overlapping a sensitive field).
  const coveredPaths: Array<[number, number]> = [];
  const pathSpan = encodedPathSpan(view);
  if (pathSpan) {
    const [ps, pe] = pathSpan;
    if (!coveredFields.some(([cs, ce]) => ps < ce && cs < pe)) {
      pushMapped(ps, pe, "path");
      coveredPaths.push([ps, pe]);
    }
  }

  // Pass C: encoded API-key prefixes and secret blobs outside masked paths.
  for (const [ss, se] of secretSpans(view)) {
    if (!coveredPaths.some(([ps, pe]) => ss < pe && ps < se)) {
      pushMapped(ss, se, "secret");
    }
  }
  return out;
}

function ipSpansInTokenWithDecoded(
  body: string,
  v4IsVersion: boolean,
  decoded: { view: string; starts: number[] } | null,
): IpSpan[] {
  const spans = scanAddresses(body, body, v4IsVersion);
  if (decoded) {
    const at = (k: number): number => decoded.starts[k];
    for (const s of scanAddresses(decoded.view, null, v4IsVersion)) {
      spans.push({ start: at(s.start), end: at(s.end), next: at(s.next) });
    }
  }
  return mergeSpans(spans);
}

/** Match table for `[…]` / `{…}` groups of ONE bracket type over a whole
 *  text, built in a single O(n) pass so every lookup is O(1). Twin of
 *  `GroupTable` in Rust.
 *
 *  The scan is a deterministic walk over nodes (index, inside-a-string): a
 *  quote flips the state, a backslash inside a string skips the next char,
 *  and only outside a string does an open bracket count +1 and a close
 *  bracket -1. Each node has one successor, so they form a forest. `r[n]` is
 *  the first later node on n's walk whose depth is one LOWER than n's, which
 *  is "the depth got back to where it was". A group opened at `start` ends
 *  where the walk from (start + 1, outside) first drops back. A line break
 *  is an ordinary character: a value or list that continues on the next line
 *  is still one group. When nothing closes it, `r` is `fail`.
 *
 *  Memory is one `Int32` per index and state. An earlier version also kept a
 *  depth array it never read. */
function buildGroupTable(s: string, open: string, close: string): Int32Array {
  const n = s.length;
  const fail = 2 * (n + 1); // the walk ended without a close
  const r = new Int32Array(fail + 1).fill(fail);
  for (let i = n - 1; i >= 0; i--) {
    const c = s[i];
    for (let st = 0; st < 2; st++) {
      let succ: number;
      let delta = 0;
      if (c === "\\" && st === 1) succ = i + 2 <= n ? (i + 2) * 2 + 1 : fail;
      else if (c === '"') succ = (i + 1) * 2 + (1 - st);
      else if (st === 0 && c === open) {
        succ = (i + 1) * 2;
        delta = 1;
      } else if (st === 0 && c === close) {
        succ = (i + 1) * 2;
        delta = -1;
      } else succ = (i + 1) * 2 + st;
      const id = i * 2 + st;
      r[id] = succ === fail ? fail : delta === -1 ? succ : delta === 0 ? r[succ] : r[r[succ]];
    }
  }
  return r;
}

/** Lazily built group tables for one text (see `buildGroupTable`). */
class GroupIndex {
  private square: Int32Array | null = null;
  private curly: Int32Array | null = null;
  constructor(private readonly s: string) {}

  /** End of a bracketed group (`[…]` / `{…}`) starting at `start`; `null`
   *  when it never closes, not even on a later line. A list of note names
   *  behind a field (`"spellings":["A.md","B.md"]`, which is how a logged
   *  details object arrives) is ONE private value: cut at its first quote and
   *  the names survive. A line break is an ordinary character: a list that
   *  continues on the next line is still one group. Any size of closed group
   *  is matched; total work per text is linear. */
  extent(start: number): number | null {
    const open = this.s[start];
    if (open !== "[" && open !== "{") return null;
    let table: Int32Array;
    if (open === "[") table = this.square ??= buildGroupTable(this.s, "[", "]");
    else table = this.curly ??= buildGroupTable(this.s, "{", "}");
    const w = table[(start + 1) * 2];
    return w === 2 * (this.s.length + 1) ? null : w >> 1;
  }
}

/** The first whitespace-delimited word of `s` at or after `from`. */
function firstWord(s: string, from: number): string {
  let e = from;
  while (e < s.length && !isWsCode(s.charCodeAt(e))) e++;
  return s.slice(from, e);
}

function hasQuotedPathRoot(t: string): boolean {
  if (startsWindowsRoot(t)) return true;
  if (t.startsWith("/") && t.length > 1 && !isWsCode(t.charCodeAt(1))) return true;
  return (
    t.startsWith("~/") ||
    t.startsWith("~\\") ||
    t.startsWith("./") ||
    t.startsWith(".\\") ||
    t.startsWith("../") ||
    t.startsWith("..\\")
  );
}

function countNonEmptyParts(w: string, sep: string): number {
  let parts = 0;
  let inPart = false;
  for (let i = 0; i < w.length; i++) {
    if (w[i] === sep) {
      inPart = false;
    } else if (!inPart) {
      inPart = true;
      parts++;
    }
  }
  return parts;
}

function trimQuotedPathTail(w: string): string {
  let e = w.length;
  while (e > 0 && w.charCodeAt(e - 1) === 0x5c) e--;
  while (e > 0) {
    const c = w.charCodeAt(e - 1);
    if (isTrailingBoundaryCode(c) || c === 41 || c === 93 || c === 125) e--;
    else break;
  }
  return w.slice(0, e);
}

/** A quoted string that is itself a path: mirrors `quoted_looks_like_path` in
 *  diagnostics.rs (strong path root at any word count, short `<= 4`-word
 *  paths, or longer relative paths whose first word has `>= 3` segments, or
 *  that end with a file extension without wrapping a nested JSON-escaped
 *  quote). Longer quoted prose with a stray `/` stays readable except for
 *  Pass 2's single-token `a/b` rule. */
function quotedLooksLikePath(content: string): boolean {
  if (hasQuotedPathRoot(content)) return true;
  let words = 0;
  let firstTwo = false;
  let firstThree = false;
  let anyTwo = false;
  let anyBs = false;
  let last = "";
  let i = 0;
  const n = content.length;
  while (i < n) {
    while (i < n && isWsCode(content.charCodeAt(i))) i++;
    if (i >= n) break;
    const start = i;
    while (i < n && !isWsCode(content.charCodeAt(i))) i++;
    const w = content.slice(start, i);
    words++;
    const slashParts = w.includes("/") ? countNonEmptyParts(w, "/") : 0;
    const bsParts = w.includes("\\") && !w.includes('"') ? countNonEmptyParts(w, "\\") : 0;
    const two = slashParts >= 2 || bsParts >= 2;
    const three = slashParts >= 3 || bsParts >= 3;
    if (words === 1) {
      firstTwo = two;
      firstThree = three;
    }
    if (two) anyTwo = true;
    if (bsParts >= 2) anyBs = true;
    last = w;
  }
  const lastHasExt = hasFileExtension(trimQuotedPathTail(last));
  const hasNestedEscaped = content.includes('\\"');
  if (!looksLikePath(content)) {
    // Also catch relative backslash paths holding a plural possessive
    // apostrophe (e.g. `Notes\Users' Very Long Secret Draft One.md`).
    return anyBs && lastHasExt && (!hasNestedEscaped || firstTwo);
  }
  return (
    words <= 4 ||
    firstThree ||
    (firstTwo && lastHasExt) ||
    (anyTwo && lastHasExt && !hasNestedEscaped)
  );
}

/** True when `b[start..end)` has at least 8 dot-separated parts (so even a
 *  `version ` word does not exempt an abnormally long numeric chain). */
function hasLongNumericChain(b: string, start: number, end: number): boolean {
  let dots = 0;
  for (let k = start; k < end; k++) {
    if (b.charCodeAt(k) === CH_DOT && ++dots >= 7) return true;
  }
  return false;
}

const AUTH_HEADER_KEYS: ReadonlySet<string> = new Set([
  "authorization",
  "proxy_authorization",
  "auth_header",
]);

const AUTH_SCHEMES: ReadonlySet<string> = new Set([
  "bearer",
  "basic",
  "digest",
  "token",
  "oauth",
  "apikey",
  "negotiate",
  "ntlm",
  "aws4-hmac-sha256",
]);

const AUTH_PARAMS: ReadonlySet<string> = new Set([
  "username",
  "realm",
  "nonce",
  "uri",
  "response",
  "cnonce",
  "qop",
  "nc",
  "opaque",
  "algorithm",
  "charset",
  "userhash",
  "credential",
  "signedheaders",
  "signature",
  "scope",
  "key",
  "apikey",
  "token",
]);

function isAuthParamPrefix(s: string, pos: number): boolean {
  let e = pos;
  while (e < s.length && isIdentChar(s[e])) e++;
  if (e === pos || s[e] !== "=") return false;
  return AUTH_PARAMS.has(asciiLower(s.slice(pos, e)));
}

function isAuthGlueCode(c: number): boolean {
  return (
    (c >= 48 && c <= 57) ||
    (c >= 65 && c <= 90) ||
    (c >= 97 && c <= 122) ||
    c === 60 ||
    c === 95 ||
    c === 45
  );
}

/** Strip surrounding quotes, JSON-escaped `\"...\"`, and placeholder prefixes
 *  from an auth-header token, reporting whether at least one placeholder was
 *  peeled. Mirrors `strip_auth_token_wrappers` in diagnostics.rs. */
function stripAuthTokenWrappers(raw: string): { text: string; sawMask: boolean } {
  let t = raw.replace(/[,;]+$/, "");
  let sawMask = false;
  while (t.length > 0) {
    const mask = placeholderAt(t, 0);
    if (mask !== null) {
      t = t.slice(mask);
      sawMask = true;
      continue;
    }
    if (t.length >= 4 && t.startsWith('\\"') && t.endsWith('\\"')) {
      t = t.slice(2, t.length - 2);
      continue;
    }
    if (
      t.length >= 2 &&
      ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith("'") && t.endsWith("'")))
    ) {
      t = t.slice(1, t.length - 1);
      continue;
    }
    if (t.startsWith('\\"')) {
      const inner = t.slice(2);
      const m = placeholderAt(inner, 0);
      if (m !== null && inner.startsWith('\\"', m)) {
        t = inner.slice(m + 2);
        sawMask = true;
        continue;
      }
    }
    const q0 = t[0];
    if (q0 === '"' || q0 === "'") {
      const inner = t.slice(1);
      const m = placeholderAt(inner, 0);
      if (m !== null && inner[m] === q0) {
        t = inner.slice(m + 1);
        sawMask = true;
        continue;
      }
    }
    break;
  }
  return { text: t, sawMask };
}

function startsAuthSchemeOrParam(s: string, pos: number, quotes: QuoteIndex): boolean {
  if (pos >= s.length) return false;
  if (isAuthParamPrefix(s, pos)) return true;
  const tok = consumeAuthToken(s, pos, quotes);
  if (tok.end <= pos) return false;
  const { text } = stripAuthTokenWrappers(tok.raw);
  return AUTH_SCHEMES.has(asciiLower(text));
}

/** Consume one auth-header token/credential starting at `pos`: handles
 *  JSON-escaped `\"...\"`, plain quoted `"..."` / `'...'`, embedded quotes
 *  (`tok"note="Secret"`), and placeholders (extending if glued to more text). */
function consumeAuthToken(s: string, pos: number, quotes: QuoteIndex): { end: number; lonePlaceholder: boolean; raw: string } {
  const n = s.length;
  const mask = placeholderAt(s, pos);
  if (mask !== null) {
    const after = pos + mask;
    if (after >= n) return { end: after, lonePlaceholder: true, raw: "" };
    const nc = s.charCodeAt(after);
    if (
      isWsCode(nc) ||
      isControlCode(nc) ||
      isSimpleTrailingBoundaryCode(nc) ||
      nc === 44 ||
      nc === 59 ||
      nc === 41 ||
      nc === 93 ||
      nc === 125 ||
      nc === 0x2014 ||
      nc === 0x2013
    ) {
      return { end: after, lonePlaceholder: true, raw: "" };
    }
  }
  let j = pos;
  if (s.startsWith('\\"', pos)) {
    j = pos + 2;
    let fellThrough = false;
    while (j < n) {
      const c = s.charCodeAt(j);
      if (c === 10 || c === 13 || isControlCode(c)) return { end: j, lonePlaceholder: false, raw: s.slice(pos, j) };
      if (c === 0x5c && s[j + 1] === '"') {
        const end = j + 2;
        if (end >= n || !isAuthGlueCode(s.charCodeAt(end))) {
          return { end, lonePlaceholder: false, raw: s.slice(pos, end) };
        }
        j = end;
        fellThrough = true;
        break;
      }
      j += c === 0x5c ? 2 : 1;
    }
    if (!fellThrough) return { end: n, lonePlaceholder: false, raw: s.slice(pos, n) };
  } else {
    const ch = s[pos];
    if (ch === '"' || ch === "'") {
      const close = quotes.onLine(pos);
      const end = close !== null ? close + 1 : quotes.lineEnd(pos);
      return { end, lonePlaceholder: false, raw: s.slice(pos, end) };
    }
  }
  while (j < n) {
    const c = s.charCodeAt(j);
    if (isWsCode(c) || isControlCode(c)) break;
    if (s.startsWith('\\"', j)) {
      j += 2;
      let closedGlued = false;
      while (j < n) {
        const ic = s.charCodeAt(j);
        if (ic === 10 || ic === 13 || isControlCode(ic)) return { end: j, lonePlaceholder: false, raw: s.slice(pos, j) };
        if (ic === 0x5c && s[j + 1] === '"') {
          const end = j + 2;
          if (end >= n || !isAuthGlueCode(s.charCodeAt(end))) {
            return { end, lonePlaceholder: false, raw: s.slice(pos, end) };
          }
          j = end;
          closedGlued = true;
          break;
        }
        j += ic === 0x5c ? 2 : 1;
      }
      if (!closedGlued) return { end: n, lonePlaceholder: false, raw: s.slice(pos, n) };
      continue;
    }
    if (c === 34 || c === 39) {
      const close = quotes.onLine(j);
      j = close !== null ? close + 1 : quotes.lineEnd(j);
      continue;
    }
    if (c === 41 || c === 93 || c === 125) break;
    j++;
  }
  while (j > pos && isSimpleTrailingBoundaryCode(s.charCodeAt(j - 1))) j--;
  return { end: j, lonePlaceholder: false, raw: s.slice(pos, j) };
}

/** Consume an HTTP Authorization header value starting at `p`, handling
 *  `Bearer`, `Basic`, `Digest` multi-param lists, `AWS4-HMAC-SHA256`, chained
 *  schemes, JSON-escaped quotes, embedded quotes, and placeholder-prefix traps. */
function consumeAuthValue(s: string, p: number, quotes: QuoteIndex): number {
  const n = s.length;
  let cur = p;
  let afterScheme = false;
  let inParamList = false;
  let end = p;
  for (let steps = 0; steps < 64 && cur < n; steps++) {
    const tok = consumeAuthToken(s, cur, quotes);
    if (tok.end <= cur) break;
    end = tok.end;
    const hadDelim = tok.raw.endsWith(",") || tok.raw.endsWith(";");
    let q = tok.end;
    while (q < n && isSpace(s[q])) q++;
    let sawDelim = hadDelim;
    if (q < n && (s[q] === "," || s[q] === ";")) {
      sawDelim = true;
      q++;
      while (q < n && isSpace(s[q])) q++;
    }
    const canPeek = q > tok.end && q < n && s[q] !== "\n" && s[q] !== "\r" && !isControlCode(s.charCodeAt(q));
    const nextIsAuth = canPeek && startsAuthSchemeOrParam(s, q, quotes);
    const { text: inner, sawMask } = stripAuthTokenWrappers(tok.raw);
    const stripped = asciiLower(inner);
    const isMaskOnly = tok.lonePlaceholder || (sawMask && stripped === "");
    if (isMaskOnly && afterScheme && !inParamList && !nextIsAuth) break;
    const isScheme = AUTH_SCHEMES.has(stripped);
    if (isScheme) {
      afterScheme = true;
      if (stripped === "digest" || stripped === "aws4-hmac-sha256") inParamList = true;
    } else if (isAuthParamPrefix(s, cur)) {
      inParamList = true;
      afterScheme = false;
    } else {
      afterScheme = false;
    }
    if (!canPeek) break;
    if (
      afterScheme ||
      isAuthParamPrefix(s, q) ||
      (inParamList && sawDelim) ||
      (isMaskOnly && nextIsAuth)
    ) {
      cur = q;
      continue;
    }
    break;
  }
  return end;
}

const ALWAYS_MASKED_SPACED_COLON: ReadonlySet<string> = new Set([
  "note_id",
  "noteid",
  "note_title",
  "note_name",
  "doc_id",
  "docid",
  "old_title",
  "new_title",
  "source_note",
  "target_note",
  "filename",
  "file_name",
  "roost_name",
  "vault_name",
  "folder_name",
  "dir_name",
  "directory_name",
]);
const SPACED_COLON_SUFFIX = [
  ...NOTE_SUFFIX,
  "_filename", "_file_name", "_folder_name", "_dir_name", "_directory_name",
];

/** The VALUE of a sensitive field whose key starts at `i`
 *  (`key=value`, `key: value`, `"key":"value"`). `start..end` is the value;
 *  with `quoted` the quotes on both sides of it go too. `groups` and `quotes`
 *  are the caller's match tables for `s`. */
function fieldValueSpan(
  s: string,
  i: number,
  groups: GroupIndex,
  quotes: QuoteIndex,
): FieldValue | null {
  let p = i;
  const keyQuote = s[p] === '"' || s[p] === "'" ? s[p] : null;
  if (keyQuote) p++;
  const keyStart = p;
  while (p < s.length && isIdentChar(s[p])) p++;
  if (p === keyStart) return null;
  const rawKey = s.slice(keyStart, p);
  const normKey = normalizeKey(rawKey);
  const kind = fieldKind(rawKey);
  if (!kind) return null;
  const isAuthHeader = AUTH_HEADER_KEYS.has(normKey);
  if (keyQuote) {
    if (s[p] !== keyQuote) return null;
    p++;
  }
  while (isSpace(s[p] ?? "")) p++;
  const sep = s[p];
  if (sep === undefined) return null;
  const after = s[p + 1];
  if ((sep === "=" && after === "=") || (sep === ":" && after === ":")) return null;
  if (sep !== "=" && sep !== ":") return null;
  p++;
  let spaced = false;
  while (isSpace(s[p] ?? "")) {
    p++;
    spaced = true;
  }
  if (s.startsWith("Some(", p)) p += 5;
  const c = s[p];
  if (c === undefined) return null;
  if (c === '"' || c === "'") {
    // The quote may close on a later line (a multi-line value). If it never
    // closes, the entry was cut off: the value is whatever follows, so all of
    // it is replaced — opening quote included.
    const close = quotes.onLine(p) ?? quotes.anywhere(p);
    if (close !== null) {
      // `Authorization: "Bearer" short123`, `"<secret:redacted>"Bearer short123`,
      // or `"<secret:redacted>" Bearer short123`.
      if (isAuthHeader) {
        const innerRaw = s.slice(p + 1, close);
        const { text: innerStripped, sawMask: innerSawMask } = stripAuthTokenWrappers(innerRaw);
        const innerScheme = asciiLower(innerStripped);
        const innerIsMask = innerSawMask && innerStripped === "";
        if (AUTH_SCHEMES.has(innerScheme)) {
          let q = close + 1;
          while (q < s.length && isSpace(s[q])) q++;
          if (q > close + 1 && q < s.length && s[q] !== "\n" && s[q] !== "\r" && !isControlCode(s.charCodeAt(q))) {
            const ext = consumeAuthValue(s, q, quotes);
            if (ext > q) return { start: p, end: ext, kind, quoted: false };
          }
        } else if (innerIsMask) {
          let q = close + 1;
          let spacedAfter = false;
          while (q < s.length && isSpace(s[q])) {
            q++;
            spacedAfter = true;
          }
          const cont = spacedAfter
            ? startsAuthSchemeOrParam(s, q, quotes)
            : q < s.length &&
              !isWsCode(s.charCodeAt(q)) &&
              !isControlCode(s.charCodeAt(q)) &&
              !isSimpleTrailingBoundaryCode(s.charCodeAt(q)) &&
              !",;)]}\"'—–".includes(s[q]);
          if (cont) {
            const ext = consumeAuthValue(s, q, quotes);
            if (ext > q) return { start: p, end: ext, kind, quoted: false };
          }
        }
      }
      return { start: p + 1, end: close, kind, quoted: true };
    }
    return { start: p, end: s.length, kind, quoted: false };
  }
  if (c === "\n" || c === "\r") return null;
  if (sep === ":" && spaced) {
    // `title: Foo` reads like prose: only an unmistakable secret, address,
    // structured id/filename/roost key, or path is taken.
    const word = firstWord(s, p);
    const pathShaped = startsWindowsRoot(word) || looksLikePath(word);
    if (
      !(
        kind === "secret" ||
        kind === "addr" ||
        ALWAYS_MASKED_SPACED_COLON.has(normKey) ||
        endsWithAny(normKey, SPACED_COLON_SUFFIX) ||
        (kind === "path" && pathShaped)
      )
    ) {
      return null;
    }
  }
  const mask = placeholderAt(s, p);
  if (mask !== null) {
    const afterMask = p + mask;
    if (
      afterMask >= s.length ||
      isWsCode(s.charCodeAt(afterMask)) ||
      isControlCode(s.charCodeAt(afterMask)) ||
      isSimpleTrailingBoundaryCode(s.charCodeAt(afterMask)) ||
      ",;)]}>\"'—–".includes(s[afterMask])
    ) {
      if (isAuthHeader) {
        let q = afterMask;
        while (q < s.length && isSpace(s[q])) q++;
        const gluedQuote = q === afterMask && q < s.length && (s[q] === '"' || s[q] === "'");
        if ((q > afterMask || gluedQuote) && startsAuthSchemeOrParam(s, q, quotes)) {
          const ext = consumeAuthValue(s, p, quotes);
          return { start: p, end: Math.max(afterMask, ext), kind, quoted: false };
        }
      }
      // A value of several words an earlier pass cut at its first space: the
      // words after the mask are still its value.
      const join = valueJoin(normKey, kind);
      const end = join === null ? afterMask : spacedValueExtent(s, p, join);
      return { start: p, end: Math.max(afterMask, end), kind, quoted: false };
    }
    const ext = isAuthHeader ? consumeAuthValue(s, p, quotes) : simpleExtent(s, afterMask);
    return { start: p, end: Math.max(afterMask, ext), kind, quoted: false };
  }
  const windows = startsWindowsRoot(s, p);
  const group = (c === "[" || c === "{") && !windows;
  let end: number;
  if (group) {
    const closed = groups.extent(p);
    if (closed === null) {
      // Never closed — a cut-off entry, or a list that runs on: nothing
      // after it may stay readable.
      end = s.length;
    } else {
      // Closed: the whole group is one value; an address keeps its `:port`.
      end = kind === "addr" ? addrExtent(s, p, groups) : closed;
    }
  } else if (kind === "path") {
    end = pathExtent(s, p);
  } else if (windows) {
    end = pathExtent(s, p);
  } else if (kind === "addr" && isNameKey(normKey)) {
    end = spacedValueExtent(s, p, "words");
  } else if (kind === "addr") {
    end = addrExtent(s, p, groups);
  } else if (kind === "secret") {
    const first = simpleExtent(s, p);
    const firstLower = asciiLower(s.slice(p, first));
    const headerScheme =
      isAuthHeader ||
      firstLower === "bearer" ||
      firstLower === "basic" ||
      firstLower === "digest" ||
      firstLower === "oauth" ||
      firstLower === "negotiate" ||
      firstLower === "ntlm" ||
      firstLower === "apikey" ||
      firstLower === "aws4-hmac-sha256";
    end = headerScheme ? consumeAuthValue(s, p, quotes) : first;
  } else if (kind === "note") {
    // A note title or name is personal text that may run over several words;
    // the next field or prose ends it. An id takes the words only when a
    // file name ends them.
    const join = valueJoin(normKey, kind);
    end = join === null ? simpleExtent(s, p) : spacedValueExtent(s, p, join);
  } else {
    end = simpleExtent(s, p);
  }
  return end > p ? { start: p, end, kind, quoted: false } : null;
}

/** Values that carry no private content: flags, nulls, counts, our masks.
 *  Keeps `has_pin=true`, `pin_len=6` and `note=3` readable. */
function isBenignValue(v: string, kind: FieldKind): boolean {
  const t = trimWs(v);
  return (
    t === "" ||
    PLACEHOLDER.test(t) ||
    ["true", "false", "none", "null", "nil", "redacted", "unknown"].includes(asciiLower(t)) ||
    (kind !== "secret" && /^\d+$/.test(t))
  );
}

/** Byte length of an unquoted Windows path (`C:\…`, `\\server\…`, `\\?\…`)
 *  starting at `i` and not glued to the end of a word. */
function windowsPathLen(s: string, i: number): number | null {
  const prev = i > 0 ? s[i - 1] : "";
  if (i > 0 && (/[A-Za-z0-9]/.test(prev) || prev === "_" || prev === "\\")) return null;
  if (!startsWindowsRoot(s, i)) return null;
  const len = pathExtent(s, i) - i;
  return len > 2 ? len : null;
}

/** Pass 1: field-aware redaction. A value that is not benign becomes
 *  `<redacted:kind>`; text that holds nothing sensitive is returned as is. */
function redactValues(input: string): string {
  const groups = new GroupIndex(input);
  const quotes = new QuoteIndex(input);
  let out = "";
  let copied = 0;
  let i = 0;
  while (i < input.length) {
    // 0. Our own mask: never look inside it (idempotence).
    const mask = placeholderAt(input, i);
    if (mask !== null) {
      i += mask;
      continue;
    }
    // 1. A sensitive `key=value` / `key: "value"` / `"key":"value"`.
    if (!(i > 0 && isIdentChar(input[i - 1]))) {
      const f = fieldValueSpan(input, i, groups, quotes);
      // Only skip when the placeholder spans the ENTIRE value (HIGH-1): a
      // placeholder prefix like `pin="<secret:redacted> real"` must be masked.
      const wholePlaceholder =
        f !== null && placeholderAt(input, f.start) === f.end - f.start;
      if (f && !wholePlaceholder) {
        const value = input.slice(f.start, f.end);
        if (!isBenignValue(value, f.kind)) {
          // A quoted value is replaced together with BOTH of its quotes —
          // unless the closing quote is glued directly to an identifier char
          // (e.g. `pin="x"next=1` or an unclosed quote colliding with `"A.md"`),
          // in which case keeping the quotes prevents pass 2 from merging the
          // tail onto the placeholder (idempotence, `rand-079`).
          const afterClose = f.quoted ? input.charCodeAt(f.end + 1) : -1;
          const keepQuotes =
            f.quoted &&
            afterClose >= 0 &&
            (isAlnumCode(afterClose) || afterClose === CH_UNDERSCORE);
          const valueStart = f.start - (f.quoted && !keepQuotes ? 1 : 0);
          out += input.slice(copied, valueStart) + `<redacted:${f.kind}>`;
          copied = f.end + (f.quoted && !keepQuotes ? 1 : 0);
        }
        i = f.end + (f.quoted ? 1 : 0);
        continue;
      }
      if (f) {
        i = f.start;
        continue;
      }
    }
    // 2. A quoted string: mask it whole when it is a path, otherwise scan
    //    its contents (a path or secret can sit inside prose). A quote that
    //    never closes on this line opens a string that runs to the end of the
    //    line (`"Team Notes/My` is still a path).
    const c = input[i];
    if ((c === '"' || c === "'") && !(i > 0 && /[A-Za-z0-9]/.test(input[i - 1]))) {
      const close = quotes.onLine(i);
      const end = close ?? quotes.lineEnd(i);
      if (close !== null || end > i + 1) {
        const content = input.slice(i + 1, end);
        if (quotedLooksLikePath(content)) {
          // Preserve the `\` of a closing JSON-escaped quote
          // (`\"/home/.../One.md\"` -> `\"<redacted:path>\"`).
          let maskEnd = end;
          if (
            close !== null &&
            i > 0 &&
            input.charCodeAt(i - 1) === 0x5c &&
            end > i + 1 &&
            input.charCodeAt(end - 1) === 0x5c
          ) {
            let backslashes = 0;
            let k = end;
            while (k > i + 1 && input.charCodeAt(k - 1) === 0x5c) {
              backslashes++;
              k--;
            }
            if (backslashes % 2 === 1) maskEnd = end - 1;
          }
          out += input.slice(copied, i + 1) + "<redacted:path>";
          copied = maskEnd;
        } else {
          const inner = redactValues(content);
          if (inner !== content) {
            out += input.slice(copied, i + 1) + inner;
            copied = end;
          }
        }
        i = end + (close !== null ? 1 : 0);
        continue;
      }
    }
    // 3. A bare Windows path (may hold spaces).
    const len = windowsPathLen(input, i);
    if (len !== null) {
      out += input.slice(copied, i) + "<redacted:path>";
      copied = i + len;
      i += len;
      continue;
    }
    i++;
  }
  return out + input.slice(copied);
}

/** Pass 2: whitespace-delimited tokens. Per token, in this order: a path
 *  (the whole token, and the words after it that are its last segment), the
 *  addresses in it, the secret-shaped runs in it. Twin of `redact_tokens_tracked`
 *  in Rust, token for token. */
function redactTokensTracked(input: string): [string, boolean] {
  const toks = splitTokens(input);
  let out = "";
  let prevBody = "";
  let exposed = false;
  let i = 0;
  while (i < toks.length) {
    if (toks[i][0] === "") {
      out += toks[i][1];
      i++;
      continue;
    }
    const r = redactToken(toks, i, prevBody);
    out += r[0];
    exposed = exposed || r[2];
    prevBody = toks[r[1] - 1][0];
    i = r[1];
  }
  return [out, exposed];
}

/** If `body` contains `=` or `:` immediately followed by an unclosed quote
 *  (e.g. `10.0.0.5/24note="My` glued after an identifier/digit), return that
 *  quote char so Pass 2 consumes through its closing quote on the line. */
function unclosedFieldQuoteInToken(body: string): string | null {
  let open: string | null = null;
  for (let i = 0; i < body.length; i++) {
    const c = body[i];
    if (open !== null) {
      if (c === "\\" && i + 1 < body.length) {
        i += 1;
        continue;
      }
      if (c === open) open = null;
    } else if ((c === '"' || c === "'") && i > 0 && (body[i - 1] === "=" || body[i - 1] === ":")) {
      open = c;
    }
  }
  return open;
}

function consumeToClosingQuoteOnLine(
  toks: Array<[string, string]>,
  i: number,
  quote: string,
): { tail: string; last: number } {
  let last = i;
  let tail = "";
  while (last + 1 < toks.length) {
    if (toks[last][1].includes("\n") || toks[last][1].includes("\r")) break;
    last += 1;
    const w = toks[last][0];
    let closed = -1;
    for (let k = 0; k < w.length; k++) {
      if (w[k] === "\\" && k + 1 < w.length) {
        k += 1;
        continue;
      }
      if (w[k] === quote) {
        closed = k;
        break;
      }
    }
    if (closed !== -1) {
      tail = w.slice(closed + 1);
      break;
    }
  }
  return { tail, last };
}

type TokenSpan = { start: number; end: number; kind: FieldKind };

/** The IP, secret and percent-decoded matches of one token, overlaps merged,
 *  in ONE pass so no match hides a co-located one (HIGH-2, D05). Overlap
 *  priority: secret > note > path > addr (Rust `merge_token_spans`). */
function mergeTokenSpans(
  body: string,
  addresses: IpSpan[],
  decoded: ReturnType<typeof decodedView>,
): TokenSpan[] {
  const secrets = secretSpans(body);
  const encoded = decoded ? encodedRedactionSpans(body.length, decoded.view, decoded.starts) : [];
  const merged: TokenSpan[] = [];
  if (addresses.length === 0 && secrets.length === 0 && encoded.length === 0) return merged;
  const kindPrio = (k: FieldKind): number =>
    k === "secret" ? 3 : k === "note" ? 2 : k === "path" ? 1 : 0;
  const tagged: TokenSpan[] = [];
  for (const sp of addresses) tagged.push({ start: sp.start, end: sp.end, kind: "addr" });
  for (const [start, end] of secrets) tagged.push({ start, end, kind: "secret" });
  for (const sp of encoded) tagged.push(sp);
  tagged.sort((a, b) => a.start - b.start || kindPrio(b.kind) - kindPrio(a.kind) || a.end - b.end);
  for (const sp of tagged) {
    const cur = merged[merged.length - 1];
    if (cur && sp.start <= cur.end) {
      cur.end = Math.max(cur.end, sp.end);
      if (kindPrio(sp.kind) > kindPrio(cur.kind)) cur.kind = sp.kind;
    } else {
      merged.push({ ...sp });
    }
  }
  return merged;
}

/** `mergeTokenSpans` for a token read on its own. */
function identifyingSpans(body: string, isVersion: boolean): TokenSpan[] {
  const decoded = body.indexOf("%") !== -1 ? decodedView(body) : null;
  return mergeTokenSpans(body, ipSpansInTokenWithDecoded(body, isVersion, decoded), decoded);
}

/** One token, and the words it takes with it: what to write instead, the
 *  index of the first token after it, and whether a replacement ended
 *  immediately before an identifier byte (excluding `.`) or quote. */
function redactToken(
  toks: Array<[string, string]>,
  i: number,
  prevBody: string,
): [string, number, boolean] {
  const [body, ws] = toks[i];
  const decoded = body.indexOf("%") !== -1 ? decodedView(body) : null;
  let isVersion = v4IsAVersion(body, prevBody);
  if (
    isVersion &&
    (body.endsWith(",") || body.endsWith(";")) &&
    !ws.includes("\n") &&
    !ws.includes("\r") &&
    i + 1 < toks.length
  ) {
    const nextBody = toks[i + 1][0];
    if (
      nextBody.length > 0 &&
      !v4IsAVersion(nextBody, "") &&
      scanAddresses(nextBody, nextBody, false).length > 0
    ) {
      isVersion = false;
    }
  }
  const spans = ipSpansInTokenWithDecoded(body, isVersion, decoded);
  // `192.168.1.0/24` has a slash but is a network, not a path: judge
  // path-ness with each CIDR address (and its prefix length) folded to one
  // plain word.
  const probe = foldCidr(body, spans);
  if (looksLikePath(probe)) {
    const unclosedQ = unclosedFieldQuoteInToken(body);
    if (unclosedQ !== null) {
      const q = consumeToClosingQuoteOnLine(toks, i, unclosedQ);
      const redTail = q.tail ? redactDiagnosticTextUncapped(q.tail) : "";
      return [`<redacted:path>${redTail}${toks[q.last][1]}`, q.last + 1, false];
    }
    // A token that is a path is ONE path. The words after it may be its last
    // segment (`/home/me/My Diary.md`): they go with it.
    const j = joinTrailingWords(toks, i, probe);
    return [`<redacted:path>${j.tail}${toks[j.last][1]}`, j.last + 1, false];
  }
  const merged = mergeTokenSpans(body, spans, decoded);
  const exposes = (end: number, text: string = body): boolean => {
    if (end >= text.length) return false;
    const c = text.charCodeAt(end);
    return isAlnumCode(c) || c === CH_UNDERSCORE || c === CH_DASH || c === 34 || c === 39;
  };
  // A file name with no directory in front of it (`Diary.md`,
  // `Holiday Photo.jpg`), with the plain words that may be the start of its
  // name: ONE private name, whatever quotes or brackets sit around it. What
  // precedes the name in this token keeps its own masks (an address in front
  // of it is never left for a later pass).
  const run = fileNameRun(toks, i);
  if (run !== null) {
    let s = "";
    let last = 0;
    let exposed = false;
    for (const sp of merged) {
      if (sp.start >= run.start) break;
      s += body.slice(last, sp.start);
      const end = Math.min(sp.end, run.start);
      s += `<redacted:${sp.kind}>`;
      exposed = exposed || exposes(end);
      last = end;
    }
    s += `${body.slice(last, run.start)}<redacted:note>`;
    // What follows the name keeps its own masks, in whichever token the name
    // ends: nothing is copied through unread.
    const tail = toks[run.last][0];
    const tailSpans =
      run.last === i ? merged : identifyingSpans(tail, v4IsAVersion(tail, toks[run.last - 1][0]));
    let at = run.end;
    for (const sp of tailSpans) {
      if (sp.end <= run.end) continue;
      const from = Math.max(sp.start, at);
      s += `${tail.slice(at, from)}<redacted:${sp.kind}>`;
      exposed = exposed || exposes(sp.end, tail);
      at = sp.end;
    }
    s += tail.slice(at);
    return [s + toks[run.last][1], run.last + 1, exposed];
  }
  if (merged.length > 0) {
    let s = "";
    let last = 0;
    let exposed = false;
    for (const sp of merged) {
      s += `${body.slice(last, sp.start)}<redacted:${sp.kind}>`;
      exposed = exposed || exposes(sp.end);
      last = sp.end;
    }
    return [s + body.slice(last) + ws, i + 1, exposed];
  }
  // `Bearer <key>` / `Basic <b64>`: the word before a token says what it is.
  const prevLower = asciiLower(prevBody);
  if (prevLower === "bearer" || prevLower === "basic") {
    let a = 0;
    let b = body.length;
    while (b > a && ",;.:)]}>".includes(body[b - 1])) b -= 1;
    if (b - a >= 2 && (body[a] === '"' || body[a] === "'") && body[b - 1] === body[a]) {
      a += 1;
      b -= 1;
    }
    const core = body.slice(a, b);
    const hasKeyShape = core.length >= 8 || /[0-9_./+=-]/.test(core);
    if (core.length > 0 && hasKeyShape && /^[A-Za-z0-9_./+=-]+$/.test(core)) {
      return [`${body.slice(0, a)}<redacted:secret>${body.slice(b)}${ws}`, i + 1, false];
    }
  }
  return [body + ws, i + 1, false];
}

/** `192.168.1.0/24` is a network, not a path: the token with each CIDR
 *  address and its prefix length folded to one plain word, for the path test. */
function foldCidr(body: string, spans: IpSpan[]): string {
  if (!spans.some((s) => s.next > s.end)) return body;
  let p = "";
  let last = 0;
  for (const s of spans) {
    if (s.next <= s.end) continue;
    p += `${body.slice(last, s.start)}x`;
    last = s.next;
  }
  return p + body.slice(last);
}

/** The words after the path token `i` that are its last segment: the
 *  punctuation after the last one, and the index of the last token taken.
 *  Stops at a file name (`hasFileExtension`), at the third word, at a new
 *  field, a mask, a bracket or a prose word.
 *
 *  Two-segment `/` tokens (`and/or`, `read/write`) only take a word that is
 *  clearly a file name; anything with a `\`, a leading `/`, `.`/`..`/`~` or
 *  three segments takes any word that is not prose (`/home/me/My Roost`). */
function joinTrailingWords(
  toks: Array<[string, string]>,
  i: number,
  probe: string,
): { tail: string; last: number } {
  const parts = probe.split("/").filter((p) => p !== "").length;
  const strong =
    probe.includes("\\") ||
    probe.startsWith("/") ||
    probe.startsWith("./") ||
    probe.startsWith("../") ||
    probe.startsWith("~/") ||
    parts >= 3;
  let tail = "";
  let last = i;
  let lastSegment = probe.split(/[\\/]/).pop() ?? "";
  while (
    last - i < MAX_JOINED_WORDS &&
    last + 1 < toks.length &&
    !hasFileExtension(lastSegment)
  ) {
    const word = toks[last + 1][0];
    const core = joinable(word);
    if (core === null) break;
    if (!strong && !hasFileExtension(core)) break;
    tail = word.slice(core.length);
    lastSegment = core;
    last += 1;
  }
  return { tail, last };
}

/** Extensions of the files a user writes or keeps: notes and text, documents,
 *  images, audio and video (the formats the app saves, plus the usual ones).
 *  A word ending in one of them is a private file name even with no
 *  directory in front of it (`Diary.md`, `Holiday Photo.jpg`). Program,
 *  config and data files (`Cargo.toml`, `package.json`, `crash.log`) and host
 *  names (`relay.example.net`) are not in this list and stay readable.
 *  Same list as Rust. */
const USER_FILE_EXTENSIONS: ReadonlySet<string> = new Set([
  "md", "markdown", "txt", "canvas", "rtf", "odt",
  "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "epub",
  "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "heic", "heif", "avif", "tif", "tiff",
  "mp3", "wav", "m4a", "aac", "ogg", "opus", "flac", "webm", "mp4", "m4v", "mov", "mkv", "avi",
]);

/** `name.ext` where `ext` is one of `USER_FILE_EXTENSIONS`, in any case. */
function isUserFileName(core: string): boolean {
  const dot = core.lastIndexOf(".");
  if (dot <= 0) return false;
  const ext = core.slice(dot + 1);
  return /^[a-z0-9]+$/i.test(ext) && USER_FILE_EXTENSIONS.has(asciiLower(ext));
}

/** Field and path punctuation a bare file name does not cross. */
const NAME_DELIMITERS = "=:,;|\"`*\u201c\u201d<>{}/\\";

const isNameDelimiter = (c: string): boolean => NAME_DELIMITERS.includes(c);

/** `name.ext#place`: a link to a place in a user file (`Diary.md#Heading`). */
function isAnchoredFile(value: string): boolean {
  for (let at = value.indexOf("#"); at !== -1; at = value.indexOf("#", at + 1)) {
    // An extension is short: the dot is looked for only that far back, so a
    // run of `#` stays linear.
    // `[Diary.md](#intro)`: the bracket before the `#` is not the name's.
    let end = at;
    while (end > 0 && "()[]".includes(value[end - 1])) end--;
    if (value.slice(Math.max(0, end - 9), end).includes(".") && isUserFileName(value.slice(0, end))) {
      return true;
    }
  }
  return false;
}

/** Does `text` hold a user file name anywhere: a `.`, one of the extensions,
 *  then no letter or digit? */
function holdsFileName(text: string): boolean {
  const run = /[A-Za-z0-9]*/y;
  for (let dot = text.indexOf(".", 1); dot !== -1; dot = text.indexOf(".", dot + 1)) {
    run.lastIndex = dot + 1;
    const ext = run.exec(text)?.[0] ?? "";
    if (USER_FILE_EXTENSIONS.has(asciiLower(ext))) return true;
  }
  return false;
}

/** A user file name, or a link to a place in one. */
const isFileReference = (value: string): boolean => isUserFileName(value) || isAnchoredFile(value);

/** The length of `segment` up to the end of the user file name it ends with,
 *  reading from its END: closing quotes, brackets and sentence punctuation
 *  after the name are not part of it. Whatever stands before the extension
 *  (`What?`, `Diary (old)`, an emoji) is. */
function fileNameEnd(segment: string): number | null {
  // No extension ends in one of these, so they are all set aside at once and
  // the name is tested once: a long run of them stays linear.
  const trimmed = (from: number): number => {
    let end = from;
    while (end > 0) {
      const c = segment.charCodeAt(end - 1);
      // ( ) [ ] ' ? - …
      if (!(isTrailingBoundaryCode(c) || "()[]'?-\u2026".includes(segment[end - 1]))) {
        break;
      }
      end -= 1;
    }
    return end;
  };
  let end = trimmed(segment.length);
  // `Diary.md's size`: a possessive is not part of the name.
  const tail = segment.slice(Math.max(0, end - 2), end);
  if (tail === "'s" || tail === "\u2019s") end = trimmed(end - 2);
  return isFileReference(segment.slice(0, end)) ? end : null;
}

/** From the start of the first delimited segment of `token` that ends in a
 *  user file name to the end of the last such name (Rust `file_span`). */
function fileSpan(token: string): [number, number] | null {
  let first = -1;
  let end = 0;
  let at = 0;
  for (let i = 0; i <= token.length; i++) {
    if (i < token.length && !isNameDelimiter(token[i])) continue;
    const len = fileNameEnd(token.slice(at, i));
    if (len !== null) {
      if (first === -1) first = at;
      end = at + len;
    }
    at = i + 1;
  }
  return first === -1 ? null : [first, end];
}

/** Where the name begins in `value` (which ends at its extension): after the
 *  last bracket that wraps it, then after any opening quote. A bracket pair
 *  that closes before the extension belongs to the name (`Diary (old).md`);
 *  one that closes after it, or not at all, wraps it (`open(Diary.md)`). */
function nameCut(value: string): number {
  const dotAt = value.lastIndexOf(".");
  const dot = dotAt === -1 ? value.length : dotAt;
  const open: number[] = [];
  let cut = 0;
  for (let i = 0; i < dot; i++) {
    const c = value[i];
    if (c === "(" || c === "[") open.push(i);
    else if ((c === ")" || c === "]") && open.pop() === undefined) cut = i + 1;
  }
  if (open.length > 0) cut = Math.max(cut, open[open.length - 1] + 1);
  while (cut < value.length && "'\u2018\u2019 \t".includes(value[cut])) cut++;
  return cut;
}

/** `nameCut`, with two exceptions. A cut never leaves a file name in front of
 *  it (`(Diary.md),(Other.md)` is masked from the start). And where the cut
 *  would leave only an extension (`Co).pdf`, from `Invoice (Acme and Co).pdf`)
 *  the bracket is the name's own; a bare extension in brackets or quotes
 *  (`(.md)`) has no name and is left alone. */
function nameStart(value: string): number {
  const cut = nameCut(value);
  if (holdsFileName(value.slice(0, cut))) return 0;
  if (isFileReference(value.slice(cut))) return cut;
  const stem = value.slice(0, Math.max(0, value.lastIndexOf(".")));
  return /[^()[\]'\u2018\u2019 \t]/.test(stem) ? 0 : cut;
}

/** A word that can be part of a file name written before the word with the
 *  extension: name text, brackets and symbols — not prose, a version, a host
 *  name or anything delimited (Rust `is_name_part`). */
function isNamePart(word: string): boolean {
  const isWrap = (c: string): boolean => "()[]'\u2018\u2019".includes(c);
  let a = 0;
  let b = word.length;
  while (a < b && isWrap(word[a])) a++;
  while (b > a && isWrap(word[b - 1])) b--;
  const bare = word.slice(a, b);
  // A dot between two letters or digits: `0.2.11`, `relay.example.net`.
  if (word === "" || /[A-Za-z0-9]\.[A-Za-z0-9]/.test(bare) || isStopWord(bare)) return false;
  for (let i = 0; i < word.length; ) {
    const cp = word.codePointAt(i)!;
    const width = cp > 0xffff ? 2 : 1;
    const c = word.slice(i, i + width);
    const ok =
      isNameCodePoint(cp) ||
      "()[]\u2018".includes(c) ||
      !(cp < 0x80 || isWsCode(cp) || isControlCode(cp) || isTrailingBoundaryCode(cp) || isNameDelimiter(c));
    if (!ok) return false;
    i += width;
  }
  return true;
}

/** May a name start after `prefix` inside a token? A path or a URL never
 *  introduces a bare file name, so no path material may sit in front of one:
 *  a separator (`/a.md`, `C:\Diary.md`) or an encoded one, however many times
 *  it was encoded (`%2Fhome%2Fdemo.md`, `%252F…`), stays with the path rules.
 *  Anything else (`reloadTabFromDisk(`, `files=[`, `x=`) may. */
function opensName(prefix: string): boolean {
  // A backslash before a quote is the escape of a JSON or debug string
  // (`\"Diary.md\"`), not a path separator.
  if (prefix.includes("/") || /\\(?!["'])/.test(prefix)) return false;
  const pair = (at: number, want: string): boolean =>
    asciiLower(prefix.slice(at, at + 2)) === want;
  for (let at = prefix.indexOf("%"); at !== -1; at = prefix.indexOf("%", at + 1)) {
    // `%25` is an encoded `%`: step over each round of encoding.
    let j = at + 1;
    while (pair(j, "25")) j += 2;
    if (pair(j, "2f") || pair(j, "5c")) return false;
  }
  return true;
}

/** The words from token `i` that end in a user file name with no directory
 *  in front of it, when there are such words. */
interface FileNameRun {
  /** Where the name begins in its first token; what precedes it stays. */
  start: number;
  /** Where the name ends in its last token; what follows it stays. */
  end: number;
  /** The last token taken. */
  last: number;
}

/** The words from token `i` that end in a user file name with no directory
 *  in front of it (Rust `file_name_run`). Up to `MAX_JOINED_WORDS` words may
 *  follow the first, each a name part (`isNamePart`), and only on the same
 *  line. Null when no file name is in reach.
 *
 *  Free text cannot say where a spaced name begins: a name longer than that,
 *  or with a prose word in it (`Letter to Mum.md`), keeps its first words.
 *  Producers pass names as structured fields, which are masked whole. */
function fileNameRun(toks: Array<[string, string]>, i: number): FileNameRun | null {
  const body = toks[i][0];
  const span = fileSpan(body);
  if (span !== null) {
    const [from, end] = span;
    const start = from + nameStart(body.slice(from, end));
    const value = body.slice(start, end);
    if (!isFileReference(value) || !opensName(body.slice(0, start)) || !opensName(value)) return null;
    return { start, end, last: i };
  }
  // The first word of a name written in several: the rest of its token,
  // after any field punctuation.
  let start = body.length;
  while (start > 0 && !isNameDelimiter(body[start - 1])) start--;
  const first = body.slice(start);
  if (!isNamePart(first)) return null;
  let value = first;
  let last = i;
  while (last - i < MAX_JOINED_WORDS && last + 1 < toks.length) {
    if (toks[last][1].includes("\n") || toks[last][1].includes("\r")) return null;
    const word = toks[last + 1][0];
    last += 1;
    value += " ";
    const found = fileSpan(word);
    if (found === null) {
      if (!isNamePart(word)) return null;
      value += word;
      continue;
    }
    // The name may not start in the middle of a later token, and a word that
    // is quoted or bracketed by itself is a name of its own. Text after the
    // name, other than a possessive, means this word is not simply its end;
    // addresses and secrets there are masked by the caller.
    const [wordStart, wordEnd] = found;
    const file = word.slice(0, wordEnd);
    const wrapped = file !== "" && "(['\u2018".includes(file[0]) && nameCut(file) > 0;
    const rest = word.slice(wordEnd).replace(/^[)\]]*(?:['\u2019]s)?/, "");
    const more = /\p{Alphabetic}/u.test(rest);
    if (wordStart !== 0 || wrapped || more) return null;
    value += file;
    const cut = nameStart(value);
    if (cut >= first.length) return null;
    if (!opensName(body.slice(0, start + cut)) || !opensName(value.slice(cut))) return null;
    return { start: start + cut, end: wordEnd, last };
  }
  return null;
}

/** Words that say the four-part number after them is a version. Kept short
 *  on purpose — `version`, `ver`, `v`, `release`, and any identifier ending
 *  in `version` (`app_version`). Anything else is ambiguous, and ambiguous
 *  is an address. Same list as Rust. */
function isVersionWord(w: string): boolean {
  const lower = asciiLower(w);
  return (
    lower === "version" ||
    lower === "ver" ||
    lower === "v" ||
    lower === "release" ||
    lower.endsWith("version")
  );
}

/** A word without the punctuation around it (`(version:` -> `version`),
 *  using O(trim) index loops with no backtracking regex. */
function bareWord(w: string): string {
  const isEdge = (c: string): boolean => "()[],;:\"'{}".includes(c);
  let a = 0;
  let b = w.length;
  while (a < b && isEdge(w[a])) a++;
  while (b > a && isEdge(w[b - 1])) b--;
  return w.slice(a, b);
}

/** Does the token, or the one before it, say that a four-part number in it
 *  is a version? `v1.2.3.4` (NOT `v2_peer=1.2.3.4`), `version=1.2.3.4`,
 *  `"version":"1.2.3.4"`, and `version 1.2.3.4`. Rejects array/list shapes
 *  starting with `[` (`version ["192.168.1.5", "10.0.0.9"]`, `version=[...]`). */
function v4IsAVersion(body: string, prevBody: string): boolean {
  if (body.length > 0 && body.charCodeAt(0) === CH_OPEN_BRACKET) return false;
  if (body.length >= 2 && (body[0] === "v" || body[0] === "V") && isDigitCode(body.charCodeAt(1))) {
    let k = 1;
    while (k < body.length && isDigitCode(body.charCodeAt(k))) k++;
    if (body.charCodeAt(k) === CH_DOT) return true;
  }
  const quote = body[0] === '"' || body[0] === "'";
  let p = quote ? 1 : 0;
  const keyStart = p;
  while (p < body.length && isIdentChar(body[p])) p++;
  const keyEnd = p;
  if (keyEnd > keyStart) {
    if (quote && body[p] === body[0]) p++;
    if (body[p] === "=" || body[p] === ":") {
      if (body.charCodeAt(p + 1) === CH_OPEN_BRACKET) return false;
      return isVersionWord(body.slice(keyStart, keyEnd));
    }
  }
  return isVersionWord(bareWord(prevBody));
}

/** S-01: secret-shaped ranges inside one token — the same rule as Rust
 *  `secret_spans` (the two sides used to differ: a regex here matched inside
 *  a token and across whitespace, the backend only took whole tokens).
 *  - a known key prefix at the start of a word, with at least
 *    `MIN_SECRET_TAIL` key characters after it. Case-insensitive.
 *  - a run of at least `MIN_BLOB_LEN` characters of key material with no
 *    separator: 32+ of `[A-Za-z0-9_+/-]` are almost never prose.
 *  Conservative on purpose: false negatives are preferred over mangling
 *  innocent text. */
const SECRET_PREFIXES = [
  "sk-",
  "sk_live_",
  "sk_test_",
  "rk_live_",
  "ya29.",
  "aiza",
  "ghp_",
  "gho_",
  "github_pat_",
  "xoxb-",
  "xoxp-",
];

/** Key material that must follow a known prefix before it counts as a key. */
const MIN_SECRET_TAIL = 12;

/** Shortest unbroken run of key material that is treated as a secret. */
const MIN_BLOB_LEN = 32;

const isWordCode = (c: number): boolean => isAlnumCode(c) || c === 0x5f;
const isKeyCode = (c: number): boolean =>
  isAlnumCode(c) || c === 0x5f || c === 0x2e || c === 0x2f || c === 0x2b || c === 0x3d || c === 0x2d;
const isBlobCode = (c: number): boolean =>
  isAlnumCode(c) || c === 0x5f || c === 0x2b || c === 0x2f || c === 0x2d;

function secretSpans(body: string): Array<[number, number]> {
  const n = body.length;
  const lower = asciiLower(body);
  const spans: Array<[number, number]> = [];
  for (const prefix of SECRET_PREFIXES) {
    const first = prefix.charCodeAt(0);
    let at = 0;
    while (at < n) {
      // At the start of a word only (`task-ant-…` is not a key).
      if (
        lower.charCodeAt(at) !== first ||
        !lower.startsWith(prefix, at) ||
        (at > 0 && isWordCode(body.charCodeAt(at - 1)))
      ) {
        at += 1;
        continue;
      }
      const tail = at + prefix.length;
      let end = tail;
      while (end < n && isKeyCode(body.charCodeAt(end))) end++;
      if (end - tail >= MIN_SECRET_TAIL) {
        spans.push([at, end]);
      }
      // Advance past the whole contiguous `isKeyCode` span (MEDIUM-2: avoids
      // O(n²) rescanning on repeated prefixes like `"sk-".repeat(2700)`).
      at = Math.max(at + 1, end);
    }
  }
  let k = 0;
  while (k < n) {
    if (!isBlobCode(body.charCodeAt(k))) {
      k++;
      continue;
    }
    const start = k;
    while (k < n && isBlobCode(body.charCodeAt(k))) k++;
    let end = k;
    while (end < n && end - k < 2 && body.charCodeAt(end) === 0x3d) end++;
    if (end - start >= MIN_BLOB_LEN) spans.push([start, end]);
    k = end;
  }
  spans.sort((x, y) => x[0] - y[0] || x[1] - y[1]);
  const out: Array<[number, number]> = [];
  for (const [start, end] of spans) {
    const cur = out[out.length - 1];
    if (cur && start <= cur[1]) cur[1] = Math.max(cur[1], end);
    else out.push([start, end]);
  }
  return out;
}

/** Render, bound, and redact ONE frontend log entry as a complete unit (never
 *  splitting multiline details across the 8 KiB entry cap). Redacts `scope`
 *  too (twin of Rust `entry.target`) and sanitizes header control newlines. */
function renderBoundedLogEntry(entry: LogEntry): string {
  const ts =
    typeof entry.ts === "number" && Number.isFinite(entry.ts)
      ? (() => {
          try {
            return new Date(entry.ts).toISOString();
          } catch {
            return "invalid-ts";
          }
        })()
      : "invalid-ts";
  const level = String(entry.level).replace(/[\r\n]/g, " ").slice(0, 16).toUpperCase().padEnd(5);
  const rawScope = entry.scope.replace(/[\r\n]/g, " ");
  let scope = "[omitted-scope]";
  if (rawScope.length <= MAX_SCOPE_BYTES && utf8ByteLength(rawScope) <= MAX_SCOPE_BYTES) {
    const redScope = redactDiagnosticTextUncapped(rawScope);
    if (redScope.length <= MAX_SCOPE_BYTES && utf8ByteLength(redScope) <= MAX_SCOPE_BYTES) {
      scope = redScope;
    }
  }
  const head = `${ts} ${level} ${scope}: `;

  if (entry.message.length > MAX_ENTRY_BYTES) {
    return `${head}${omittedOverLimitText()}`;
  }
  const msgBytes = utf8ByteLength(entry.message);
  if (msgBytes > MAX_ENTRY_BYTES) {
    return `${head}${omittedText(msgBytes)}`;
  }
  if (entry.details === undefined) {
    return `${head}${redactSingleEntry(entry.message)}`;
  }
  const remaining = MAX_ENTRY_BYTES - msgBytes - DETAILS_SEP_BYTES;
  if (remaining < 0) {
    return `${head}${omittedText(msgBytes + DETAILS_SEP_BYTES)}`;
  }
  const det = safeSerializeDetails(entry.details, remaining);
  if (det.omitted) {
    const isStringOrError = typeof entry.details === "string" || isPlainErrorInstance(entry.details);
    return `${head}${
      det.exact && isStringOrError
        ? omittedText(msgBytes + DETAILS_SEP_BYTES + det.bytes)
        : omittedOverLimitText()
    }`;
  }
  const body = `${entry.message}${DETAILS_SEP}${det.text}`;
  return `${head}${redactSingleEntry(body)}`;
}

interface LaunchInput {
  endpoint: string;
  headline: string;
  userDescription: string;
  appVersion: string;
  os: string;
}

/** Open the user's configured channel. Returns the channel kind so the
 *  modal can show "Email opened — paste from clipboard" vs. "Browser
 *  opened — paste from clipboard". */
function launchSupportEndpoint(input: LaunchInput): "mailto" | "browser" | null {
  const subject = `Corvux bug report${
    input.appVersion ? ` [v${input.appVersion}` : ""
  }${input.os ? `, ${input.os}` : ""}${input.appVersion ? "]" : ""}`;
  // Email body is intentionally short — full payload goes through the
  // clipboard, not URL params. Some mail clients truncate at 2 KB.
  const shortBody = [
    `# ${input.headline}`,
    "",
    input.userDescription.trim() || "_(no description provided)_",
    "",
    "---",
    "Diagnostic report copied to clipboard — paste below this line.",
  ].join("\n");

  if (/^mailto:/i.test(input.endpoint)) {
    const sep = input.endpoint.includes("?") ? "&" : "?";
    const url = `${input.endpoint}${sep}subject=${encodeURIComponent(
      subject,
    )}&body=${encodeURIComponent(shortBody)}`;
    safeOpen(url);
    return "mailto";
  }

  if (/^https?:\/\//i.test(input.endpoint)) {
    // GitHub issue templates accept ?title=&body= so we pass them through
    // (the 8 KB GitHub URL cap is well above the short body). Generic
    // URLs ignore unknown query params, so this is safe to send blindly.
    const sep = input.endpoint.includes("?") ? "&" : "?";
    const url = `${input.endpoint}${sep}title=${encodeURIComponent(
      subject,
    )}&body=${encodeURIComponent(shortBody)}`;
    safeOpen(url);
    return "browser";
  }

  // Unrecognised scheme — don't try to launch anything.
  return null;
}

function safeOpen(url: string) {
  try {
    window.open(url, "_blank", "noopener,noreferrer");
  } catch (e) {
    log.warn("bug-report", "failed to open support endpoint", e);
  }
}

export const bugReportStore = createRoot(createBugReportStore);
