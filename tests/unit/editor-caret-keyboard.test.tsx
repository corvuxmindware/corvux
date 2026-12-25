// @vitest-environment happy-dom
/**
 * The typed line must stay in view when the page changes size: the keyboard
 * opens, the phone is turned, the screen is split. CodeMirror only scrolls to
 * the caret when something is typed, so the editor has to do it then.
 *
 * But only if the user could see that line before. Someone who scrolled away
 * to read keeps their place.
 *
 * Everything the page reports is faked here (size, scrolling, what is on
 * screen); the code that listens to it is the real one.
 */
import { createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => true,
}));

import Editor from "../../src/components/Editor/Editor";
import { setFormatBarInset } from "../../src/lib/format-bar-inset";
import { installKeyboardInset, keyboardOpen } from "../../src/lib/keyboard-inset";

const [note, setNote] = createRoot(() => createSignal(""));

const viewport = Object.assign(new EventTarget(), { height: 0, offsetTop: 0 });
/** The page has a new size, but the app has not heard of it yet. */
const pageBecomes = (width: number, height: number, visible = height) => {
  Object.defineProperty(window, "innerWidth", { value: width, configurable: true });
  Object.defineProperty(window, "innerHeight", { value: height, configurable: true });
  viewport.height = visible;
};
const frames = async (count = 4) => {
  for (let i = 0; i < count; i++) await new Promise((r) => requestAnimationFrame(r));
};
const resize = async (width: number, height: number, visible = height) => {
  pageBecomes(width, height, visible);
  viewport.dispatchEvent(new Event("resize"));
  await frames();
};

let dispose: (() => void) | undefined;
let nudges: { mockClear: () => void };
let view: EditorView | undefined;
let focused: boolean;
/** What lies at the caret, topmost first. */
let atCaret: () => Element[];
const inTheNote = () => [view!.contentDOM, document.body];
const outOfView = () => [document.body];

const typeSomething = async () => {
  view!.dispatch({ changes: { from: 0, insert: "x" } });
  await frames();
  nudges.mockClear();
};
const scroll = async () => {
  view!.scrollDOM.dispatchEvent(new Event("scroll"));
  await frames();
};
const scrollAway = async () => {
  atCaret = outOfView;
  await scroll();
};

beforeEach(async () => {
  Object.defineProperty(window, "visualViewport", { value: viewport, configurable: true });
  pageBecomes(393, 800);
  installKeyboardInset();
  await resize(393, 800);
  setFormatBarInset(53);
  setNote("line\n".repeat(50));
  dispose = render(
    () => <Editor content={note()} onChange={setNote} onReady={(v) => (view = v)} />,
    document.body,
  );
  focused = true;
  atCaret = inTheNote;
  vi.spyOn(view!, "hasFocus", "get").mockImplementation(() => focused);
  vi.spyOn(view!, "coordsAtPos").mockReturnValue({ left: 9, right: 9, top: 20, bottom: 40 });
  document.elementsFromPoint = () => atCaret();
  document.elementFromPoint = () => atCaret()[0] ?? null;
  nudges = vi.spyOn(EditorView, "scrollIntoView");
});

afterEach(() => {
  dispose?.();
  vi.restoreAllMocks();
});

describe("typed line when the keyboard opens", () => {
  it("is scrolled into view when the page shrinks for the keyboard", async () => {
    await typeSomething();
    await resize(393, 480);
    expect(keyboardOpen()).toBe(true);
    expect(nudges).toHaveBeenCalled();
  });

  it("is scrolled into view when the keyboard covers the page", async () => {
    await typeSomething();
    await resize(393, 800, 480);
    expect(keyboardOpen()).toBe(true);
    expect(nudges).toHaveBeenCalled();
  });

  it("is scrolled into view when the bar grows after the keyboard opened", async () => {
    await typeSomething();
    await resize(393, 480);
    nudges.mockClear();
    setFormatBarInset(63);
    await frames();
    expect(nudges).toHaveBeenCalled();
  });

  it("is left alone when the keyboard comes back while the user reads elsewhere", async () => {
    await typeSomething();
    await scrollAway();
    await resize(393, 480);
    expect(nudges).not.toHaveBeenCalled();
  });
});

