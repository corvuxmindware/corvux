/**
 * I07 (2026-12-22): diagnostic report privacy — the two open findings from
 * the I06 independent reviews. The renderer redactor is the TWIN of the Rust
 * one in `src-tauri/src/diagnostics.rs`; the same synthetic inputs are pinned
 * there (`i07_*` tests) and in `tests/fixtures/redaction-parity.json`.
 *
 *  - Finding 1: a camelCase key (`oldPath`, `accessToken`, `displayName`,
 *    `noteTitle`) was only lowercased, so it matched no list and its value
 *    stayed readable in both twins.
 *  - Finding 2: a file name with no directory separator, an attachment name,
 *    a multi-word device name, and the frontend log lines that carried them
 *    (`tabs.ts`, `App.tsx`, `attachments.ts`, `sync.ts`) were not redacted.
 *
 * The last block records entries in the shapes those producers logged BEFORE
 * the fix, then builds the default report from them: what is already in the
 * ring must be covered, not only what the fixed producers write from now on.
 *
 * Synthetic names only.
 */

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { log } from "../../src/lib/log";
import { mockInvoke } from "./setup";

/** Rust writes `<path:1a2b3c4d>` for a keyed digest; this side `<redacted:path>`. */
function normalize(out: string): string {
  return out
    .replace(/<redacted:(path|note|secret|addr)>/g, "<$1>")
    .replace(/<(path|note):[0-9a-fA-F]{8}>/g, "<$1>")
    .replace(/<(secret|addr):redacted>/g, "<$1>");
}

async function redact(): Promise<(input: string) => string> {
  // Dynamic import, as the sibling tests do: the store module reads
  // `navigator` and the mocked IPC bridge at load time.
  const mod = await import("../../src/stores/bugReport");
  return mod.redactDiagnosticText;
}

let clipboard = "";

function installClipboard(): void {
  clipboard = "";
  Object.defineProperty(navigator, "clipboard", {
    value: {
      writeText: vi.fn(async (text: string) => {
        clipboard = text;
      }),
    },
    configurable: true,
  });
  vi.spyOn(window, "open").mockImplementation(() => null);
}

describe("I07 — camelCase keys are redacted like snake case (finding 1)", () => {
  const cases: ReadonlyArray<readonly [string, string]> = [
    // The four keys from the finding, `key=value`.
    [String.raw`oldPath=C:\Users\Example\Roost\Old Draft.md next=1`, "oldPath=<path> next=1"],
    ["accessToken=abcdefghijklmnopqrst next=1", "accessToken=<secret> next=1"],
    ["displayName=Sample Device next=1", "displayName=<addr> next=1"],
    [`noteTitle="Example Title" next=1`, "noteTitle=<note> next=1"],
    // The same keys in snake and kebab case.
    [String.raw`old_path=C:\Users\Example\Roost\Old Draft.md next=1`, "old_path=<path> next=1"],
    ["access_token=abcdefghijklmnopqrst next=1", "access_token=<secret> next=1"],
    ["display_name=Sample Device next=1", "display_name=<addr> next=1"],
    [`note-title="Example Title" next=1`, "note-title=<note> next=1"],
    // Quoted values and spaced colons.
    [String.raw`oldPath: "C:\Users\Example\Roost\Old Draft.md" ok`, "oldPath: <path> ok"],
    ["accessToken: abcdefghijklmnopqrst", "accessToken: <secret>"],
    ["displayName: Sample Device", "displayName: <addr>"],
    ["noteTitle: Example Title", "noteTitle: <note>"],
    // As a logged details object arrives (JSON).
    [
      JSON.stringify({
        oldPath: "C:\\Users\\Example\\Roost\\Old Draft.md",
        accessToken: "abcdefghijklmnopqrst",
        displayName: "Sample Device",
        noteTitle: "Example Title",
        attempt: 2,
      }),
      '{"oldPath":<path>,"accessToken":<secret>,"displayName":<addr>,"noteTitle":<note>,"attempt":2}',
    ],
    // Adjacent fields: the next key ends the value.
    [
      'accessToken=abcdefghijklmnopqrst,displayName=Sample Device;noteTitle="Example Title"',
      "accessToken=<secret>,displayName=<addr>;noteTitle=<note>",
    ],
    [
      "oldPath=/home/example/Roost/Notes accessToken=abcdefghijklmnopqrst",
      "oldPath=<path> accessToken=<secret>",
    ],
  ];

  it("masks every value and stays idempotent", async () => {
    const r = await redact();
    for (const [raw, want] of cases) {
      const got = normalize(r(raw));
      expect(got, `raw: ${raw}`).toBe(want);
      expect(normalize(r(r(raw))), `not idempotent: ${raw}`).toBe(got);
    }
  });
});

