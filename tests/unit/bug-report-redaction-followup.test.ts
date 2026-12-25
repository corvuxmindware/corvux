/**
 * Diagnostics follow-up (2026-12-21): the renderer-side redactor is the TWIN
 * of the Rust one in `src-tauri/src/diagnostics.rs`, so every gap closed there
 * is closed here too, and the two are checked against the same inputs.
 *
 * What these pin, all of which leaked or misbehaved before:
 *  - addresses behind dotted / long glued labels, in long chains,
 *    percent-encoded, with a malformed IPv6 zone;
 *  - clearly identified version numbers stay readable, a bare four-part
 *    number does not;
 *  - an unquoted path whose last segment holds a space, a backslash-relative
 *    path, a path glued to `=` (this side only used to miss that one);
 *  - a sensitive value whose quote or bracket never closes;
 *  - the 8 KiB limit per entry, at capture (the log ring) and at export;
 *  - the 256 KiB budget for the frontend log section;
 *  - bounded, linear processing on pathological input.
 *
 * Synthetic names only.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { log } from "../../src/lib/log";
import { mockInvoke } from "./setup";

/** 8 KiB, in UTF-8 bytes — the per-entry limit, the same as Rust. */
const LIMIT = 8192;

function utf8(s: string): number {
  return new TextEncoder().encode(s).length;
}

async function redact(): Promise<(input: string) => string> {
  const mod = await import("../../src/stores/bugReport");
  return mod.redactDiagnosticText;
}

function installClipboard(): { get: () => string } {
  let text = "";
  Object.defineProperty(navigator, "clipboard", {
    value: {
      writeText: vi.fn(async (t: string) => {
        text = t;
      }),
    },
    configurable: true,
  });
  vi.spyOn(window, "open").mockImplementation(() => null);
  return { get: () => text };
}

const OMITTED = /^\[omitted: (\d+) bytes, over the 8 KiB log-entry limit\]$/;

describe("bugReport redaction follow-up — addresses", () => {
  beforeEach(() => {
    log.reset();
    mockInvoke.set("get_diagnostic_report", () => ({
      text: "## Backend diagnostic report\n_stub_",
      app_version: "0.1.1",
      os: "test",
      arch: "test",
      log_count: 0,
    }));
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("closes the documented address gaps", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      // After a dotted label, also one that ends in a digit.
      ["a.10.0.0.5", "a.<redacted:addr>"],
      ["lib.10.0.0.5", "lib.<redacted:addr>"],
      ["host2.10.0.0.5", "host2.<redacted:addr>"],
      ["x.fe80::1", "x.<redacted:addr>"],
      ["host.fe80::1%13", "host.<redacted:addr>"],
      ["node.fd00::7:4000", "node.<redacted:addr>"],
      // After a long glued hex label.
      ["deadbeefdeadbeefab:10.0.0.5", "deadbeefdeadbeefab:<redacted:addr>"],
      // Zones: empty, or starting with a character no zone id uses.
      ["peer fe80::1% up", "peer <redacted:addr>% up"],
      ["peer fe80::1%@home up", "peer <redacted:addr>%@home up"],
      ["peer [fe80::1%Ethernet 2]:443", "peer [<redacted:addr> 2]:443"],
      // Percent-encoded, once and twice over.
      ["ip=%2F192.168.1.5%3A4000", "ip=%2F<redacted:addr>"],
      ["r=%2F%2F10.0.0.5%2Fx", "r=%2F%2F<redacted:addr>%2Fx"],
      ["u=http%3A%2F%2F192.168.1.5%3A8080%2F", "u=http%3A%2F%2F<redacted:addr>%2F"],
      ["d=%252F192.168.1.5%253A4000", "d=%252F<redacted:addr>"],
      ["v6=%5Bfe80::1%5D:4000", "v6=<redacted:addr>"],
      ["raw 192.168.1.5%3A4000 ok", "raw <redacted:addr> ok"],
      // A port over 65535 is not a port; the address next to it still is.
      ["port 1.2.3.4:70000 bad", "port <redacted:addr>:70000 bad"],
      ["port 1.2.3.4:99999 bad", "port <redacted:addr>:99999 bad"],
    ];
    for (const [raw, want] of cases) expect(r(raw), raw).toBe(want);

    // A colon-joined chain far past the old 256-byte skip.
    expect(r("1.2.3.4:5:".repeat(60))).toBe("<redacted:addr>:".repeat(60));
  });

  it("keeps a clearly identified version number and masks an ambiguous one", async () => {
    const r = await redact();
    for (const keep of [
      "v1.2.3.4",
      "V1.2.3.4",
      "version 1.2.3.4",
      "ver: 1.2.3.4",
      "version=1.2.3.4",
      '"version":"1.2.3.4"',
      "app_version=1.2.3.4",
      "release 1.2.3.4",
      "1.2.3.4-rc1",
      "1.2.3.4+build.7",
      "1.2.3.4.5",
      "upgraded v1.2.3.4 to v1.2.3.5 ok",
    ]) {
      expect(r(keep), keep).toBe(keep);
    }
    expect(r("peer 1.2.3.4 up")).toBe("peer <redacted:addr> up");
    expect(r("dial 1.2.3.4")).toBe("dial <redacted:addr>");
    expect(r("version fe80::1")).toBe("version <redacted:addr>");
    expect(r("addr=1.2.3.4")).toBe("addr=<redacted:addr>");
  });

  it("still keeps loopback, all-letter IPv6 text and look-alikes readable", async () => {
    const r = await redact();
    for (const keep of [
      "bound 127.0.0.1:8080 ok",
      "bound [::1]:8080 ok",
      "listen 0.0.0.0:4000 and :: done",
      "abcd::ef",
      "dead::beef and cd::ab paths",
      "at 04:46:17 and 2026-12-20T04:46:17Z",
      "ver 1.2.3.4.5 and 1.2.3.999:80",
      "aa:bb:cc:dd:ee:ff is a MAC address",
    ]) {
      expect(r(keep), keep).toBe(keep);
    }
  });
});

describe("bugReport redaction follow-up — paths", () => {
  beforeEach(() => {
    log.reset();
  });

  it("covers an unquoted path whose last segment holds a space", async () => {
    const r = await redact();
    expect(r(String.raw`opened C:\Users\Example\My Notes`)).toBe("opened <redacted:path>");
    expect(r(String.raw`opened C:\Users\Example\My Private Notes`)).toBe(
      "opened <redacted:path>",
    );
    expect(r(String.raw`path=C:\Team Notes next=1`)).toBe("path=<redacted:path> next=1");
    expect(r("reading /home/example/My Roost ok")).toBe("reading <redacted:path> ok");
    expect(r("saved Ideas/My Diary.md today")).toBe("saved <redacted:path> today");
    // Prose after a complete path is left alone; so is the next field.
    expect(r(String.raw`failed to open C:\Users\Example\Roost is locked`)).toBe(
      "failed to open <redacted:path> is locked",
    );
    expect(r(String.raw`opened C:\Users\Example\Roost\Private.md done`)).toBe(
      "opened <redacted:path> done",
    );
    expect(r(String.raw`app_data=C:\Users\Example\AppData\Roaming\corvux roost=Notes`)).toBe(
      "app_data=<redacted:path> roost=<redacted:path>",
    );
  });

  it("masks a backslash-relative path and a path glued to `=`", async () => {
    const r = await redact();
    expect(r(String.raw`failed to open .\Team Notes\Private.md`)).toBe(
      "failed to open <redacted:path> <redacted:path>",
    );
    expect(r(String.raw`copying ..\shared\Private Docs\plan.md`)).toBe(
      "copying <redacted:path> <redacted:path>",
    );
    expect(r(String.raw`saved Ideas\Notes\My Diary.md`)).toBe("saved <redacted:path>");
    expect(r(String.raw`found Notes\Diary.md`)).toBe("found <redacted:path>");
    expect(r(String.raw`rel=Ideas\Client A\x.md rev=2`)).toBe("rel=<redacted:path> rev=2");
    expect(r("x=/home/u/Name/x.md")).toBe("<redacted:path>");
    expect(r("y=/home/u/Name/x.md")).not.toContain("Name");
    // Escaped prose and module paths are not paths.
    for (const keep of [
      String.raw`it\"s fine`,
      "corvux::sync::engine::dial failed",
      "time=12:34 ok",
    ]) {
      expect(r(keep), keep).toBe(keep);
    }
  });

  it("masks a sensitive value whose quote or bracket never closes, to the end", async () => {
    const r = await redact();
    expect(r('note_id="Private Title')).toBe("note_id=<redacted:note>");
    expect(r('pin="1234 next=1')).toBe("pin=<redacted:secret>");
    expect(r(String.raw`path="C:\Team Notes\Private`)).toBe("path=<redacted:path>");
    expect(r('spellings=["A.md", "B.md" next=1')).toBe("spellings=<redacted:note>");
    // …and one that closes on a LATER line is one value.
    expect(r('note="line one\nline two" count=3')).toBe("note=<redacted:note> count=3");
    expect(r('spellings=[\n"A.md",\n"B.md"\n] next=1')).toBe(
      "spellings=<redacted:note> next=1",
    );
  });
});