/**
 * The app is sized to the part of the screen ABOVE the keyboard
 * (`--corvux-app-height`), so only the format bar still covers the editor.
 * Counting the keyboard here as well took its height off twice: the typed line
 * jumped far up, and with the phone held sideways right off the top.
 */
describe("room kept free under the typed line", () => {
  const kept = () =>
    view!.state
      .facet(EditorView.scrollMargins)
      .reduce((sum, margins) => sum + (margins(view!)?.bottom ?? 0), 0);

  it("is the format bar only when the page shrinks for the keyboard", async () => {
    await resize(393, 480);
    expect(kept()).toBe(53);
  });

  it("is the format bar only when the keyboard covers the page", async () => {
    await resize(393, 800, 480);
    expect(kept()).toBe(53);
  });

  it("also counts the space below the bar while it is parked", () => {
    setFormatBarInset(53, 133);
    expect(kept()).toBe(133);
  });
});

/**
 * Field bugs (OnePlus 7, 2026-12-22). Upright to sideways makes the page much
 * shorter, and the typed line stayed where it was, now below the screen's edge.
 * Its keyboard is a small floating one sideways, which the page cannot see, and
 * the full one upright: turning back looks like a keyboard that just opened,
 * and that used to pull a reading user back to the typed line.
 */
describe("typed line when the phone is turned", () => {
  it("is scrolled into view", async () => {
    await typeSomething();
    await resize(868, 364);
    expect(nudges).toHaveBeenCalled();
  });

  it("is scrolled into view when the bar takes more room", async () => {
    await typeSomething();
    setFormatBarInset(53, 133);
    await frames();
    expect(nudges).toHaveBeenCalled();
  });

  it("is left alone when the user had scrolled away from it to read", async () => {
    await typeSomething();
    await scrollAway();
    await resize(868, 364);
    expect(nudges).not.toHaveBeenCalled();
  });

  it("is left alone when turning back brings the full keyboard up again", async () => {
    await typeSomething();
    await resize(393, 480);
    await scrollAway();
    await resize(868, 364);
    expect(keyboardOpen()).toBe(false);
    nudges.mockClear();
    await resize(393, 480);
    expect(keyboardOpen()).toBe(true);
    expect(nudges).not.toHaveBeenCalled();
  });

  it("is followed again once the user is back at it", async () => {
    await typeSomething();
    await scrollAway();
    atCaret = inTheNote;
    await scroll();
    await resize(868, 364);
    expect(nudges).toHaveBeenCalled();
  });

  // The bar slides to its new spot when the keyboard opens, over the line.
  it("is still followed while the format bar lies over it", async () => {
    await typeSomething();
    const bar = document.createElement("div");
    atCaret = () => [bar, ...inTheNote()];
    await scroll();
    await resize(868, 364);
    expect(nudges).toHaveBeenCalled();
  });

  it.each([
    ["turned", 868, 364],
    ["made lower by a split screen", 393, 700],
  ])("is judged by the page before it was %s, not halfway through", async (_what, width, height) => {
    await typeSomething();
    pageBecomes(width, height);
    await scrollAway();
    await resize(width, height);
    expect(nudges).toHaveBeenCalled();
  });

  it("is left alone when the note is not being edited", async () => {
    await typeSomething();
    focused = false;
    await resize(868, 364);
    expect(nudges).not.toHaveBeenCalled();
  });

  it("is left alone in a note that was only just opened", async () => {
    await typeSomething();
    setNote("another note");
    expect(view!.state.doc.toString()).toBe("another note");
    await resize(868, 364);
    expect(nudges).not.toHaveBeenCalled();
  });

  it("costs nothing while the user only reads", async () => {
    await typeSomething();
    focused = false;
    const lookedUp = vi.mocked(view!.coordsAtPos).mockClear();
    await scroll();
    expect(lookedUp).not.toHaveBeenCalled();
  });
});
