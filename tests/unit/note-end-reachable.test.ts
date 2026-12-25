// @vitest-environment happy-dom
/**
 * The last lines of a note must scroll clear of the phone's bottom bars,
 * whichever way the phone is held.
 *
 * Field bug (OnePlus 7, 2026-12-22): that room was only added on screens up to
 * 640px wide. A phone held sideways, and every tablet, is wider but shows the
 * same bars, so the end of a long note stayed behind them for good.
 */
import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const css = readFileSync("src/styles/global.css", "utf8").replace(/\/\*[\s\S]*?\*\//g, "");

/** Every `selector { body }` with the @media conditions around it. */
function rules(source: string, media: string[] = []): { media: string[]; selector: string; body: string }[] {
  const out: ReturnType<typeof rules> = [];
  let i = 0;
  while (i < source.length) {
    const open = source.indexOf("{", i);
    if (open < 0) break;
    const head = source.slice(i, open).split(";").pop()!.trim();
    let depth = 1;
    let end = open + 1;
    while (depth > 0 && end < source.length) {
      if (source[end] === "{") depth++;
      else if (source[end] === "}") depth--;
      end++;
    }
    const body = source.slice(open + 1, end - 1);
    if (head.startsWith("@media")) out.push(...rules(body, [...media, head]));
    else out.push({ media, selector: head, body });
    i = end;
  }
  return out;
}

describe("room under a note for the phone's bottom bars", () => {
  const room = rules(css).filter((r) => r.body.includes("--corvux-format-bar-inset"));

  it("is found, so the checks below mean something", () => {
    expect(room).toHaveLength(1);
    expect(room[0].selector).toContain(".cm-content");
    expect(room[0].body).toContain("padding-bottom");
  });

  it("depends on being a phone or tablet, not on how wide the screen is", () => {
    expect(room[0].media).toEqual([]);
    expect(room[0].selector).toMatch(/^:root\[data-mobile\] /);
  });

  it("does not take the keyboard off twice", () => {
    // The app already ends where the keyboard starts...
    const shell = rules(css).filter((r) => r.body.includes("--corvux-app-height"));
    expect(shell.map((r) => r.selector)).toEqual(["body, #root"]);
    // ...so the note only needs room for the bars.
    expect(room[0].body).not.toContain("--corvux-keyboard-inset");
  });
});

describe("the page mark that rule relies on", () => {
  const load = async (userAgent: string) => {
    vi.resetModules();
    vi.stubGlobal("navigator", { userAgent, maxTouchPoints: 0 });
    const { markMobilePage } = await import("../../src/lib/platform");
    markMobilePage();
    return document.documentElement.hasAttribute("data-mobile");
  };
  beforeEach(() => document.documentElement.removeAttribute("data-mobile"));
  afterEach(() => vi.unstubAllGlobals());

  it("is set on a phone and not on a computer", async () => {
    expect(await load("Mozilla/5.0 (Linux; Android 12; GM1901) Chrome/143 Mobile")).toBe(true);
    document.documentElement.removeAttribute("data-mobile");
    expect(await load("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/143")).toBe(false);
  });

  it("is set before the app is drawn", () => {
    const entry = readFileSync("src/index.tsx", "utf8");
    const call = entry.search(/^markMobilePage\(\);/m);
    expect(call).toBeGreaterThan(-1);
    expect(call).toBeLessThan(entry.search(/^render\(/m));
  });
});