describe("I07 — file names without a separator and device names (finding 2)", () => {
  const cases: ReadonlyArray<readonly [string, string]> = [
    // A file name with no directory separator, in the shapes the frontend
    // logged before I07.
    ["reloadTabFromDisk(Private Diary.md) failed", "reloadTabFromDisk(<note>) failed"],
    ["failed to load image: Holiday Photo.jpg", "failed to load image: <note>"],
    // `(abs=` goes with the path: a token that holds a path is ONE path (the
    // rule before I07), and the name after it is the file's.
    [
      "delete audio failed: Voice Memo.m4a (abs=/Users/example/Roost/Voice Memo.m4a)",
      "delete audio failed: <note> <path> <note>)",
    ],
    // Alone, quoted, in a list, with a line number.
    ["opened Diary.md", "<note>"],
    [`failed "Private Diary.md", retrying`, `failed "<note>", retrying`],
    ["missing [A.md, B.md]", "missing [<note>, <note>]"],
    ["read Diary.md:12", "<note>:12"],
    // An attachment by name, with words in front of it.
    ["could not embed Holiday Photo.jpg in note", "could not <note> in note"],
    // Multi-word device names behind a name key.
    ["device_name=Sample Device code=timeout", "device_name=<addr> code=timeout"],
    ["display_name: Sample Device", "display_name: <addr>"],
    [`peer_name="Sample Device" state=down`, "peer_name=<addr> state=down"],
    ["device_name=Sample Device", "device_name=<addr>"],
    ["deviceName=Sam's Tablet Pro", "deviceName=<addr>"],
    // A value an older redactor cut at the first space.
    ["display_name=<addr:redacted> Device code=timeout", "display_name=<addr> code=timeout"],
  ];

  it("masks every private value and stays idempotent", async () => {
    const r = await redact();
    for (const [raw, want] of cases) {
      const got = normalize(r(raw));
      expect(got, `raw: ${raw}`).toBe(want);
      expect(normalize(r(r(raw))), `not idempotent: ${raw}`).toBe(got);
    }
  });

  it("keeps program files, hosts, versions and counts readable", async () => {
    const r = await redact();
    const readable = [
      "failed to read Cargo.toml",
      "config package.json invalid",
      "skipped Info.plist",
      "relay relay.example.net:443 ok",
      "user someone@example.com denied",
      "version 1.2.3.4 build 5",
      "has_pin=true attempts=3",
      "note=3 files",
      "device_name=unknown code=timeout",
      "device_count=2 status=connected",
    ];
    for (const raw of readable) expect(r(raw), `over-redacted: ${raw}`).toBe(raw);
  });
});

describe("I07 — the default report built from older log entries", () => {
  beforeEach(() => {
    log.reset();
    installClipboard();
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

  it("holds no private value from entries logged before the producer fix", async () => {
    // Verbatim pre-I07 message shapes, already in the ring.
    log.warn("tabs", "reloadTabFromDisk(Private Diary.md) failed");
    log.error("attachments", "failed to load image: Holiday Photo.jpg");
    log.error(
      "app",
      "delete audio failed: Voice Memo.m4a (abs=/Users/example/Roost/Voice Memo.m4a)",
    );
    log.warn("sync", "sync status display_name=Sample Device code=timeout");
    log.info("startup", "loaded settings");

    const { bugReportStore } = await import("../../src/stores/bugReport");
    bugReportStore.show({ kind: "manual" });
    const result = await bugReportStore.submit("Sync stopped after an update.");

    expect(result.copied).toBe(true);
    for (const frag of [
      "Private Diary",
      "Diary.md",
      "Holiday Photo",
      "Photo.jpg",
      "Voice Memo",
      "Memo.m4a",
      "/Users/example",
      "Sample Device",
    ]) {
      expect(clipboard, `leaked ${frag}`).not.toContain(frag);
    }
    for (const keep of [
      "## Frontend Logs (last 5 entries)",
      "reloadTabFromDisk(",
      "tabs: ",
      "failed to load image:",
      "delete audio failed:",
      "<redacted:path>",
      "display_name=",
      "code=timeout",
      "startup: loaded settings",
      "Sync stopped after an update.",
    ]) {
      expect(clipboard, `lost ${keep}`).toContain(keep);
    }
  });

  // The producers themselves are pinned by the D10 source ratchet
  // (`sync_invariants.rs`); this pins the shape they use now.
  it("masks a path passed as structured details, the shape the producers use", async () => {
    const { bugReportStore } = await import("../../src/stores/bugReport");
    log.warn("tabs", "reloadTabFromDisk failed", {
      path: "Private Diary.md",
      e: new Error("disk detached"),
    });
    log.warn(
      "sync",
      "auto-reconnect to peer ab12cd34… failed (attempt 2, next in 5s)",
      new Error("timeout"),
    );
    bugReportStore.show({ kind: "manual" });
    await bugReportStore.submit("Reconnect loop.");

    expect(clipboard).not.toContain("Private Diary");
    expect(clipboard).not.toContain("Diary.md");
    expect(clipboard).toContain("tabs: reloadTabFromDisk failed");
    expect(clipboard).toContain("<redacted:path>");
    expect(clipboard).toContain("Error: disk detached");
    expect(clipboard).toContain("auto-reconnect to peer ab12cd34… failed (attempt 2, next in 5s)");
  });
});

describe("I09 — every key list entry, in every spelling of the key", () => {
  const camel = (e: string): string => e.replace(/_(\w)/g, (_, c: string) => c.toUpperCase());
  const pascal = (e: string): string => camel(e).replace(/^\w/, (c) => c.toUpperCase());
  const value = "Zq7xSampleValue";

  it("masks the value behind each entry and suffix, however the key is spelled", async () => {
    const redactText = await redact();
    const { FIELD_KEY_LISTS } = await import("../../src/stores/bugReport");
    const leaked: string[] = [];
    for (const [kind, { exact, suffix }] of Object.entries(FIELD_KEY_LISTS)) {
      const keys = exact.flatMap((e) => [
        e, e.replace(/_/g, "-"), camel(e), pascal(e), e.toUpperCase(), e.replace(/_/g, ""), `entry.${e}`,
      ]);
      for (const s of suffix) {
        const e = `item${s}`;
        keys.push(e, camel(e), pascal(e), e.toUpperCase(), `entry.${e}`);
      }
      for (const key of keys) {
        const out = normalize(redactText(`${key}=${value}`));
        if (out !== `${key}=<${kind}>`) leaked.push(`${key} -> ${out}`);
      }
    }
    expect(leaked).toEqual([]);
  });
});
