// @vitest-environment happy-dom
/**
 * Tests for `Settings -> Diagnostics` copy and bug-report entry points:
 * - default copy path requests a redacted report (`true`)
 * - unredacted copy requires opting into the raw checkbox (`false`)
 * - "Report a problem…" opens the manual bug-report modal
 * - D11: the raw Live log viewer (`get_recent_logs`) runs only in DEV; a
 *   production bundle never requests raw entries, and a release backend
 *   that withholds them leaves the panel usable
 */

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render } from "solid-js/web";
import DiagnosticsSection from "../../src/components/Settings/DiagnosticsSection";
import { bugReportStore } from "../../src/stores/bugReport";
import { mockInvoke } from "./setup";

let dispose: (() => void) | null = null;
let container: HTMLDivElement | null = null;

function mount() {
  container = document.createElement("div");
  document.body.appendChild(container);
  dispose = render(() => <DiagnosticsSection />, container);
  return container;
}

describe("DiagnosticsSection", () => {
  let clipboard = "";
  let seenRedactArgs: Array<boolean | null> = [];
  let recentLogCalls = 0;

  beforeEach(() => {
    clipboard = "";
    seenRedactArgs = [];
    bugReportStore.dismiss();
    Object.defineProperty(navigator, "clipboard", {
      value: {
        writeText: vi.fn(async (text: string) => {
          clipboard = text;
        }),
      },
      configurable: true,
    });
    mockInvoke.set("get_diagnostic_report", (args) => {
      const redactPaths = (args?.redactPaths ?? null) as boolean | null;
      seenRedactArgs.push(redactPaths);
      return {
        text: redactPaths
          ? "## Corvux Diagnostic Report\npath=<path:1a2b3c4d> pin=<secret:redacted>"
          : "## Corvux Diagnostic Report\npath=C:\\Users\\Example\\Private.md pin=123456",
        app_version: "0.2.11",
        os: "test",
        arch: "x86_64",
        log_count: 1,
      };
    });
    recentLogCalls = 0;
    mockInvoke.set("get_recent_logs", () => {
      recentLogCalls += 1;
      return [
        {
          ts: "2026-12-21T09:00:00.000Z",
          level: "INFO",
          target: "corvux::sync::pairing",
          message: "pairing pin=123456",
        },
      ];
    });
  });

  afterEach(() => {
    dispose?.();
    dispose = null;
    container?.remove();
    container = null;
    vi.restoreAllMocks();
    vi.unstubAllEnvs();
  });

  it("copies a redacted diagnostic report by default", async () => {
    const el = mount();
    const copyBtn = el.querySelector(
      'button[aria-label="Copy diagnostic info to clipboard"]',
    ) as HTMLButtonElement;
    expect(copyBtn).toBeTruthy();

    copyBtn.click();
    await vi.waitFor(() => {
      expect(seenRedactArgs).toEqual([true]);
      expect(clipboard).toContain("<path:1a2b3c4d>");
    });
    expect(clipboard).toContain("<secret:redacted>");
    expect(clipboard).not.toContain("Private.md");
    expect(clipboard).not.toContain("123456");
  });

  it("sends redact=false only when the raw local-debugging checkbox is checked", async () => {
    const el = mount();
    const toggle = el.querySelector('input[type="checkbox"]') as HTMLInputElement;
    const copyBtn = el.querySelector(
      'button[aria-label="Copy diagnostic info to clipboard"]',
    ) as HTMLButtonElement;
    expect(toggle.checked).toBe(false);

    toggle.checked = true;
    toggle.dispatchEvent(new Event("change", { bubbles: true }));
    copyBtn.click();
    await vi.waitFor(() => {
      expect(seenRedactArgs).toEqual([false]);
      expect(clipboard).toContain("Private.md");
    });
  });

  it("opens the manual bug-report modal from Report a problem…", () => {
    const el = mount();
    const reportBtn = el.querySelector(
      'button[aria-label="Report a problem with description and diagnostic bundle"]',
    ) as HTMLButtonElement;
    reportBtn.click();
    expect(bugReportStore.open()).toEqual({ kind: "manual" });
  });

  it("D11: DEV build shows the raw Live log viewer", async () => {
    vi.stubEnv("DEV", true);
    const el = mount();
    await vi.waitFor(() => {
      expect(recentLogCalls).toBe(1);
      expect(el.textContent).toContain("pairing pin=123456");
    });
    expect(el.textContent).toContain("Live log");
  });

  it("D11: production build never requests raw logs or renders the viewer", async () => {
    vi.stubEnv("DEV", false);
    const el = mount();
    // Let onMount's async body settle.
    await new Promise((r) => setTimeout(r, 0));
    expect(recentLogCalls).toBe(0);
    expect(el.textContent).not.toContain("Live log");
    expect(el.textContent).not.toContain("123456");
    // The default redacted report and the bug-report entry stay available.
    const copyBtn = el.querySelector(
      'button[aria-label="Copy diagnostic info to clipboard"]',
    ) as HTMLButtonElement;
    copyBtn.click();
    await vi.waitFor(() => expect(seenRedactArgs).toEqual([true]));
    expect(
      el.querySelector(
        'button[aria-label="Report a problem with description and diagnostic bundle"]',
      ),
    ).toBeTruthy();
  });

  it("D11: a release backend that withholds raw logs leaves the panel usable", async () => {
    vi.stubEnv("DEV", true);
    mockInvoke.set("get_recent_logs", () => {
      recentLogCalls += 1;
      throw new Error("Raw log viewer is available in debug builds only");
    });
    const el = mount();
    await vi.waitFor(() => expect(recentLogCalls).toBe(1));
    expect(el.textContent).toContain("Live log");
    const copyBtn = el.querySelector(
      'button[aria-label="Copy diagnostic info to clipboard"]',
    ) as HTMLButtonElement;
    copyBtn.click();
    await vi.waitFor(() => expect(seenRedactArgs).toEqual([true]));
  });
});