describe("bugReport redaction follow-up — size limits", () => {
  beforeEach(() => {
    log.reset();
    mockInvoke.set("get_diagnostic_report", () => ({
      text: "## Backend diagnostic report\n_stub_",
      app_version: "0.1.1",
      os: "test",
      arch: "test",
      log_count: 0,
    }));
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("leaves a line over 8 KiB out whole, before and after masking", async () => {
    const r = await redact();
    const long = "word ".repeat(1_700); // 8 500 bytes, one line
    expect(r(`keep this\n${long}\nand this`)).toBe(
      "keep this\n[omitted: 8500 bytes, over the 8 KiB log-entry limit]\nand this",
    );
    // Exactly at the limit is kept, one byte more is not.
    const atLimit = "word ".repeat(1_638) + "xy";
    expect(Buffer.byteLength(atLimit, "utf8")).toBe(LIMIT);
    expect(r(atLimit)).toBe(atLimit);
    expect(r(`${atLimit}z`)).toBe("[omitted: 8193 bytes, over the 8 KiB log-entry limit]");
    // Masking can make a line longer; the masked line obeys the same limit.
    const grown = r("a/b ".repeat(1_700));
    expect(grown.startsWith("[omitted: ")).toBe(true);
    expect(grown).not.toContain("a/b");
  });

  it("measures multibyte text in bytes and never splits a character", async () => {
    const r = await redact();
    const wide = `é${"é".repeat(4_100)}.md`; // 4 101 two-byte characters + ".md"
    expect(utf8(wide)).toBe(8205);
    expect(r(wide)).toMatch(/^\[omitted: 8205 bytes/);
    const overByOne = `é${"é".repeat(4_094)}.md`;
    expect(utf8(overByOne)).toBe(8193);
    expect(r(overByOne)).toMatch(/^\[omitted: 8193 bytes/);
    const underByOne = `é${"é".repeat(4_093)}.md`;
    expect(utf8(underByOne)).toBe(8191);
    // Kept, not omitted. Since I07 a bare `….md` word is a private file
    // name (whatever its length), so what is kept is its mask.
    expect(r(underByOne)).toBe("<redacted:note>");
    // Astral (surrogate-pair) and combining characters next to masks.
    expect(r("😀192.168.1.5😀 note_id=日記 e\u0301x")).toBe(
      "😀<redacted:addr>😀 note_id=<redacted:note> e\u0301x",
    );
    expect(r("→10.0.0.5← path=C:\\Users\\Example\\x.md←")).toBe(
      "→<redacted:addr>← path=<redacted:path>←",
    );
  });

  it("bounds an entry where it is captured, in the log ring", () => {
    const spies = ["log", "warn", "error", "debug"].map((m) =>
      vi.spyOn(console, m as "log").mockImplementation(() => {}),
    );
    const huge = "x".repeat(50_000);
    log.error("files", `save failed for ${huge}`);
    log.info("startup", "small entry");
    const entries = log.drain();
    expect(entries).toHaveLength(2);
    expect(entries[0].message).toBe("[omitted: >8192 bytes, over the 8 KiB log-entry limit]");
    expect(entries[1].message).toBe("small entry");
    // The console still gets the original (local debugging only).
    expect(console.error).toHaveBeenCalledWith("[corvux:files]", `save failed for ${huge}`);
    spies.forEach((s) => s.mockRestore());
  });

  it("keeps exactly 8 KiB at capture, counted in bytes", () => {
    const spy = vi.spyOn(console, "log").mockImplementation(() => {});
    const atLimit = "word ".repeat(1_638) + "xy";
    log.info("a", atLimit);
    expect(log.drain()[0].message).toBe(atLimit);
    log.reset();
    log.info("a", `${atLimit}z`);
    expect(log.drain()[0].message).toBe("[omitted: >8192 bytes, over the 8 KiB log-entry limit]");
    log.reset();
    log.info("a", `é${"é".repeat(4_094)}.md`); // 8 193 bytes, 4 096 characters
    expect(log.drain()[0].message).toMatch(/^\[omitted: 8193 bytes/);
    spy.mockRestore();
  });

  it("leaves a frontend log line over 8 KiB out of the payload, whole", async () => {
    const clipboard = installClipboard();
    const long = "word ".repeat(1_700);
    log.error("files", `before ${long} after`);
    log.warn("sync", "small one");
    const { bugReportStore } = await import("../../src/stores/bugReport");
    bugReportStore.show({ kind: "manual" });
    await bugReportStore.submit("oversized check");
    const text = clipboard.get();
    expect(text).toContain("## Frontend Logs (last 2 entries)");
    expect(text).toContain("[omitted: >8192 bytes, over the 8 KiB log-entry limit]");
    expect(text).not.toContain("word word");
    expect(text).toContain("sync: small one");
    // Every line of the payload that is an entry obeys the limit.
    const section = text.slice(text.indexOf("## Frontend Logs"));
    for (const line of section.split("\n")) {
      expect(utf8(line), line.slice(0, 40)).toBeLessThan(LIMIT + 120);
    }
  });

  it("keeps the frontend log section to 256 KiB, newest entries first", async () => {
    const clipboard = installClipboard();
    for (let i = 0; i < 300; i++) {
      // Just under the per-entry limit, so each line keeps its size.
      log.info("bench", `e-${String(i).padStart(3, "0")} ${"word ".repeat(1_610)}`);
    }
    const { bugReportStore } = await import("../../src/stores/bugReport");
    bugReportStore.show({ kind: "manual" });
    await bugReportStore.submit("budget check");
    const text = clipboard.get();
    const start = text.indexOf("## Frontend Logs");
    expect(start).toBeGreaterThan(0);
    const section = text.slice(start);
    expect(utf8(section)).toBeLessThan(256 * 1024 + 2_000);
    expect(section).toContain("e-299");
    expect(section).not.toContain("e-000 ");
    expect(section).toMatch(/left out/);
    expect(section).toMatch(/of 300 entries/);
  });

  it("leaves an oversized crash excerpt out of the payload", async () => {
    const clipboard = installClipboard();
    const { bugReportStore } = await import("../../src/stores/bugReport");
    bugReportStore.show({
      kind: "previous-crash",
      crashExcerpt: `[PANIC] ${"word ".repeat(1_700)}\nLocation: a.rs:1:2`,
    });
    await bugReportStore.submit("crash excerpt check");
    const text = clipboard.get();
    expect(text).toContain("[omitted: ");
    expect(text).toContain("Location: a.rs:1:2");
    expect(text).not.toContain("word word");
  });

  it("omits a single entry whose message and multiline details together exceed 8 KiB", async () => {
    const { buildPayload } = await import("../../src/stores/bugReport");
    const msg = "alpha ".repeat(850) + "\n";
    const det = "bravo ".repeat(850);
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [{ ts: 0, level: "warn", scope: "test", message: msg, details: det }],
    });
    expect(payload).not.toContain("alpha ");
    expect(payload).not.toContain("bravo ");
    expect(payload).toContain("[omitted: >8192 bytes, over the 8 KiB log-entry limit]");
    expect(utf8(payload)).toBeLessThan(LIMIT);

    // Exact UTF-8 boundaries across message + " — " (5 bytes) + details with Unicode.
    const sepBytes = utf8(" — ");
    expect(sepBytes).toBe(5);
    const makeEntry = (totalBytes: number) => {
      const target = totalBytes - sepBytes;
      // Put a newline and a 2-byte char in message, remainder in details.
      const m = "é\n"; // 3 bytes
      const d = "é".repeat(Math.floor((target - 3) / 2)) + ((target - 3) % 2 === 1 ? "x" : "");
      expect(utf8(m) + sepBytes + utf8(d)).toBe(totalBytes);
      return { ts: 0, level: "warn" as const, scope: "test", message: m, details: d };
    };
    for (const keptBytes of [8191, 8192]) {
      const e = makeEntry(keptBytes);
      const out = buildPayload({
        headline: "Bug report",
        userDescription: "",
        report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
        frontendLogs: [e],
      });
      expect(out, `${keptBytes} bytes`).not.toContain("[omitted:");
      expect(out, `${keptBytes} bytes`).toContain(e.details);
    }
    const over = makeEntry(8193);
    const overOut = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [over],
    });
    expect(overOut).toMatch(/\[omitted: 8193 bytes, over the 8 KiB log-entry limit\]/);
    expect(overOut).not.toContain(over.details.slice(0, 20));
  });

  it("bounds work before the cap: never reads getters or formats dropped older entries", async () => {
    const { buildPayload } = await import("../../src/stores/bugReport");
    let oldGetterCalls = 0;
    const oldDetails = {};
    Object.defineProperty(oldDetails, "secret", {
      enumerable: true,
      get() {
        oldGetterCalls += 1;
        return "should-not-run";
      },
    });
    let recentGetterCalls = 0;
    const recentDetails = {};
    Object.defineProperty(recentDetails, "boom", {
      enumerable: true,
      get() {
        recentGetterCalls += 1;
        return "getter-value";
      },
    });
    const cyclic: Record<string, unknown> = { ok: "yes", path: String.raw`C:\Team Notes\Private.md` };
    cyclic.self = cyclic;
    const throwingProxy = new Proxy(
      {},
      {
        ownKeys() {
          throw new Error("proxy boom");
        },
      },
    );
    const entries = [
      { ts: 0, level: "warn" as const, scope: "old", message: "old-entry", details: oldDetails },
      ...Array.from({ length: 50 }, (_, i) => ({
        ts: i + 1,
        level: "info" as const,
        scope: "new",
        message: `new-${i} ${"sample ".repeat(1000)}`,
      })),
    ];
    const out = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: entries,
    });
    expect(oldGetterCalls).toBe(0);
    expect(out).not.toContain("should-not-run");

    // Even when an entry IS kept, getters, cycles, and throwing Proxies are safe.
    const keptOut = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        { ts: 1, level: "warn", scope: "g", message: "with-getter", details: recentDetails },
        { ts: 2, level: "warn", scope: "c", message: "with-cycle", details: cyclic },
        { ts: 3, level: "warn", scope: "p", message: "with-proxy", details: throwingProxy },
      ],
    });
    expect(recentGetterCalls).toBe(0);
    expect(keptOut).not.toContain("getter-value");
    expect(keptOut).not.toContain("Private.md");
    expect(keptOut).toContain("with-cycle");
    expect(keptOut).toContain("[circular]");
    expect(keptOut).toContain("with-proxy");
  });

  it("caps all auto-generated diagnostics together at 256 KiB while keeping user text intact", async () => {
    const { buildPayload } = await import("../../src/stores/bugReport");
    const backend = "b".repeat(250_000);
    const frontendLogs = Array.from({ length: 50 }, (_, i) => ({
      ts: i,
      level: "info" as const,
      scope: "s",
      message: `f-${String(i).padStart(2, "0")} ${"sample ".repeat(1000)}`,
    }));
    const noDesc = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: backend, app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs,
    });
    const diagOnly = noDesc.slice("# Bug report\n\n".length);
    expect(utf8(diagOnly)).toBeLessThanOrEqual(256 * 1024);
    expect(noDesc).toContain("f-49");
    expect(noDesc).not.toContain("f-00");

    // User description stays intact even when diagnostics fill the 256 KiB budget.
    const userText = `User note ${"details ".repeat(2000)} END_OF_USER_TEXT`;
    const withDesc = buildPayload({
      headline: "Bug report",
      userDescription: userText,
      crashExcerpt: `[PANIC] ${"crash ".repeat(15_000)}\nLocation: a.rs:1:2`,
      report: { text: "r".repeat(260_000), app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs,
    });
    expect(withDesc).toContain(userText);
    const marker = `## What happened\n${userText}\n\n`;
    const afterUser = withDesc.slice(withDesc.indexOf(marker) + marker.length);
    expect(utf8(afterUser)).toBeLessThanOrEqual(256 * 1024);
  });

  it("handles many short lines, structured errors, and previous-crash submissions within limits", async () => {
    const consoleSpies = ["log", "info", "warn", "error"].map((m) =>
      vi.spyOn(console, m as "log").mockImplementation(() => {}),
    );
    const clipboard = installClipboard();
    // 500 short lines with structured Error subclasses and a custom getter.
    class CustomError extends Error {
      constructor(msg: string) {
        super(msg);
        this.name = "CustomError";
      }
    }
    let getterHits = 0;
    const trickyErr = new CustomError(String.raw`failed at C:\Team Notes\Private.md`);
    Object.defineProperty(trickyErr, "message", {
      enumerable: true,
      get() {
        getterHits += 1;
        return "getter-should-never-run";
      },
    });
    for (let i = 0; i < 498; i++) {
      log.info("short", `evt-${i} ok`);
    }
    log.error("io", "read failed", new CustomError(String.raw`C:\Users\Example\Diary.md`));
    log.error("io", "tricky err", trickyErr);
    expect(getterHits).toBe(0);

    const { bugReportStore } = await import("../../src/stores/bugReport");
    const t0 = performance.now();
    bugReportStore.show({
      kind: "previous-crash",
      crashExcerpt: `[PANIC] pin=999999 addr=10.0.0.5 path="C:\\Team Notes\\Secret.md"\n${"line ok\n".repeat(12_000)}Location: src/lib.rs:42:7`,
    });
    await bugReportStore.submit("crashed on launch");
    const ms = performance.now() - t0;
    consoleSpies.forEach((s) => s.mockRestore());
    const text = clipboard.get();
    expect(ms).toBeLessThan(1500);
    expect(getterHits).toBe(0);
    expect(text).toContain("# Corvux crashed last time");
    expect(text).toContain("crashed on launch");
    expect(text).toContain("Location: <redacted:path>");
    expect(text).not.toContain("src/lib.rs");
    expect(text).toContain("evt-497 ok");
    expect(text).toContain("[… crash excerpt cut:");
    for (const leaked of ["999999", "10.0.0.5", "Secret.md", "Diary.md", "getter-should-never-run"]) {
      expect(text, leaked).not.toContain(leaked);
    }
    const marker = "## What happened\ncrashed on launch\n\n";
    const diagPart = text.slice(text.indexOf(marker) + marker.length);
    expect(utf8(diagPart)).toBeLessThanOrEqual(256 * 1024);
  });
});

