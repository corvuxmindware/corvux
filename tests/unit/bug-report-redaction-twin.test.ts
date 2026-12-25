/**
 * H4 / security review 2026-12-20 (#4): the renderer-side redactor is the
 * TWIN of the Rust one in `src-tauri/src/diagnostics.rs`. The bug report's
 * copy-to-clipboard path appends the frontend log ring and the crash excerpt
 * AFTER the backend report, and those two only ever pass through
 * `redactDiagnosticText` — which, before this, still looked at whitespace
 * tokens alone. So a Windows path behind `path=`, a quoted path with spaces,
 * a bare note id and a PIN all reached the clipboard.
 *
 * The fixtures below mirror the Rust tests one for one (synthetic names
 * only), so the two rule sets are checked against the same inputs. Where
 * Rust emits a per-report keyed digest for a path, this side emits a plain
 * mask — and for a secret or an address neither side emits any digest.
 */

import { describe, it, expect, beforeEach, vi, afterEach } from "vitest";
import { log } from "../../src/lib/log";
import { mockInvoke } from "./setup";

/** `(raw, private fragments that must not survive)` — same list as Rust. */
const SCRUB: ReadonlyArray<readonly [string, readonly string[]]> = [
  // Windows paths behind a field name, a quote, or inside a sentence.
  [String.raw`target_path=C:\Users\Example\Demo`, ["Example", "Demo", String.raw`C:\Users`]],
  [String.raw`path="C:\Team Notes\Private.md"`, ["Team", "Notes", "Private"]],
  [String.raw`failed path=C:\Team Notes\Private.md reason=denied`, ["Team", "Notes", "Private"]],
  [String.raw`opened 'D:\Roost Name\Sub Folder\x.md' now`, ["Roost", "Sub", "Folder", "x.md"]],
  [String.raw`saving (C:\Users\Example\Roost\Private.md)`, ["Example", "Private"]],
  [`{"path":"C:\\\\Users\\\\Example\\\\Demo\\\\Private.md"}`, ["Example", "Demo", "Private"]],
  // Escaped crash-log paths; the line number stays readable.
  [
    `Location: Some(Location { file: "C:\\\\Users\\\\Example\\\\src\\\\example.rs", line: 12, col: 5 })`,
    ["Example", "example.rs", "Users"],
  ],
  [`file: "C:\\\\Team Notes\\\\Private.md"`, ["Team", "Notes", "Private"]],
  // UNC, long path, Unix, roost-relative.
  [String.raw`copying \\fileserver\share\Private Docs\n.md done`, ["fileserver", "share", "Private", "Docs"]],
  [String.raw`\\?\C:\Users\Example\Demo\note.md`, ["Example", "Demo", "note.md"]],
  [String.raw`\\?\UNC\fileserver\share\Private\x.md`, ["fileserver", "Private"]],
  ["reading /home/example/Roost/Private/note.md ok", ["example", "Private"]],
  [String.raw`rel="Team Notes/Projects/Private.md" rev=3`, ["Team", "Notes", "Projects", "Private"]],
  [String.raw`rel=Projects/Private.md rev=3`, ["Projects", "Private"]],
  // The reviewer's example: a roost-relative path with a space.
  [`path="Notes/My Diary.md"`, ["Diary", "Notes"]],
  // Bare note ids and titles.
  ["note_id=private-title", ["private-title"]],
  [`note_id="Private Title" ok`, ["Private", "Title"]],
  [`{"note_id":"private-title","count":3}`, ["private-title"]],
  [`note_id: "private-title"`, ["private-title"]],
  ["note=private-title indexed", ["private-title"]],
  // Tickets, PINs, tokens behind a field name.
  [`ticket="corvux1qpzry9x8gf2tvdw0s3jn54khce6mua7l" kind=iroh`, ["qpzry9x8gf2"]],
  ["ticket: corvux1qpzry9x8gf2tvdw0s3jn54khce6mua7l", ["qpzry9x8gf2"]],
  ["pin=123456 attempts=1", ["123456"]],
  [`pin: "123456"`, ["123456"]],
  ["token=short-test-secret", ["short-test-secret"]],
  ["Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789", ["abcdefghijklmnopqrstuvwxyz"]],
  // Fields that were not classified before the review.
  [`prefix="Projects/Client A" total=3`, ["Projects", "Client"]],
  [`note="My Note.md" spellings=["My Note.md", "My note.md"]`, ["My Note", "My note"]],
  // …and as a logged details object actually arrives (JSON, escaped quotes).
  [
    `{"note":"My Note.md","spellings":["My Note.md","My note.md"],"count":2}`,
    ["My Note", "My note"],
  ],
  [String.raw`app_data=C:\Users\Example\AppData\Roaming\corvux`, ["Example", "AppData", "Roaming"]],
  [`rel_prefix="Ideas/Client A"`, ["Ideas", "Client"]],
  // Network addresses.
  ["addr=192.168.1.5:4000 port=4000", ["192.168.1.5"]],
  ["remote_addr=10.0.0.2:51234 state=open", ["10.0.0.2", "51234"]],
  ["relay_url=https://relay.example.net:443 ok", ["relay.example.net"]],
];

