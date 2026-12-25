// @vitest-environment happy-dom
/**
 * Turning the phone must not look like an open keyboard.
 *
 * Field bug (OnePlus 7, 2026-12-22): held sideways, the app thought the
 * keyboard was always open. The bottom bar never came back and the format bar
 * stayed in its typing spot. The phone reports the turn BEFORE the page gets
 * its new size, so the tall upright height was kept as "no keyboard".
 */
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => true,
}));

const viewport = Object.assign(new EventTarget(), { height: 0, offsetTop: 0 });
const setPage = (width: number, height: number, visible = height) => {
  Object.defineProperty(window, "innerWidth", { value: width, configurable: true });
  Object.defineProperty(window, "innerHeight", { value: height, configurable: true });
  viewport.height = visible;
};
const nextFrame = () => new Promise((r) => requestAnimationFrame(() => r(null)));
const resized = async () => {
  viewport.dispatchEvent(new Event("resize"));
  await nextFrame();
};
const turned = () => window.dispatchEvent(new Event("orientationchange"));

let keyboardOpen: () => boolean;
let pageSize: () => { width: number; height: number };

beforeEach(async () => {
  vi.resetModules();
  Object.defineProperty(window, "visualViewport", { value: viewport, configurable: true });
  setPage(393, 800);
  const mod = await import("../../src/lib/keyboard-inset");
  mod.installKeyboardInset();
  keyboardOpen = mod.keyboardOpen;
  pageSize = mod.pageSize;
});

describe("turning the phone", () => {
  it("is not a keyboard when the turn is reported before the new size", async () => {
    turned();
    await nextFrame();
    setPage(822, 347);
    await resized();
    expect(keyboardOpen()).toBe(false);
  });

  it("is not a keyboard when the new size comes first", async () => {
    setPage(822, 347);
    await resized();
    turned();
    await nextFrame();
    expect(keyboardOpen()).toBe(false);
  });

  it("still notices a keyboard sideways", async () => {
    turned();
    setPage(822, 347);
    await resized();
    setPage(822, 150);
    await resized();
    expect(keyboardOpen()).toBe(true);
    setPage(822, 347);
    await resized();
    expect(keyboardOpen()).toBe(false);
  });

  it("knows the keyboard is open when turned back upright while typing", async () => {
    turned();
    setPage(822, 347);
    await resized();
    turned();
    setPage(393, 480);
    await resized();
    expect(keyboardOpen()).toBe(true);
    setPage(393, 800);
    await resized();
    expect(keyboardOpen()).toBe(false);
  });

  it("still notices a keyboard that covers the page instead of shrinking it", async () => {
    turned();
    setPage(822, 347);
    await resized();
    setPage(822, 347, 160);
    await resized();
    expect(keyboardOpen()).toBe(true);
  });

  it("tells the editor the new size, with or without a keyboard", async () => {
    expect(pageSize()).toEqual({ width: 393, height: 800 });
    setPage(822, 347);
    await resized();
    expect(pageSize()).toEqual({ width: 822, height: 347 });
    setPage(822, 347, 160);
    await resized();
    expect(pageSize()).toEqual({ width: 822, height: 160 });
  });
});