describe("bugReport redaction follow-up — malformed input and bounded work", () => {
  beforeEach(() => {
    log.reset();
  });

  it("does not trip on malformed or unusual input", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      ["%", "%"],
      ["a%G1 b", "a%G1 b"],
      ["%%", "%%"],
      ["%2", "%2"],
      ["%C3%A9 is é", "%C3%A9 is é"],
      ["note_id=\"", "note_id=<redacted:note>"],
      ["path=[C:\\x", "path=<redacted:path>"],
      ["\u0000note_id=x\u0000", "\u0000note_id=<redacted:note>\u0000"],
    ];
    for (const [raw, want] of cases) expect(r(raw), JSON.stringify(raw)).toBe(want);
    expect(r("a\uFEFFb 192.168.1.5")).toBe("a\uFEFFb <redacted:addr>");
    expect(r("")).toBe("");
    expect(r("\n\n\n")).toBe("\n\n\n");
    expect(r("  leading and trailing  ")).toBe("  leading and trailing  ");
    expect(() => r("🙂".repeat(5_000))).not.toThrow();
  });

  it("stays fast on a line full of pathological input within the limit", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      ["escaped quotes", '\\"'.repeat(2_000) + " 10.0.0.5"],
      ["open quotes", '"a'.repeat(2_000) + " 10.0.0.5"],
      ["unclosed groups", "addr=[ ".repeat(1_000) + "10.0.0.5"],
      ["socket chain", "1.2.3.4:5:".repeat(800) + "10.0.0.5"],
      ["percent colons", "%3A".repeat(2_000) + "10.0.0.5"],
      ["dots and digits", "1.".repeat(2_000) + "10.0.0.5"],
      ["colons", ":".repeat(8_000)],
      ["brackets", "[".repeat(8_000)],
      ["fields", "path=C:\\x ".repeat(600) + "10.0.0.5"],
      ["repeated sk-", "sk-".repeat(2_700)],
      ["repeated ya29.", "ya29.".repeat(1_600)],
      ["trailing dots", ".".repeat(8_000) + "x"],
      ["path split churn", "C:\\a" + " a/a".repeat(1_600)],
    ];
    for (const [name, line] of cases) {
      expect(utf8(line), name).toBeLessThanOrEqual(LIMIT);
      const t0 = performance.now();
      const out = r(line);
      const ms = performance.now() - t0;
      expect(ms, `${name}: ${ms.toFixed(0)} ms`).toBeLessThan(250);
      expect(out, name).not.toContain("10.0.0.5");
    }
  });

  it("still runs the token-level pass on an ordinary line", async () => {
    const r = await redact();
    const out = r(
      "failed at /Users/example/private-roost/secret.md with sk-ant-abcdefghijklmnopqrstuvwxyz123456",
    );
    expect(out).toContain("<redacted:path>");
    expect(out).toContain("<redacted:secret>");
    expect(out).not.toContain("/Users/example");
    expect(out).not.toContain("sk-ant-");
    // A key inside a larger token, and a blob next to a file extension.
    expect(r('id="deadbeefcafebabe1234567890abcdef0123456789"')).toBe('id="<redacted:secret>"');
    expect(r("file e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855.bin ok")).toBe(
      "file <redacted:secret>.bin ok",
    );
    expect(r("Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789")).toBe(
      "Authorization: <redacted:secret>",
    );
    expect(r("Authorization: Bearer shorttoken123 next=1")).toBe(
      "Authorization: <redacted:secret> next=1",
    );
    expect(r("Authorization: Basic dXNlcjpwYXNz== ok")).toBe(
      "Authorization: <redacted:secret> ok",
    );
    expect(r("request had bearer abcdefghijklmnopqrstuvwxyz0123456789 ok")).toBe(
      "request had bearer <redacted:secret> ok",
    );
    expect(r("task-ant-abcdefghijklmno is not a key")).toBe("task-ant-abcdefghijklmno is not a key");
  });

  it("is idempotent across both mask shapes", async () => {
    const r = await redact();
    const once = r('pin=123456 addr=192.168.1.5:4000 path="C:\\Team Notes\\Private.md" x=/a/b/c.md');
    expect(r(once)).toBe(once);
    // A mask the backend wrote (a crash excerpt reaches this side after it).
    expect(r("<path:1a2b3c4d> <note:1a2b3c4d> <secret:redacted> <addr:redacted> 10.0.0.5")).toBe(
      "<path:1a2b3c4d> <note:1a2b3c4d> <secret:redacted> <addr:redacted> <redacted:addr>",
    );
  });

  it("closes security-review HIGH/MEDIUM bypasses (placeholders, IP+secret, auth headers, Unicode, scope, getters)", async () => {
    const r = await redact();
    // HIGH-1: placeholder-prefix bypasses
    expect(r('pin="<secret:redacted> my-real-secret"')).toBe("pin=<redacted:secret>");
    expect(r("pin=<redacted:secret>123456")).toBe("pin=<redacted:secret>");
    expect(r('note_id="<note:00000000> My Private Diary"')).toBe("note_id=<redacted:note>");
    expect(r("Authorization: Bearer <secret:redacted>realshorttoken")).toBe(
      "Authorization: <redacted:secret>",
    );
    expect(r("Authorization: Bearer <secret:redacted> ok")).toBe(
      "Authorization: <redacted:secret> ok",
    );

    // HIGH-2: IP + secret co-located, and slash token glued to quoted field
    const ipSec = r("10.0.0.5,sk-ant-abcdefghijklmnopqrstuvwxyz123456");
    expect(ipSec).toBe("<redacted:addr>,<redacted:secret>");
    expect(r(ipSec)).toBe(ipSec);
    const ipBlob = r("10.0.0.5;deadbeefcafebabe1234567890abcdef0123456789");
    expect(ipBlob).toBe("<redacted:addr>;<redacted:secret>");
    const gluedPath = r('10.0.0.5/24note="My Secret Diary" ok');
    expect(gluedPath).not.toContain("Secret Diary");
    expect(gluedPath).toContain("<redacted:path>");
    expect(gluedPath).toContain(" ok");
    const gluedPath2 = r('foo/barpin="123456 secret"');
    expect(gluedPath2).not.toContain("123456");
    expect(gluedPath2).not.toContain("secret");

    // MEDIUM-1: Authorization header variants (and generic secret non-over-swallow)
    expect(
      r('Authorization: Digest username="alice", realm="corvux", nonce="123456", response="abcd1234" next=1'),
    ).toBe("Authorization: <redacted:secret> next=1");
    expect(r('Authorization: Bearer tok"note="Secret"')).toBe("Authorization: <redacted:secret>");
    expect(r("Authorization: Bearer tok,extra")).toBe("Authorization: <redacted:secret>");
    expect(r('{"error":"Authorization: Bearer \\"short\\""}')).toBe(
      '{"error":"Authorization: <redacted:secret>"}',
    );
    expect(r("Authorization: Bearer Basic dXNlcjpwYXNz")).toBe("Authorization: <redacted:secret>");
    expect(r('Authorization: "Bearer" short123 next=1')).toBe(
      "Authorization: <redacted:secret> next=1",
    );
    expect(r("Authorization: ApiKey short123")).toBe("Authorization: <redacted:secret>");
    expect(r("Authorization: OAuth short123")).toBe("Authorization: <redacted:secret>");
    expect(r("Authorization: Negotiate short123")).toBe("Authorization: <redacted:secret>");
    expect(r("Authorization: NTLM short123")).toBe("Authorization: <redacted:secret>");
    expect(
      r("Authorization: AWS4-HMAC-SHA256 Credential=AKIA123/us-east-1, Signature=deadbeef"),
    ).toBe("Authorization: <redacted:secret>");
    expect(r("password=token ok")).toBe("password=<redacted:secret> ok");
    expect(r("bearer abcd1234 ok")).toBe("bearer <redacted:secret> ok");
    expect(r("bearer token is missing")).toBe("bearer token is missing");

    // MEDIUM-7 & LOW-4: version/port, spaced-colon keys, apostrophe path, v2.0 folder
    expect(r("v10.0.0.5:4000")).toBe("v<redacted:addr>");
    expect(r("version 192.168.1.5:4000")).toBe("version <redacted:addr>");
    expect(r("v2_peer=192.168.1.5:4000")).toBe("v2_peer=<redacted:addr>");
    expect(r("192.168.1.5-prod")).toBe("<redacted:addr>-prod");
    expect(r("note_id: private-title")).toBe("note_id: <redacted:note>");
    expect(r("filename: Secret.pdf")).toBe("filename: <redacted:path>");
    expect(r("title: Hello World")).toBe("title: Hello World");
    expect(r(String.raw`saved Notes\Alice's Diary.md`)).not.toContain("Alice");
    expect(r(String.raw`C:\Users\Alice\Project v2.0 Secret`)).not.toContain("Secret");
    expect(r("\\\\\u00a0foo")).toBe("\\\\\u00a0foo");
    expect(r("\\\\\uFEFFfoo")).toBe("<redacted:path>");

    // LOW-1 & LOW-2: sensitive scope redacted; Symbol.toStringTag, huge keys & Error.message
    const { buildPayload } = await import("../../src/stores/bugReport");
    let tagCalls = 0;
    const taggedObj: Record<string, unknown> = { ok: 1 };
    Object.defineProperty(taggedObj, Symbol.toStringTag, {
      get() {
        tagCalls += 1;
        return "Custom";
      },
    });
    const manyKeys: Record<string, unknown> = {};
    for (let k = 0; k < 20_000; k++) manyKeys[`k${k}`] = undefined;
    const giantErr = new Error("e".repeat(2_000_000));
    const t0 = performance.now();
    const out = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        { ts: 0, level: "warn", scope: "C:\\Users\\Alice\\s\nINJECT", message: "m", details: taggedObj },
        { ts: 0, level: "info", scope: "s\nINJECT", message: "m2" },
        { ts: Number.NaN, level: "info", scope: "keys", message: "many", details: manyKeys },
        { ts: 1, level: "error", scope: "err", message: "big", details: giantErr },
      ],
    });
    expect(performance.now() - t0).toBeLessThan(500);
    expect(tagCalls).toBe(0);
    expect(out).not.toContain("Alice");
    expect(out).not.toContain("\nINJECT");
    expect(out).toContain("WARN  <redacted:path>: m");
    expect(out).toContain("INFO  s INJECT: m2");
    expect(out).toContain("invalid-ts");
    expect(out).toContain("[omitted: ");
  });

  it("D01: masks explicit access-key fields across spellings, quotes, JSON, lengths, and clipboard payload", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const longVal = "SyntheticLongAccessKeyValue_0123456789abcdefghijklmnopqrstuvwxyz";
    const cases: Array<[string, string, string[]]> = [
      ["access_key=DemoOnlyValue", "access_key=<redacted:secret>", ["DemoOnlyValue", "DemoOnly", "OnlyValue"]],
      ['access_key="DemoOnlyValue"', "access_key=<redacted:secret>", ["DemoOnlyValue", "DemoOnly", "OnlyValue"]],
      ["access_key='DemoOnlyValue'", "access_key=<redacted:secret>", ["DemoOnlyValue", "DemoOnly", "OnlyValue"]],
      ['{"access_key":"DemoOnlyValue","next":1}', '{"access_key":<redacted:secret>,"next":1}', ["DemoOnlyValue", "DemoOnly", "OnlyValue"]],
      ["access-key=DemoOnlyValue next=1", "access-key=<redacted:secret> next=1", ["DemoOnlyValue", "DemoOnly", "OnlyValue"]],
      [
        "Access_Key=DemoOnlyValue ACCESS-KEY=ab12 next=1",
        "Access_Key=<redacted:secret> ACCESS-KEY=<redacted:secret> next=1",
        ["DemoOnlyValue", "DemoOnly", "OnlyValue", "ab12"],
      ],
      [
        `AccessKey=DemoOnlyValue aws_access_key=${longVal} s3-access-key=DemoS3Only next=1`,
        "AccessKey=<redacted:secret> aws_access_key=<redacted:secret> s3-access-key=<redacted:secret> next=1",
        ["DemoOnlyValue", "SyntheticLongAccessKeyValue", "0123456789", "DemoS3Only", "S3Only"],
      ],
      ["access_key=ab12 next=1 key_count=3", "access_key=<redacted:secret> next=1 key_count=3", ["ab12"]],
      ["key_count=3", "key_count=3", []],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked ${frag}`).not.toContain(frag);
      }
      expect(r(once), `idempotent: ${input}`).toBe(once);
    }
    // Preserve an existing backend or frontend mask on a second pass.
    expect(r("access_key=<secret:redacted> next=1")).toBe("access_key=<secret:redacted> next=1");
    expect(r("access_key=<redacted:secret> next=1")).toBe("access_key=<redacted:secret> next=1");

    // Default clipboard payload path.
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts: 1,
          level: "warn",
          scope: "test",
          message: `access_key=DemoOnlyValue access-key="DemoOnlyQuoted" {"Access_Key":"${longVal}","next":1} aws_access_key=Short9 key_count=3`,
        },
        {
          ts: 2,
          level: "info",
          scope: "test",
          message: "access_key=<secret:redacted> next=1",
        },
      ],
    });
    for (const frag of [
      "DemoOnlyValue",
      "DemoOnly",
      "OnlyValue",
      "DemoOnlyQuoted",
      "OnlyQuoted",
      "SyntheticLongAccessKeyValue",
      "0123456789",
      "Short9",
    ]) {
      expect(payload, `payload leaked ${frag}`).not.toContain(frag);
    }
    expect(payload).toContain("key_count=3");
    expect(payload).toContain("next=1");
    expect(payload).toContain("access_key=<redacted:secret>");
    expect(payload).toContain("access_key=<secret:redacted>");
    expect(r(payload)).toContain("access_key=<secret:redacted>");
  });

  it("D02: redacts authorization credentials next to an existing mask across forms and clipboard payload", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const cases: Array<[string, string, string[]]> = [
      // Both mask formats, joined scheme, with and without trailing safe field
      ["Authorization: <secret:redacted>Bearer short123", "Authorization: <redacted:secret>", ["short123", "short"]],
      ["Authorization: <redacted:secret>Bearer short123", "Authorization: <redacted:secret>", ["short123", "short"]],
      [
        "Authorization: <secret:redacted>Bearer short123 next=1",
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        "Authorization: <redacted:secret>Bearer short123 next=1",
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      // Spaced scheme (including short alpha credential that Pass 2 alone would miss)
      [
        "Authorization: <secret:redacted> Bearer tok next=1",
        "Authorization: <redacted:secret> next=1",
        ["tok"],
      ],
      [
        "Authorization: <redacted:secret> Bearer short123 next=1",
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      // Quoted & escaped forms
      [
        'Authorization: "<secret:redacted>"Bearer short123 next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        'Authorization: "<secret:redacted>" Bearer short123 next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        'Authorization: <secret:redacted>"Bearer" "short123" next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        'Authorization: \\"<secret:redacted>\\"Bearer short123 next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        'Authorization: \\"<secret:redacted>\\" Bearer short123 next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      [
        '{"error":"Authorization: <secret:redacted>Bearer \\"short123\\""}',
        '{"error":"Authorization: <redacted:secret>"}',
        ["short123", "short"],
      ],
      [
        '{"error":"Authorization: <secret:redacted>\\"short123\\""}',
        '{"error":"Authorization: <redacted:secret>"}',
        ["short123", "short"],
      ],
      // Multi-parameter Digest scheme next to a mask
      [
        'Authorization: <secret:redacted>Digest username="alice", response="abcd1234" next=1',
        "Authorization: <redacted:secret> next=1",
        ["alice", "abcd1234"],
      ],
      [
        'Authorization: <secret:redacted> Digest username="alice", response="abcd1234" next=1',
        "Authorization: <redacted:secret> next=1",
        ["alice", "abcd1234"],
      ],
      [
        'Authorization: Digest <secret:redacted>, response="abcd1234" next=1',
        "Authorization: <redacted:secret> next=1",
        ["abcd1234"],
      ],
      [
        'Authorization: Bearer <secret:redacted> Bearer short123 next=1',
        "Authorization: <redacted:secret> next=1",
        ["short123", "short"],
      ],
      // Existing masks alone remain intact and safe trailing text stays readable
      ["Authorization: <secret:redacted> next=1", "Authorization: <secret:redacted> next=1", []],
      ["Authorization: <redacted:secret> ok", "Authorization: <redacted:secret> ok", []],
      ['{"Authorization":"<secret:redacted>","next":1}', '{"Authorization":"<secret:redacted>","next":1}', []],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked ${frag}`).not.toContain(frag);
      }
      const twice = r(once);
      expect(twice, `idempotent: ${input}`).toBe(once);
    }

    // Default clipboard payload path + two-pass stability.
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts: 1,
          level: "warn",
          scope: "sync",
          message: "Authorization: <secret:redacted>Bearer short123 next=1",
        },
        {
          ts: 2,
          level: "warn",
          scope: "sync",
          message:
            'Authorization: <redacted:secret> Bearer tok Authorization: \\"<secret:redacted>\\"Bearer esc999 next=1',
        },
        {
          ts: 3,
          level: "warn",
          scope: "sync",
          message:
            'Authorization: <secret:redacted>Digest username="alice", response="abcd1234" next=1',
        },
      ],
    });
    for (const frag of ["short123", "short", "tok", "esc999", "alice", "abcd1234"]) {
      expect(payload, `payload leaked ${frag}`).not.toContain(frag);
    }
    expect(payload).toContain("Authorization: <redacted:secret> next=1");
    const line1 = payload.split("\n").find((l) => l.includes("Authorization: <redacted:secret> next=1")) ?? "";
    expect(r(line1)).toBe(r(r(line1)));
  });

  it("D03: masks device_name, peer_name, old_title, new_title, source_note, and target_note across formats and structured details", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const cases: Array<[string, string, string[]]> = [
      [
        "device_name=ExampleDevice peer_name=ExamplePeer",
        "device_name=<redacted:addr> peer_name=<redacted:addr>",
        ["ExampleDevice", "ExamplePeer"],
      ],
      [
        'old_title="Example Title" new_title="Next Title"',
        "old_title=<redacted:note> new_title=<redacted:note>",
        ["Example Title", "Next Title"],
      ],
      [
        "source_note=ExampleOne target_note=ExampleTwo",
        "source_note=<redacted:note> target_note=<redacted:note>",
        ["ExampleOne", "ExampleTwo"],
      ],
      [
        '{"device_name":"Example Device","peer_name":"Café Peer","old_title":"日記 Title","new_title":"Next Title","source_note":"ExampleOne","target_note":"ExampleTwo","device_count":2,"status":"connected"}',
        '{"device_name":<redacted:addr>,"peer_name":<redacted:addr>,"old_title":<redacted:note>,"new_title":<redacted:note>,"source_note":<redacted:note>,"target_note":<redacted:note>,"device_count":2,"status":"connected"}',
        ["Example Device", "Café Peer", "日記 Title", "Next Title", "ExampleOne", "ExampleTwo"],
      ],
      [
        "device_name: ExampleDevice peer_name: CaféPeer device_count=2",
        "device_name: <redacted:addr> peer_name: <redacted:addr> device_count=2",
        ["ExampleDevice", "CaféPeer"],
      ],
      [
        "old_title: ExampleTitle target_note: ExampleTwo status=ok",
        "old_title: <redacted:note> target_note: <redacted:note> status=ok",
        ["ExampleTitle", "ExampleTwo"],
      ],
      [
        'device-name=ExampleDevice Peer_Name="Example Peer" device_count=2',
        "device-name=<redacted:addr> Peer_Name=<redacted:addr> device_count=2",
        ["ExampleDevice", "Example Peer"],
      ],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked ${frag}`).not.toContain(frag);
      }
      expect(r(once), `idempotent: ${input}`).toBe(once);
    }

    // Default clipboard payload path with structured details, timestamps, status, and intact user text.
    const ts = Date.UTC(2026, 11, 21, 10, 0, 0);
    const payload = buildPayload({
      headline: "Sync rename bug for ExampleUserNote",
      userDescription: "I renamed my own note My User Description Note and saw status=connected.",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts,
          level: "warn",
          scope: "sync",
          message:
            'device_name=ExampleDevice peer_name=ExamplePeer old_title="Example Title" new_title="Next Title" source_note=ExampleOne target_note=ExampleTwo device_count=2 status=connected',
          details: {
            device_name: "Structured Laptop",
            peer_name: "Café Phone",
            old_title: "日記 Old",
            new_title: "日記 New",
            source_note: "PrivateSource",
            target_note: "PrivateTarget",
            device_count: 2,
            status: "connected",
          },
        },
      ],
    });
    for (const frag of [
      "ExampleDevice",
      "ExamplePeer",
      "Example Title",
      "Next Title",
      "ExampleOne",
      "ExampleTwo",
      "Structured Laptop",
      "Café Phone",
      "日記 Old",
      "日記 New",
      "PrivateSource",
      "PrivateTarget",
    ]) {
      expect(payload, `payload leaked ${frag}`).not.toContain(frag);
    }
    expect(payload).toContain("device_count=2");
    expect(payload).toContain('"device_count":2');
    expect(payload).toContain("status=connected");
    expect(payload).toContain("2026-12-21T10:00:00");
    expect(payload).toContain("Sync rename bug for ExampleUserNote");
    expect(payload).toContain("I renamed my own note My User Description Note and saw status=connected.");
  });

  it("D04: masks entire quoted paths (Unix, Windows, relative, apostrophes, Unicode, escaped, unclosed) while keeping prose readable", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const cases: Array<[string, string, string[]]> = [
      // Exact case from D04
      [
        'opening "/home/example/Documents/Synthetic Example Notes Draft One.md"',
        'opening "<redacted:path>"',
        ["home", "example", "Documents", "Synthetic", "Example", "Notes", "Draft", "One.md", ".md"],
      ],
      [
        'opening "/home/example/Documents/Synthetic Example Notes Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Synthetic", "Draft", "One.md", ".md"],
      ],
      // Home/dot/parent-relative Unix paths > 4 words (with and without extension)
      [
        'opening "~/Documents/Synthetic Example Notes Draft One" next=1',
        'opening "<redacted:path>" next=1',
        ["Synthetic", "Example", "Notes", "Draft", "One"],
      ],
      [
        'opening "./Synthetic Example Notes Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Synthetic", "Example", "Notes", "Draft", "One.md", ".md"],
      ],
      [
        'opening "../Synthetic Example Notes Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Synthetic", "Example", "Notes", "Draft", "One.md", ".md"],
      ],
      // Relative Unix & Windows paths > 4 words, apostrophes (straight, escaped, plural possessive), Unicode
      [
        'opening "Notes/Synthetic Example Notes Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Notes", "Synthetic", "Example", "Draft", "One.md", ".md"],
      ],
      [
        'opening "Notes/Projects/Archive/Synthetic Example Notes Draft One" next=1',
        'opening "<redacted:path>" next=1',
        ["Notes", "Projects", "Archive", "Synthetic", "Draft", "One"],
      ],
      [
        'opening "Notes/Alice\'s Very Long Secret Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Alice", "Secret", "Draft", "One.md", ".md"],
      ],
      [
        "opening 'Notes/Alice\\'s Very Long Secret Draft One.md' next=1",
        "opening '<redacted:path>' next=1",
        ["Alice", "Secret", "Draft", "One.md", ".md"],
      ],
      [
        'opening "Notes\\Alice\'s Very Long Secret Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Alice", "Secret", "Draft", "One.md", ".md"],
      ],
      [
        'opening "Notes\\Users\' Very Long Secret Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Users", "Secret", "Draft", "One.md", ".md"],
      ],
      [
        'opening "C:\\Users\\Café\\Synthetic Example Notes Draft One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Café", "Synthetic", "Draft", "One.md", ".md"],
      ],
      [
        'opening "/home/example/Documents/日記 Synthetic Draft Notes One.md" next=1',
        'opening "<redacted:path>" next=1',
        ["日記", "Synthetic", "Draft", "One.md", ".md"],
      ],
      // Escaped quotes inside a quoted path & JSON-escaped quoted path
      [
        'opening "Notes/Alice \\"Draft\\" One Two Three Four.md" next=1',
        'opening "<redacted:path>" next=1',
        ["Alice", "Draft", "Three", "Four.md", ".md"],
      ],
      [
        '{"msg":"opening \\"/home/example/Documents/Synthetic Example Notes Draft One.md\\" next=1"}',
        '{"msg":"opening \\"<redacted:path>\\" next=1"}',
        ["example", "Synthetic", "Draft", "One.md", ".md"],
      ],
      // Missing closer (unclosed quote): conservative to end of line, does not bleed across newline
      [
        'opening "/home/example/Documents/Synthetic Example Notes Draft One.md next=1\nafter=ok',
        'opening "<redacted:path>\nafter=ok',
        ["example", "Synthetic", "Draft", "One.md", ".md"],
      ],
      // Ordinary quoted prose stays readable (Pass 2 still masks single `a/b`
      // tokens like `and/or` and `read/write` without swallowing the sentence).
      [
        'note "ordinary quoted text without any slashes stays intact" next=1',
        'note "ordinary quoted text without any slashes stays intact" next=1',
        [],
      ],
      [
        'note "and/or we can retry this operation tomorrow morning" next=1',
        'note <redacted:path> we can retry this operation tomorrow morning" next=1',
        [],
      ],
      [
        'note "choose yes / no and continue with the setup" next=1',
        'note "choose yes / no and continue with the setup" next=1',
        [],
      ],
      [
        'note "the read/write rate dropped during peak load today" next=1',
        'note "the <redacted:path> rate dropped during peak load today" next=1',
        [],
      ],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked ${frag}`).not.toContain(frag);
      }
      expect(r(once), `idempotent: ${input}`).toBe(once);
    }

    // Default clipboard payload path check.
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts: 1,
          level: "warn",
          scope: "files",
          message: 'opening "/home/example/Documents/Synthetic Example Notes Draft One.md" next=1',
        },
        {
          ts: 2,
          level: "info",
          scope: "files",
          message: 'note "choose yes / no and continue with the setup" next=1',
        },
      ],
    });
    for (const frag of ["example", "Documents", "Synthetic", "Draft", "One.md"]) {
      expect(payload, `payload leaked ${frag}`).not.toContain(frag);
    }
    expect(payload).toContain('opening "<redacted:path>" next=1');
    expect(payload).toContain('note "choose yes / no and continue with the setup" next=1');
  });

  it("D05: masks percent-encoded paths and secrets (1x, 2x, malformed, separators) while keeping ordinary URLs and safe fields", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const decodeFully = (s: string): string => {
      let cur = s;
      for (let i = 0; i < 4; i++) {
        const next = cur.replace(/%([0-9A-Fa-f]{2})/g, (_, h) => String.fromCharCode(parseInt(h, 16)));
        if (next === cur) break;
        cur = next;
      }
      return cur;
    };

    const cases: Array<[string, string, string[]]> = [
      // Exact case from D05 (1x encoding)
      [
        "opened %2Fhome%2Fdemo%2FQuiet%20Notes%2Fsample.md",
        "opened <redacted:path>",
        ["home", "demo", "Quiet", "Notes", "sample.md"],
      ],
      [
        "opened %2Fhome%2Fdemo%2FQuiet%20Notes%2Fsample.md next=1",
        "opened <redacted:path> next=1",
        ["home", "demo", "Quiet", "Notes", "sample.md"],
      ],
      // 2x encoding
      [
        "opened %252Fhome%252Fdemo%252FQuiet%2520Notes%252Fsample.md next=1",
        "opened <redacted:path> next=1",
        ["home", "demo", "Quiet", "Notes", "sample.md"],
      ],
      // Windows encoded paths (1x and 2x) and relative backslash
      [
        "opened C%3A%5CUsers%5CAlice%5CDiary.md next=1",
        "opened <redacted:path> next=1",
        ["Users", "Alice", "Diary.md"],
      ],
      [
        "opened C%253A%255CUsers%255CAlice%255CDiary.md next=1",
        "opened <redacted:path> next=1",
        ["Users", "Alice", "Diary.md"],
      ],
      [
        "opened Notes%5CAlice%5CDiary.md next=1",
        "opened <redacted:path> next=1",
        ["Notes", "Alice", "Diary.md"],
      ],
      // Malformed escapes (%ZZ, truncated %2)
      [
        "opened %2Fhome%2Fdemo%2FQuiet%20Notes%2Fsample.md%ZZ next=1",
        "opened <redacted:path> next=1",
        ["home", "demo", "Quiet", "Notes", "sample.md"],
      ],
      [
        "opened %2Fhome%2Fdemo%2FQuiet%20Notes%2Fsample.md%2 next=1",
        "opened <redacted:path> next=1",
        ["home", "demo", "Quiet", "Notes", "sample.md"],
      ],
      // Encoded field separators & secret-bearing fields
      [
        "note_id%3Dprivate-title next=1",
        "note_id%3D<redacted:note> next=1",
        ["private-title", "private"],
      ],
      [
        "access_key%3DDemoOnlyValue%20next%3D1",
        "access_key%3D<redacted:secret>%20next%3D1",
        ["DemoOnlyValue", "DemoOnly"],
      ],
      [
        "pin%253D123456 next=1",
        "pin%253D<redacted:secret> next=1",
        ["123456"],
      ],
      [
        "token%3Dshort-secret%2Cnext%3D1",
        "token%3D<redacted:secret>%2Cnext%3D1",
        ["short-secret"],
      ],
      [
        "Authorization%3A%20Bearer%20short123%20next%3D1",
        "Authorization%3A%20<redacted:secret>%20next%3D1",
        ["short123", "short"],
      ],
      [
        "%7B%22access_key%22%3A%22DemoOnlyValue%22%2C%22next%22%3A1%7D",
        "%7B%22access_key%22%3A<redacted:secret>%2C%22next%22%3A1%7D",
        ["DemoOnlyValue", "DemoOnly"],
      ],
      [
        "sk%2Dant%2Dabcdefghijklmnopqrstuvwxyz123456 next=1",
        "<redacted:secret> next=1",
        ["sk-ant-", "abcdefghijklmnopqrstuvwxyz"],
      ],
      [
        "url=https%3A%2F%2Fexample.com%2Fopen%3Fpath%3D%2Fhome%2Fdemo%2Fsample.md next=1",
        "url=https%3A%2F%2Fexample.com%2Fopen%3Fpath%3D<redacted:path> next=1",
        ["home", "demo", "sample.md"],
      ],
      // Ordinary URL text stays readable
      [
        "url=https%3A%2F%2Fexample.com%2Fdocs%3Fpage%3D2 next=1",
        "url=https%3A%2F%2Fexample.com%2Fdocs%3Fpage%3D2 next=1",
        [],
      ],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      const decoded = decodeFully(once);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked raw ${frag}`).not.toContain(frag);
        expect(decoded, `${input} leaked decoded ${frag}`).not.toContain(frag);
      }
      expect(r(once), `idempotent: ${input}`).toBe(once);
    }

    // Decode-depth limit (> 4 rounds) remains bounded and does not loop or crash.
    const deep = "%252525252Fhome%252525252Fdemo%252525252Fsample.md";
    expect(r(deep)).toBe(deep);

    // Default clipboard payload path check.
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts: 1,
          level: "warn",
          scope: "files",
          message:
            "opened %2Fhome%2Fdemo%2FQuiet%20Notes%2Fsample.md access_key%3DDemoOnlyValue next=1",
        },
        {
          ts: 2,
          level: "info",
          scope: "http",
          message: "url=https%3A%2F%2Fexample.com%2Fdocs%3Fpage%3D2 next=1",
        },
      ],
    });
    const decodedPayload = decodeFully(payload);
    for (const frag of ["Quiet", "Notes", "sample.md", "DemoOnlyValue"]) {
      expect(payload, `payload leaked raw ${frag}`).not.toContain(frag);
      expect(decodedPayload, `payload leaked decoded ${frag}`).not.toContain(frag);
    }
    expect(payload).toContain("opened <redacted:path> access_key%3D<redacted:secret> next=1");
    expect(payload).toContain("url=https%3A%2F%2Fexample.com%2Fdocs%3Fpage%3D2 next=1");
  });

  it("D06: masks address lists behind version labels while keeping single versions, OIDs, and releases readable", async () => {
    const r = await redact();
    const { buildPayload } = await import("../../src/stores/bugReport");
    const cases: Array<[string, string, string[]]> = [
      // Exact case from D06
      ["version 192.168.1.5,10.0.0.9", "version <redacted:addr>,<redacted:addr>", ["192.168.1.5", "10.0.0.9"]],
      // Comma/semicolon (tight and spaced)
      ["version 192.168.1.5;10.0.0.9", "version <redacted:addr>;<redacted:addr>", ["192.168.1.5", "10.0.0.9"]],
      ["version 192.168.1.5, 10.0.0.9", "version <redacted:addr>, <redacted:addr>", ["192.168.1.5", "10.0.0.9"]],
      ["version 192.168.1.5; 10.0.0.9", "version <redacted:addr>; <redacted:addr>", ["192.168.1.5", "10.0.0.9"]],
      ["version=192.168.1.5,10.0.0.9", "version=<redacted:addr>,<redacted:addr>", ["192.168.1.5", "10.0.0.9"]],
      // JSON arrays & bracketed lists
      ['version ["192.168.1.5","10.0.0.9"]', 'version ["<redacted:addr>","<redacted:addr>"]', ["192.168.1.5", "10.0.0.9"]],
      ['version ["192.168.1.5", "10.0.0.9"]', 'version ["<redacted:addr>", "<redacted:addr>"]', ["192.168.1.5", "10.0.0.9"]],
      ['{"version":["192.168.1.5","10.0.0.9"]}', '{"version":["<redacted:addr>","<redacted:addr>"]}', ["192.168.1.5", "10.0.0.9"]],
      ["version [192.168.1.5,10.0.0.9]", "version [<redacted:addr>,<redacted:addr>]", ["192.168.1.5", "10.0.0.9"]],
      // Ports & mixed loopback
      ["version 192.168.1.5:4000,10.0.0.9", "version <redacted:addr>,<redacted:addr>", ["192.168.1.5", "10.0.0.9", "4000"]],
      ["version 192.168.1.5,127.0.0.1", "version <redacted:addr>,127.0.0.1", ["192.168.1.5"]],
      // Neighbouring version text & labelled versions stay readable
      [
        "version 192.168.1.5,10.0.0.9 v1.2.3.4 release 2.3.4.5",
        "version <redacted:addr>,<redacted:addr> v1.2.3.4 release 2.3.4.5",
        ["192.168.1.5", "10.0.0.9"],
      ],
      [
        "v1.2.3.4 version 1.2.3.4 version 1.2.3.4.5.6 oid 1.2.840.113549.1.1.11 release 1.2.3.4 1.2.3.4-rc1 1.2.3.4+build.7",
        "v1.2.3.4 version 1.2.3.4 version 1.2.3.4.5.6 oid 1.2.840.113549.1.1.11 release 1.2.3.4 1.2.3.4-rc1 1.2.3.4+build.7",
        [],
      ],
      ["version 1.2.3.4, v2.3.4.5", "version 1.2.3.4, v2.3.4.5", []],
      ["version 1.2.3.4, release 2.3.4.5", "version 1.2.3.4, release 2.3.4.5", []],
      // Existing 5-part ambiguous policy untouched
      ["1.2.3.4.5", "1.2.3.4.5", []],
    ];
    for (const [input, expected, forbidden] of cases) {
      const once = r(input);
      expect(once, input).toBe(expected);
      for (const frag of forbidden) {
        expect(once, `${input} leaked ${frag}`).not.toContain(frag);
      }
      expect(r(once), `idempotent: ${input}`).toBe(once);
    }

    // Long chain stays fast and still masks trailing address.
    const t0 = performance.now();
    const chainOut = r("1.".repeat(2_000) + "10.0.0.5");
    expect(performance.now() - t0).toBeLessThan(250);
    expect(chainOut).not.toContain("10.0.0.5");

    // Default clipboard payload path check.
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        {
          ts: 1,
          level: "warn",
          scope: "sync",
          message: "version 192.168.1.5,10.0.0.9 release 1.2.3.4",
        },
      ],
    });
    expect(payload).not.toContain("192.168.1.5");
    expect(payload).not.toContain("10.0.0.9");
    expect(payload).toContain("version <redacted:addr>,<redacted:addr> release 1.2.3.4");
  });

  it("D07: uses generic >8192 notice for fast-rejected Unicode messages/details and keeps exact counts when known", async () => {
    const { log } = await import("../../src/lib/log");
    const { buildPayload } = await import("../../src/stores/bugReport");
    const { MAX_ENTRY_BYTES, omittedOverLimitText, omittedText } = await import(
      "../../src/lib/diagnostic-limits"
    );
    const generic = omittedOverLimitText();
    expect(generic).toBe(`[omitted: >${MAX_ENTRY_BYTES} bytes, over the 8 KiB log-entry limit]`);

    const emoji = "🙂".repeat(5_000); // 10,000 UTF-16 units, 20,000 UTF-8 bytes
    const exactEmoji = "🙂".repeat(2_048); // exactly 8,192 UTF-8 bytes
    const overTwoByte = "é".repeat(4_097); // 4,097 UTF-16 units (no fast reject), 8,194 UTF-8 bytes

    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      log.reset();
      log.warn("unicode", emoji);
      log.warn("unicode", "m", emoji);
      log.warn("unicode", "m", new Error(emoji));
      log.warn("unicode", overTwoByte);
      log.warn("unicode", "m", overTwoByte);
      log.warn("unicode", exactEmoji);
      const entries = log.drain();

      expect(entries[0].message).toBe(generic);
      expect(entries[0].message).not.toContain("10000 bytes");
      expect(entries[1].message).toBe(generic);
      expect(entries[1].message).not.toContain("10006 bytes");
      expect(entries[1].details).toBeUndefined();
      expect(entries[2].message).toBe(generic);
      expect(entries[2].details).toBeUndefined();
      expect(entries[3].message).toBe(omittedText(8_194));
      expect(entries[4].message).toBe(omittedText(1 + 5 + 8_194));
      expect(entries[5].message).toBe(exactEmoji);
    } finally {
      errSpy.mockRestore();
      warnSpy.mockRestore();
      log.reset();
    }

    // Same contract in renderBoundedLogEntry / buildPayload directly (unrecorded entries).
    const payload = buildPayload({
      headline: "Bug report",
      userDescription: "",
      report: { text: "x", app_version: "0.1.1", os: "test", arch: "test", log_count: 0 },
      frontendLogs: [
        { ts: 1, level: "warn", scope: "msg", message: emoji },
        { ts: 2, level: "warn", scope: "str", message: "m", details: emoji },
        { ts: 3, level: "warn", scope: "err", message: "m", details: new Error(emoji) },
        { ts: 4, level: "warn", scope: "exactm", message: overTwoByte },
        { ts: 5, level: "warn", scope: "exactd", message: "m", details: overTwoByte },
        { ts: 6, level: "warn", scope: "fit", message: exactEmoji },
      ],
    });
    expect(payload).not.toContain("10000 bytes");
    expect(payload).not.toContain("10006 bytes");
    expect(payload).not.toContain("🙂".repeat(100) + "🙂".repeat(100) + "🙂".repeat(2000));
    expect(payload).toContain(`WARN  msg: ${generic}`);
    expect(payload).toContain(`WARN  str: ${generic}`);
    expect(payload).toContain(`WARN  err: ${generic}`);
    expect(payload).toContain(`WARN  exactm: ${omittedText(8_194)}`);
    expect(payload).toContain(`WARN  exactd: ${omittedText(1 + 5 + 8_194)}`);
    expect(payload).toContain(`WARN  fit: ${exactEmoji}`);
  });
});
