/**
 * Size limits and safe value bounding shared by the frontend logger and the
 * bug-report builder.
 *
 * Mirrors the Rust side (`src-tauri/src/diagnostics.rs`): the same per-entry
 * and section limits and the same stand-in text, so a report says the same
 * thing whichever side left an entry out — and the two redactors can be
 * compared output for output by the differential tests.
 *
 * An entry over the limit is left out WHOLE, never cut: a cut can split a
 * quoted value or a bracketed list and leave its tail readable.
 */

/** Longest UTF-8 byte length for a frontend scope / Rust module target. */
export const MAX_SCOPE_BYTES = 256;

/** Longest free text kept for ONE diagnostic log entry, in UTF-8 bytes
 *  (counting message + details separator + details together). */
export const MAX_ENTRY_BYTES = 8 * 1024;

/** Maximum bytes for a single bounded section (e.g. crash excerpt). Mirrors
 *  Rust `SECTION_BUDGET_BYTES`. */
export const SECTION_BUDGET_BYTES = 64 * 1024;

/** Combined UTF-8 byte budget for ALL auto-generated diagnostics together in
 *  one bug-report payload (crash excerpt, backend report, frontend log
 *  section, headings, fences, separators and omission notices). The user's
 *  own headline and description stay separate and intact. */
export const REPORT_BUDGET_BYTES = 256 * 1024;

/** Separator placed between a frontend log entry's message and details. */
export const DETAILS_SEP = " — ";
export const DETAILS_SEP_BYTES = 5; // " " (1) + U+2014 (3) + " " (1)

/** The stand-in for text left out for size. It names the size — a length is
 *  not private — and nothing of the text itself. Byte for byte the same as
 *  Rust `omitted_text`. */
export function omittedText(bytes: number): string {
  return `[omitted: ${bytes} bytes, over the 8 KiB log-entry limit]`;
}

/** Stand-in when non-string object details stopped early at the byte limit. */
export function omittedOverLimitText(): string {
  return `[omitted: >${MAX_ENTRY_BYTES} bytes, over the 8 KiB log-entry limit]`;
}

/** UTF-8 byte length of `s`, without encoding it. A lone surrogate counts as
 *  the replacement character it would be written as (three bytes). */
export function utf8ByteLength(s: string): number {
  let bytes = 0;
  const n = s.length;
  for (let i = 0; i < n; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) bytes += 1;
    else if (c < 0x800) bytes += 2;
    else if (c >= 0xd800 && c <= 0xdbff) {
      const next = s.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i += 1;
      } else {
        bytes += 3;
      }
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

/** `s` when it fits one entry, else the stand-in that says how long it was. */
export function capEntryText(s: string): string {
  // Three bytes per UTF-16 unit is the most any text can take: a string that
  // short needs no counting.
  if (s.length * 3 <= MAX_ENTRY_BYTES) return s;
  const bytes = utf8ByteLength(s);
  return bytes > MAX_ENTRY_BYTES ? omittedText(bytes) : s;
}

/** Result of serializing arbitrary log details without invoking getters,
 *  `toJSON`, `toString`, or unbounded `JSON.stringify`. */
export interface SafeDetailsResult {
  text: string;
  bytes: number;
  omitted: boolean;
  /** True when `bytes` is an exact UTF-8 byte count (not a UTF-16 length fast reject or stopped writer). */
  exact?: boolean;
}

const MAX_DETAIL_DEPTH = 6;
const MAX_DETAIL_NODES = 512;
const MAX_KEY_SCAN = 2048;

class BoundedWriter {
  private chunks: string[] = [];
  bytes = 0;
  exceeded = false;
  nodes = 0;

  constructor(readonly limit: number) {}

  write(s: string): boolean {
    if (this.exceeded) return false;
    if (s.length > this.limit - this.bytes) {
      this.bytes += s.length;
      this.exceeded = true;
      this.chunks.length = 0;
      return false;
    }
    const len = utf8ByteLength(s);
    if (this.bytes + len > this.limit) {
      this.bytes += len;
      this.exceeded = true;
      this.chunks.length = 0;
      return false;
    }
    this.chunks.push(s);
    this.bytes += len;
    return true;
  }

  writeJsonString(s: string): boolean {
    if (!this.write('"')) return false;
    if (s.length > this.limit - this.bytes) {
      this.bytes += s.length;
      this.exceeded = true;
      this.chunks.length = 0;
      return false;
    }
    let runStart = 0;
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      let esc: string | null = null;
      if (c === 0x22) esc = '\\"';
      else if (c === 0x5c) esc = "\\\\";
      else if (c === 0x08) esc = "\\b";
      else if (c === 0x0c) esc = "\\f";
      else if (c === 0x0a) esc = "\\n";
      else if (c === 0x0d) esc = "\\r";
      else if (c === 0x09) esc = "\\t";
      else if (c < 0x20) esc = `\\u${c.toString(16).padStart(4, "0")}`;
      if (esc !== null) {
        if (i > runStart && !this.write(s.slice(runStart, i))) return false;
        if (!this.write(esc)) return false;
        runStart = i + 1;
      }
    }
    if (runStart < s.length && !this.write(s.slice(runStart))) return false;
    return this.write('"');
  }

  take(): string {
    return this.exceeded ? "" : this.chunks.join("");
  }
}