describe("bugReport redaction twin — field-aware pass (review 2026-12-20 #4)", () => {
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

  async function redact(): Promise<(input: string) => string> {
    // Dynamic import, as the sibling test does: the store module reads
    // `navigator` and the mocked IPC bridge at load time.
    const mod = await import("../../src/stores/bugReport");
    return mod.redactDiagnosticText;
  }

  it("scrubs every private fragment the Rust side scrubs", async () => {
    const r = await redact();
    for (const [raw, fragments] of SCRUB) {
      const out = r(raw);
      for (const frag of fragments) {
        expect(out, `${raw}  ->  ${out}`).not.toContain(frag);
      }
    }
  });

  // Review 2026-12-20: free-text IPs and address lists. Same fixtures as the
  // Rust tests `ip_addresses_in_free_text_are_masked`,
  // `non_address_lookalikes_stay_readable`, `address_lists_are_masked_whole`.
  it("masks an IP address in free text", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      ["dial to 192.168.1.23:51234 timed out", "dial to <redacted:addr> timed out"],
      ["peer [fe80::1c2b:3a4d%12]:5353 lost", "peer <redacted:addr> lost"],
      ["connecting to 2001:db8::7 now", "connecting to <redacted:addr> now"],
      ["saw 10.0.0.5, then 10.0.0.6.", "saw <redacted:addr>, then <redacted:addr>."],
      ["(192.168.1.9) gone", "(<redacted:addr>) gone"],
      ["peer=192.168.1.9 up", "peer=<redacted:addr> up"],
      ["fe80::1 reset", "<redacted:addr> reset"],
      ["Ip(192.168.1.5:4000)}", "Ip(<redacted:addr>)}"],
      ["Some(10.0.0.5:4000)", "Some(<redacted:addr>)"],
      ["addr:192.168.1.5:4000 up", "addr:<redacted:addr> up"],
      ['"peer":"192.168.1.5"', '"peer":"<redacted:addr>"'],
      ["net 192.168.1.0/24 ok", "net <redacted:addr>/24 ok"],
      ["Ip([fe80::1%13]:4000)}", "Ip(<redacted:addr>)}"],
      ["Some(fd00::5)", "Some(<redacted:addr>)"],
    ];
    for (const [raw, want] of cases) expect(r(raw), raw).toBe(want);
  });

  it("keeps loopback, unspecified and look-alikes readable", async () => {
    const r = await redact();
    for (const keep of [
      "bound 127.0.0.1:8080 ok",
      "bound [::1]:8080 ok",
      "listen 0.0.0.0:4000 and :: done",
      "at 04:46:17 and 2026-12-20T04:46:17Z",
      "version 0.2.11 on rustc 1.96.0",
      "took 1.5s then 250ms (3.2s)",
      "commit a1b2c3d id deadbeef0123 ab12cd34",
      "corvux::sync::engine::dial failed",
      "dead::beef and cd::ab paths",
      "ratio 3:2 and 12:30",
      "hash sha256:abcdef0123456789 ok",
      "node_id=abcdef0123 e2e:1 v0.2.11 ok",
      "ver 1.2.3.4.5 and 1.2.3.999:80",
      "Some(0.2.11) Ip(127.0.0.1:80) Ip([::1]:80)",
      "at:04:46:17 dur:1.5s a::b",
      "oid 1.2.840.113549.1.1.11 ok",
      "version 1.2.3.4.5.6 ok",
    ]) {
      expect(r(keep), keep).toBe(keep);
    }
    // Ports over 65535 are invalid; since 2026-12-21 the address next to them
    // is still masked while the invalid port stays readable (same as Rust
    // `the_documented_address_gaps_are_closed`).
    expect(r("port 1.2.3.4:70000 bad")).toBe("port <redacted:addr>:70000 bad");
    expect(r("port 1.2.3.4:99999 bad")).toBe("port <redacted:addr>:99999 bad");
  });

  // Review 2026-12-20: only the LAST address of a whitespace-free token was
  // masked. Same fixtures as Rust `every_address_in_one_token_is_masked`.
  it("masks every address in one token", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      ['{"ip":"192.168.1.5","port":4000}', '{"ip":"<redacted:addr>","port":4000}'],
      ["192.168.1.5:4000->10.0.0.9:4000", "<redacted:addr>-><redacted:addr>"],
      ['["192.168.1.5:4000","10.0.0.6:4000"]', '["<redacted:addr>","<redacted:addr>"]'],
      [
        '{"a":"192.168.1.5","b":"fe80::1%13","c":"[fd00::7]:80"}',
        '{"a":"<redacted:addr>","b":"<redacted:addr>","c":"<redacted:addr>"}',
      ],
      ["net:10.0.0.0/24", "net:<redacted:addr>/24"],
      [
        "nets=10.0.0.0/24,192.168.7.0/24",
        "nets=<redacted:addr>/24,<redacted:addr>/24",
      ],
    ];
    for (const [raw, want] of cases) expect(r(raw), raw).toBe(want);
  });

  it("skips only the mask text, not the whole token around it", async () => {
    const r = await redact();
    expect(r('{"x":"<redacted:note>","y":"192.168.1.5"}')).toBe(
      '{"x":"<redacted:note>","y":"<redacted:addr>"}',
    );
    expect(r("<redacted:addr>,10.0.0.5")).toBe("<redacted:addr>,<redacted:addr>");
  });

  // F1 (review): a path with an address inside is ONE path. Same fixtures as
  // Rust `a_path_around_an_address_is_redacted_whole`.
  it("redacts a path around an address whole", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, readonly string[]]> = [
      ["/mnt/nas/192.168.1.5-backup/Diary/Secret.md", ["192.168.1.5", "Diary", "Secret"]],
      [
        "/run/user/1000/gvfs/smb-share:server=192.168.1.5,share=notes/Journal/Private.md",
        ["192.168.1.5", "Journal", "Private"],
      ],
      ["smb://192.168.1.5/share/Diary/Secret.md", ["192.168.1.5", "Diary", "Secret"]],
      ["url=http://192.168.1.5:8080/x", ["192.168.1.5"]],
      ["/192.168.1.10/2025-diary.md", ["192.168.1.10", "diary"]],
      ["1.2.3.4/10.0.0.6", ["1.2.3.4", "10.0.0.6"]],
    ];
    for (const [raw, frags] of cases) {
      const out = r(raw);
      for (const f of frags) expect(out, `${raw} -> ${out}`).not.toContain(f);
    }
  });

  // F4: the port follows std: any digit count, at most 65535.
  it("masks an address with a zero-padded port", async () => {
    const r = await redact();
    expect(r("peer 1.2.3.4:000080 up")).toBe("peer <redacted:addr> up");
    expect(r("peer [fd00::7]:000080 up")).toBe("peer <redacted:addr> up");
  });

  it("masks glued, labelled and chained addresses", async () => {
    const r = await redact();
    const cases: ReadonlyArray<readonly [string, string]> = [
      ["abc10.0.0.1", "abc<redacted:addr>"],
      ["host.10.0.0.5", "host.<redacted:addr>"],
      ["dead:10.0.0.5", "dead:<redacted:addr>"],
      ["192.168.1.5:4000:10.0.0.9:4000", "<redacted:addr>:<redacted:addr>"],
      ["127.0.0.1:80:10.0.0.5", "127.0.0.1:80:<redacted:addr>"],
    ];
    for (const [raw, want] of cases) expect(r(raw), raw).toBe(want);
  });

  // Policy, not a gap (Rust `an_all_letter_ipv6_text_stays_readable`):
  // all-letter IPv6-like text stays readable so `dead::beef` survives.
  // (`a.10.0.0.5` is now masked — tested in `bug-report-redaction-followup.test.ts`.)
  it("keeps the documented unmasked shapes readable", async () => {
    const r = await redact();
    for (const keep of ["abcd::ef", "dead::beef", "a::b", "fe::ba"]) {
      expect(r(keep), keep).toBe(keep);
    }
  });

  // Every token ends in a real address, so the assertion proves masking
  // still happens after the pathological part. The uncapped helper exercises
  // the scanner directly; the public entry point omits oversized lines whole.
  it("redacts one huge whitespace-free token in linear time", async () => {
    const mod = await import("../../src/stores/bugReport");
    const r = mod.redactDiagnosticTextUncapped;
    const rCapped = mod.redactDiagnosticText;
    const json = '{"a":"x1.2","b":[1,2,3],"c":"k:v","d":"10.0","e":null},'.repeat(
      Math.ceil(100_000 / 56),
    );
    const cases: ReadonlyArray<readonly [string, string]> = [
      ["json 100KB", json],
      ["blob 1MB", "xy:1.2".repeat(Math.ceil(1_000_000 / 6))],
      ["addr run 1MB", "1:".repeat(500_000)],
      ["hex colon run", "ab:".repeat(300_000)],
      ["open bracket + run", "[" + "1:".repeat(300_000)],
      ["many open brackets", "[".repeat(500_000)],
    ];
    for (const [name, base] of cases) {
      const tok = base + ",10.0.0.5";
      const t0 = performance.now();
      const out = r(tok);
      const ms = performance.now() - t0;
      expect(ms, `${name}: ${ms.toFixed(0)} ms`).toBeLessThan(2000);
      expect(out.endsWith("<redacted:addr>"), `${name}: not masked`).toBe(true);
      expect(out, name).not.toContain("10.0.0.5");

      const capped = rCapped(tok);
      expect(capped.startsWith("[omitted: "), `${name}: public API must omit`).toBe(true);
      expect(capped, name).not.toContain("10.0.0.5");
    }
  });

  // F2: an unclosed bracket group after a field key must not rescan the rest
  // of the line once per field. Stress the uncapped helper and verify the
  // public API omits the oversized line whole.
  it("keeps unclosed bracket groups on a long line linear", async () => {
    const mod = await import("../../src/stores/bugReport");
    const r = mod.redactDiagnosticTextUncapped;
    const rCapped = mod.redactDiagnosticText;
    for (const key of ["addr", "path"]) {
      const line = `${key}=[ `.repeat(40_000);
      const t0 = performance.now();
      const out = r(line);
      const ms = performance.now() - t0;
      expect(ms, `${key}=[ x40000: ${ms.toFixed(0)} ms`).toBeLessThan(500);
      expect(out.startsWith(`${key}=<redacted:`)).toBe(true);
      expect(out.split("<").length - 1).toBe(1);

      const capped = rCapped(line);
      expect(capped.startsWith("[omitted: ")).toBe(true);
      expect(capped).not.toContain(`${key}=`);
    }
  });

  // A CLOSED group behind a sensitive field is one private value whatever
  // its size: no entry may stay readable (a 4 KB cap used to cut it).
  // Matches Rust `long_closed_groups_behind_a_field_are_masked_whole`.
  it("masks a long closed group behind a field whole", async () => {
    const mod = await import("../../src/stores/bugReport");
    const r = mod.redactDiagnosticTextUncapped;
    const rCapped = mod.redactDiagnosticText;
    for (const key of ["spellings", "paths"]) {
      for (const [name, entries, omitted] of [
        ["5KB", 400, false],
        ["100KB", 8000, true],
      ] as const) {
        const list = "[" + Array.from({ length: entries }, (_, n) => `"Entry${String(n).padStart(5, "0")}.md"`).join(", ") + "]";
        const raw = `${key}=${list} next=1`;
        const t0 = performance.now();
        const out = r(raw);
        const ms = performance.now() - t0;
        expect(ms, `${key} ${name}: ${ms.toFixed(0)} ms`).toBeLessThan(1000);
        expect(out, `${key} ${name}`).not.toContain("Entry");
        expect(out.endsWith(" next=1"), `${key} ${name}: tail lost`).toBe(true);

        const capped = rCapped(raw);
        expect(capped.startsWith("[omitted: "), `${key} ${name}: ${capped}`).toBe(omitted);
        expect(capped, `${key} ${name}`).not.toContain("Entry");
      }
    }
    let body = "{";
    for (let n = 0; n < 400; n++) body += (n ? "," : "") + `"k${n}":"Secret${String(n).padStart(4, "0")}.md"`;
    body += "}";
    const out = r(`spellings=${body} next=1`);
    expect(out).not.toContain("Secret");
    expect(out.endsWith(" next=1")).toBe(true);
  });

  it("keeps the group matching rules", async () => {
    const r = await redact();
    for (const raw of [
      'spellings=[["A.md", ["B.md"]], "C.md"] next=1',
      'spellings=["a]b.md", "C.md"] next=1',
      'spellings=["a\\"]b.md", "C.md"] next=1',
      'spellings=["A.md",\n"B.md"] next=1',
    ]) {
      const out = r(raw);
      expect(out.startsWith("spellings=<redacted:"), raw).toBe(true);
      expect(out.endsWith("> next=1"), raw).toBe(true);
      expect(out, raw).not.toContain(".md");
    }
    // Unclosed or mismatched close: the rest of the entry goes with it
    // (mirrors Rust `group_matching_rules` since 2026-12-21).
    for (const raw of [
      'spellings=["A.md", "B.md" next=1',
      'spellings=["A.md", "B.md"} next=1',
    ]) {
      const out = r(raw);
      expect(out.startsWith("spellings=<redacted:note>"), raw).toBe(true);
      expect(out, raw).not.toContain("B.md");
    }
    // A closed group ends at its matching bracket, leaving the following field.
    const next = r('spellings=["A.md"] next=1 title=Other');
    expect(next).toContain("> next=1 title=<redacted:note>");
  });

  it("masks an address list as one value (N4)", async () => {
    const r = await redact();
    for (const raw of [
      "addrs=[fe80::1:5353, 192.168.1.2:5353] next=1",
      "addrs={192.168.1.2:5353, 10.0.0.3:1} next=1",
      "addrs=[[fe80::1]:5353, [fe80::2]:5353] next=1",
      "addrs=[192.168.1.2:5353, [fe80::1]:5353] next=1",
    ]) {
      expect(r(raw), raw).toBe("addrs=<redacted:addr> next=1");
    }
    expect(r("remote_addr=[fe80::1%13]:51234 state=open")).toBe(
      "remote_addr=<redacted:addr> state=open",
    );
  });

  it("never hashes a secret or an address: every PIN reads the same mask", async () => {
    const r = await redact();
    for (const pin of ["000000", "135790", "999999"]) {
      expect(r(`pin=${pin} attempts=1`)).toBe("pin=<redacted:secret> attempts=1");
    }
    expect(r("addr=192.168.1.5:4000 port=4000")).toBe("addr=<redacted:addr> port=4000");
    expect(r("remote_addr=[fe80::1%13]:51234 state=open")).toBe(
      "remote_addr=<redacted:addr> state=open",
    );
    // No digest to test a guess against: a mask is all a secret becomes.
    const out = r(`ticket="corvux1abc" token=short-test-secret`);
    expect(out).toBe("ticket=<redacted:secret> token=<redacted:secret>");
  });

  it("keeps timestamps, categories, counts and short ids readable", async () => {
    const r = await redact();
    const raw = `2026-12-20T04:46:17Z WARN corvux::sync::dial iroh transport: dial timed out attempts=3 pending=0 kind=timeout path="C:\\Team Notes\\Private.md" peer=ab12cd34`;
    const out = r(raw);
    for (const keep of [
      "2026-12-20T04:46:17Z",
      "WARN",
      "corvux::sync::dial",
      "dial timed out",
      "attempts=3",
      "pending=0",
      "kind=timeout",
      "peer=ab12cd34",
    ]) {
      expect(out, `lost ${keep}`).toContain(keep);
    }
    expect(out).not.toContain("Private");

    expect(r("has_pin=true pin_len=6 token_count=2")).toBe("has_pin=true pin_len=6 token_count=2");
    expect(r(`{"note_id":"private-title","count":3}`)).toContain(`"count":3`);
    expect(
      r(`file: "C:\\\\Users\\\\Example\\\\src\\\\example.rs", line: 12, col: 5`),
    ).toContain("line: 12");
    expect(r("level=warn target=corvux::sync count=5")).toBe("level=warn target=corvux::sync count=5");
    expect(r("commit a1b2c3d at version 1.2.3 build deadbeef")).toBe(
      "commit a1b2c3d at version 1.2.3 build deadbeef",
    );
  });

  it("is idempotent: masks are left alone by a second pass", async () => {
    const r = await redact();
    const once = r(`pin=123456 addr=192.168.1.5:4000 path="C:\\Team Notes\\Private.md"`);
    expect(r(once)).toBe(once);
    expect(once).toBe("pin=<redacted:secret> addr=<redacted:addr> path=<redacted:path>");
  });

  it("still runs the token-level pass the original redactor had", async () => {
    const r = await redact();
    const out = r("failed at /Users/example/private-roost/secret.md with sk-ant-abcdefghijklmnopqrstuvwxyz123456");
    expect(out).not.toContain("/Users/example");
    expect(out).not.toContain("sk-ant-");
    expect(out).toContain("<redacted:path>");
    expect(out).toContain("<redacted:secret>");
  });

  it("reaches the clipboard: a structured detail object is scrubbed in the payload", async () => {
    let clipboard = "";
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: vi.fn(async (text: string) => {
        clipboard = text;
      }) },
      configurable: true,
    });
    vi.spyOn(window, "open").mockImplementation(() => null);
    log.error("files", "save failed", {
      path: "C:\\Team Notes\\Private.md",
      note_id: "private-title",
      pin: "135790",
      addr: "192.168.1.5:4000",
    });
    const { bugReportStore } = await import("../../src/stores/bugReport");
    bugReportStore.show({ kind: "manual" });
    await bugReportStore.submit("structured detail check");

    expect(clipboard).toContain("save failed");
    for (const frag of ["Team Notes", "Private.md", "private-title", "135790", "192.168.1.5"]) {
      expect(clipboard, frag).not.toContain(frag);
    }
  });
});
