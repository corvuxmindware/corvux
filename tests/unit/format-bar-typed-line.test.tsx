// @vitest-environment happy-dom
/**
 * The line you type on must stay above the format bar.
 *
 * Field bug (OnePlus 7, 2026-12-22): on phones that shrink the screen for the
 * keyboard the bar floats a little above it. The editor made room for the
 * bar's height but not for that gap, so the bar covered half of the last line.
 */
import { readFileSync } from "node:fs";
import { createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const BAR_HEIGHT = 53;

const [inset, setInset] = createRoot(() => createSignal(0));
const [open, setOpen] = createRoot(() => createSignal(false));
const [scrolling, setScrolling] = createRoot(() => createSignal(false));
const [readOnly, setReadOnly] = createRoot(() => createSignal(false));

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => true,
}));
vi.mock("../../src/lib/keyboard-inset", () => ({
  keyboardInset: () => inset(),
  keyboardOpen: () => open(),
}));
vi.mock("../../src/stores/tabs", () => ({
  tabStore: { activeTab: () => "note.md", isReadOnly: () => readOnly() },
  isFileTab: () => true,
}));

import MobileFormatBar from "../../src/components/MobileFormatBar/MobileFormatBar";
import { formatBarInset, formatBarReach } from "../../src/lib/format-bar-inset";

/** Room the editor keeps free at its bottom edge, and where the bar's top is. */
const roomKept = () => inset() + formatBarInset();
const barTop = (distanceFromBottom: number) => distanceFromBottom + BAR_HEIGHT;
const nextFrame = () => new Promise((r) => requestAnimationFrame(() => r(null)));

let dispose: (() => void) | undefined;

beforeEach(() => {
  setInset(0);
  setOpen(false);
  setScrolling(false);
  setReadOnly(false);
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(
    BAR_HEIGHT,
  );
  dispose = render(
    () => <MobileFormatBar view={() => null} chromeHidden={scrolling} />,
    document.body,
  );
});

afterEach(() => {
  dispose?.();
  vi.restoreAllMocks();
});

const gapUnderBar = () => {
  const bar = document.querySelector<HTMLElement>('[role="toolbar"]')!;
  return Number(/\+ (\d+)px\)$/.exec(bar.style.bottom)?.[1] ?? 0);
};

describe("room for the format bar while typing", () => {
  it("counts the gap under the bar when the screen shrinks for the keyboard", async () => {
    setOpen(true);
    await nextFrame();
    expect(gapUnderBar()).toBeGreaterThan(0);
    expect(roomKept()).toBe(barTop(gapUnderBar()));
  });

  it("has no gap to count when the keyboard lies over the page", async () => {
    setInset(300);
    setOpen(true);
    await nextFrame();
    expect(roomKept()).toBe(barTop(300));
  });

  it("measures again when the keyboard changes from covering to shrinking", async () => {
    setInset(300);
    setOpen(true);
    await nextFrame();
    setInset(0);
    await nextFrame();
    expect(roomKept()).toBe(barTop(gapUnderBar()));
  });

  it("keeps only the bar's height while parked, where the page padding covers the rest", async () => {
    await nextFrame();
    expect(formatBarInset()).toBe(BAR_HEIGHT);
  });
});

/**
 * Some keyboards never tell the page they are there: the small floating one
 * Android shows with the phone held sideways, and any Bluetooth keyboard. The
 * bar then stays parked high above the navigation bar while the user types.
 * Field bug (OnePlus 7, 2026-12-22): every new line was typed behind it.
 */
describe("room for the format bar with a keyboard the page cannot see", () => {
  it("reaches from the note's bottom edge to the top of the parked bar", async () => {
    await nextFrame();
    expect(gapUnderBar()).toBeGreaterThan(50);
    expect(formatBarReach()).toBeGreaterThanOrEqual(barTop(gapUnderBar()));
  });

  it("is never more than the page can scroll, or the last line cannot get there", async () => {
    await nextFrame();
    const css = readFileSync("src/styles/global.css", "utf8");
    const pad = /(\d+)px \+ var\(--corvux-safe-area-bottom, 0px\) \+ var\(--corvux-format-bar-inset/.exec(css);
    expect(formatBarReach()).toBeLessThanOrEqual(Number(pad?.[1]) + formatBarInset());
  });

  it("is the same as the covered part while the bar is docked", async () => {
    setOpen(true);
    await nextFrame();
    expect(formatBarReach()).toBe(formatBarInset());
  });
});

/**
 * Scrolling hides the bars for a moment. Giving up their room as well moved the
 * page at the end of a note, that counted as scrolling, and the bars blinked on
 * and off for good. It also let the next typed line land where they come back.
 */
describe("room for the format bar while it is hidden for scrolling", () => {
  it("is kept, because the bar comes back", async () => {
    await nextFrame();
    const before = [formatBarInset(), formatBarReach()];
    setScrolling(true);
    await nextFrame();
    expect(document.querySelector('[role="toolbar"]')).toBeNull();
    expect([formatBarInset(), formatBarReach()]).toEqual(before);
  });

  it("is kept when the bar hides before it was measured again", async () => {
    await nextFrame();
    setOpen(true);
    setOpen(false);
    setScrolling(true);
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(0);
    await nextFrame();
    expect(formatBarInset()).toBe(BAR_HEIGHT);
  });

  it("is given back when the note is locked, scrolling or not", async () => {
    await nextFrame();
    setScrolling(true);
    setReadOnly(true);
    await nextFrame();
    expect([formatBarInset(), formatBarReach()]).toEqual([0, 0]);
  });
});