function safeDataProp(obj: object, key: string | symbol): unknown {
  try {
    const desc = Object.getOwnPropertyDescriptor(obj, key);
    if (!desc || !("value" in desc)) return undefined;
    return desc.value;
  } catch {
    return undefined;
  }
}

/** Check built-in prototype identity WITHOUT invoking `Symbol.toStringTag`
 *  getters or Proxy `get` traps. */
function isProtoOf(obj: object, targetProto: object): boolean {
  try {
    let p: object | null = Object.getPrototypeOf(obj);
    let hops = 0;
    while (p !== null && hops < 10) {
      if (p === targetProto) return true;
      p = Object.getPrototypeOf(p);
      hops += 1;
    }
  } catch {
    return false;
  }
  return false;
}

export function isPlainErrorInstance(v: unknown): v is Error {
  if (typeof v !== "object" || v === null) return false;
  return isProtoOf(v, Error.prototype);
}

function safeErrorText(err: Error, limit: number): SafeDetailsResult | null {
  if (!isProtoOf(err, Error.prototype)) return null;
  let name = "Error";
  const rawName = safeDataProp(err, "name");
  if (typeof rawName === "string") {
    name = rawName;
  } else {
    try {
      let p: object | null = Object.getPrototypeOf(err);
      let hops = 0;
      while (p !== null && hops < 6) {
        const d = safeDataProp(p, "name");
        if (typeof d === "string") {
          name = d;
          break;
        }
        p = Object.getPrototypeOf(p);
        hops += 1;
      }
    } catch {
      // ignore
    }
  }
  const rawMsg = safeDataProp(err, "message");
  const msg = typeof rawMsg === "string" ? rawMsg : "";
  // Check byte bounds BEFORE concatenating `${name}: ${msg}` so a giant
  // Error.message never allocates just to be discarded.
  if (name.length > limit || msg.length > limit || name.length + 2 + msg.length > limit) {
    return { text: "", bytes: name.length + 2 + msg.length, omitted: true, exact: false };
  }
  const bytes = utf8ByteLength(name) + 2 + utf8ByteLength(msg);
  if (bytes > limit) return { text: "", bytes, omitted: true, exact: true };
  return { text: `${name}: ${msg}`, bytes, omitted: false, exact: true };
}

function safeDateText(obj: object): string | null {
  try {
    const ms = Date.prototype.getTime.call(obj);
    return Number.isFinite(ms) ? Date.prototype.toISOString.call(obj) : null;
  } catch {
    return "[Date]";
  }
}

function safeArrayCheck(obj: object): boolean {
  try {
    return Array.isArray(obj);
  } catch {
    return false;
  }
}

function writeValue(
  w: BoundedWriter,
  value: unknown,
  depth: number,
  seen: WeakSet<object>,
): boolean {
  if (w.exceeded) return false;
  if (++w.nodes > MAX_DETAIL_NODES) {
    w.exceeded = true;
    return false;
  }
  if (value === null) return w.write("null");
  const t = typeof value;
  if (t === "string") return w.writeJsonString(value as string);
  if (t === "boolean") return w.write(value ? "true" : "false");
  if (t === "number") {
    return w.write(Number.isFinite(value as number) ? String(value) : "null");
  }
  if (t === "bigint") {
    const s = String(value);
    return s.length <= w.limit - w.bytes ? w.writeJsonString(s) : ((w.exceeded = true), false);
  }
  if (t === "symbol") return w.writeJsonString("[symbol]");
  if (t === "function") return w.writeJsonString("[function]");
  if (t === "undefined") return w.write("null");

  const obj = value as object;
  if (seen.has(obj)) return w.writeJsonString("[circular]");
  if (depth >= MAX_DETAIL_DEPTH) return w.writeJsonString("[max-depth]");

  if (isProtoOf(obj, Error.prototype)) {
    const errRes = safeErrorText(obj as Error, Math.max(0, w.limit - w.bytes));
    if (!errRes) return w.writeJsonString("[Error]");
    if (errRes.omitted) {
      w.exceeded = true;
      return false;
    }
    return w.writeJsonString(errRes.text);
  }
  if (isProtoOf(obj, Date.prototype)) {
    const ds = safeDateText(obj);
    return ds === null ? w.write("null") : w.writeJsonString(ds);
  }
  if (isProtoOf(obj, RegExp.prototype)) return w.writeJsonString("[RegExp]");
  if (isProtoOf(obj, Map.prototype)) return w.writeJsonString("[Map]");
  if (isProtoOf(obj, Set.prototype)) return w.writeJsonString("[Set]");
  if (isProtoOf(obj, WeakMap.prototype)) return w.writeJsonString("[WeakMap]");
  if (isProtoOf(obj, WeakSet.prototype)) return w.writeJsonString("[WeakSet]");
  if (isProtoOf(obj, ArrayBuffer.prototype)) return w.writeJsonString("[ArrayBuffer]");
  try {
    if (ArrayBuffer.isView(obj)) return w.writeJsonString("[TypedArray]");
  } catch {
    return w.writeJsonString("[unserializable]");
  }

  seen.add(obj);
  try {
    if (safeArrayCheck(obj)) {
      const lenVal = safeDataProp(obj, "length");
      const len = typeof lenVal === "number" && Number.isInteger(lenVal) && lenVal >= 0 ? lenVal : 0;
      if (!w.write("[")) return false;
      const cap = Math.min(len, MAX_DETAIL_NODES);
      for (let i = 0; i < cap; i++) {
        if (i > 0 && !w.write(",")) return false;
        let desc: PropertyDescriptor | undefined;
        try {
          desc = Object.getOwnPropertyDescriptor(obj, String(i));
        } catch {
          if (!w.writeJsonString("[unserializable]")) return false;
          continue;
        }
        if (!desc) {
          if (!w.write("null")) return false;
        } else if (!("value" in desc)) {
          if (!w.writeJsonString("[getter]")) return false;
        } else if (desc.value === undefined || typeof desc.value === "function" || typeof desc.value === "symbol") {
          if (!w.write("null")) return false;
        } else if (!writeValue(w, desc.value, depth + 1, seen)) {
          return false;
        }
      }
      if (len > cap) {
        if (cap > 0 && !w.write(",")) return false;
        if (!w.writeJsonString(`[+${len - cap} items]`)) return false;
      }
      return w.write("]");
    }

    if (!w.write("{")) return false;
    let written = 0;
    let scanned = 0;
    try {
      for (const k in obj) {
        if (++scanned > MAX_KEY_SCAN || w.nodes > MAX_DETAIL_NODES) {
          w.exceeded = true;
          return false;
        }
        if (!Object.prototype.hasOwnProperty.call(obj, k)) continue;
        let desc: PropertyDescriptor | undefined;
        try {
          desc = Object.getOwnPropertyDescriptor(obj, k);
        } catch {
          continue;
        }
        if (!desc || !desc.enumerable) continue;
        if (!("value" in desc)) {
          if (++w.nodes > MAX_DETAIL_NODES) {
            w.exceeded = true;
            return false;
          }
          if (written > 0 && !w.write(",")) return false;
          if (!w.writeJsonString(k) || !w.write(":") || !w.writeJsonString("[getter]")) return false;
          written += 1;
          continue;
        }
        const v = desc.value;
        if (v === undefined || typeof v === "function" || typeof v === "symbol") continue;
        if (written > 0 && !w.write(",")) return false;
        if (!w.writeJsonString(k) || !w.write(":") || !writeValue(w, v, depth + 1, seen)) return false;
        written += 1;
      }
    } catch {
      return w.writeJsonString("[unserializable]");
    }
    return w.write("}");
  } finally {
    seen.delete(obj);
  }
}

/** Serialize arbitrary `details` without calling `JSON.stringify`, `toJSON`,
 *  `toString`, `Symbol.toStringTag`, or any property getter. Stops immediately
 *  once `limit` UTF-8 bytes or node/key scan caps would be exceeded so no huge
 *  intermediate string or key array is allocated. */
export function safeSerializeDetails(details: unknown, limit: number = MAX_ENTRY_BYTES): SafeDetailsResult {
  if (typeof details === "string") {
    if (details.length > limit) return { text: "", bytes: details.length, omitted: true, exact: false };
    const bytes = utf8ByteLength(details);
    if (bytes > limit) return { text: "", bytes, omitted: true, exact: true };
    return { text: details, bytes, omitted: false, exact: true };
  }
  if (details === null || details === undefined) {
    const text = details === null ? "null" : "undefined";
    return { text, bytes: text.length, omitted: false, exact: true };
  }
  if (typeof details === "boolean" || typeof details === "number" || typeof details === "bigint") {
    const text = String(details);
    if (text.length > limit) return { text: "", bytes: text.length, omitted: true, exact: false };
    const bytes = utf8ByteLength(text);
    if (bytes > limit) return { text: "", bytes, omitted: true, exact: true };
    return { text, bytes, omitted: false, exact: true };
  }
  if (typeof details === "symbol") {
    return { text: "[symbol]", bytes: 8, omitted: false, exact: true };
  }
  if (typeof details === "function") {
    return { text: "[function]", bytes: 10, omitted: false, exact: true };
  }
  const errRes = safeErrorText(details as Error, limit);
  if (errRes) return errRes;

  const w = new BoundedWriter(limit);
  const ok = writeValue(w, details, 0, new WeakSet());
  if (!ok || w.exceeded) {
    return { text: "", bytes: Math.max(w.bytes, limit + 1), omitted: true, exact: false };
  }
  const text = w.take();
  return { text, bytes: w.bytes, omitted: false, exact: true };
}
