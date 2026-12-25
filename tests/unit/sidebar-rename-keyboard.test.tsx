// @vitest-environment happy-dom
/**
 * Renaming a note from the file list must survive the keyboard opening.
 *
 * Field bug (OnePlus 7, 2026-12-22): Rename opened the keyboard and closed
 * again at once. The keyboard makes the list shorter, and the list used to
 * rebuild every row whenever its height changed, so the rename box was thrown
 * away together with its focus. A sync or a scroll did the same thing.
 */
import { createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mockInvoke } from "./setup";
import type { FileEntry } from "../../src/stores/roost";

const ROW = 34; // phone row height
const TALL = 680;
const SHORT = 340;

const [files, setFiles] = createRoot(() => createSignal<FileEntry[]>([]));

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => true,
}));
vi.mock("../../src/stores/roost", async (original) => {
  const real = await original<typeof import("../../src/stores/roost")>();
  return {
    ...real,
    roostStore: {
      ...real.roostStore,
      files: () => files(),
      roostPath: () => "/roost",
      refreshFiles: async () => {},
    },
  };
});

import Sidebar from "../../src/components/Sidebar/Sidebar";

const note = (i: number): FileEntry =>
  ({
    name: `note-${String(i).padStart(3, "0")}.md`,
    path: `/roost/note-${String(i).padStart(3, "0")}.md`,
    is_dir: false,
    children: [],
  }) as unknown as FileEntry;
/** Fresh objects each time, the way every real refresh delivers them. */
const notes = (count: number, from = 0) =>
  Array.from({ length: count }, (_, i) => note(i + from));

const nextFrame = () => new Promise((r) => requestAnimationFrame(() => r(null)));

let listHeight = TALL;
let observers: (() => void)[] = [];
let dispose: (() => void) | undefined;
let renames: unknown[] = [];

const setListHeight = (px: number) => {
  listHeight = px;
  observers.forEach((notify) => notify());
};
const row = (i: number) =>
  document.querySelector<HTMLElement>(`[data-path="${note(i).path}"]`);
const list = () => row(0)?.closest<HTMLElement>(".overflow-y-auto") ?? scroller!;
let scroller: HTMLElement | undefined;
const box = () => scroller!.querySelector<HTMLInputElement>('input[type="text"]');
const startRename = async (i: number) => {
  row(i)!.dispatchEvent(new CustomEvent("start-rename"));
  await nextFrame();
};
/** Scrolls the way a browser does: the new position first, then the event. */
const scrollTo = (px: number) => {
  scroller!.scrollTop = px;
  scroller!.dispatchEvent(new Event("scroll"));
};
/**
 * Was the open box taken out of the page at any moment, even if put straight
 * back? Browsers drop the focus then, which closes the keyboard and saves the
 * half-typed name. happy-dom keeps the focus, so it has to be watched for.
 */
const watchBox = () => {
  const input = box()!;
  const observer = new MutationObserver(() => {});
  observer.observe(scroller!, { childList: true, subtree: true });
  return () =>
    observer
      .takeRecords()
      .some((r) => [...r.removedNodes].some((n) => n.contains(input)));
};
const typeName = (text: string) => {
  box()!.value = text;
  box()!.dispatchEvent(new Event("input", { bubbles: true }));
};

beforeEach(() => {
  listHeight = TALL;
  observers = [];
  renames = [];
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(private cb: () => void) {}
      observe() {
        observers.push(this.cb);
      }
      unobserve() {}
      disconnect() {
        observers = observers.filter((o) => o !== this.cb);
      }
    },
  );
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockImplementation(
    () => listHeight,
  );
  mockInvoke.set("rename_file", (args) => {
    renames.push(args);
    return null;
  });
  setFiles(notes(200));
  dispose = render(() => <Sidebar />, document.body);
  scroller = list();
});

afterEach(() => {
  dispose?.();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("renaming a note while the keyboard opens", () => {
  it("keeps the same box and focus on a row near the top", async () => {
    await startRename(1);
    const before = box();
    expect(before).not.toBeNull();
    expect(document.activeElement).toBe(before);

    setListHeight(SHORT);

    expect(box()).toBe(before);
    expect(document.activeElement).toBe(before);
    expect(renames).toEqual([]);
  });

  it("keeps the box on a low row that no longer fits, and shows it", async () => {
    // Row 27 is drawn on the tall list. The short one draws rows 0 to 17.
    await startRename(27);
    const before = box();
    expect(before).not.toBeNull();
    const wasRemoved = watchBox();

    setListHeight(SHORT);
    scroller!.dispatchEvent(new Event("scroll"));

    expect(box()).toBe(before);
    expect(row(20)).not.toBeNull();
    expect(wasRemoved()).toBe(false);
    const top = 27 * ROW;
    expect(scroller!.scrollTop).toBeLessThanOrEqual(top);
    expect(scroller!.scrollTop + SHORT).toBeGreaterThanOrEqual(top + ROW);
  });

  it("keeps the typed name when a sync refreshes the list", async () => {
    await startRename(5);
    typeName("half typed");
    const before = box();
    const wasRemoved = watchBox();

    setFiles([note(900), ...notes(200)]);

    expect(box()).toBe(before);
    expect(wasRemoved()).toBe(false);
    expect(box()!.value).toBe("half typed");
    expect(renames).toEqual([]);
  });

  it.each([2, 60, 100])("keeps the box of row %i when the list is scrolled away and back", async (i) => {
    scrollTo((i - 2) * ROW);
    await startRename(i);
    const before = box();
    const wasRemoved = watchBox();
    for (const to of [150, 10, i + 12, i - 12, i, 190, i]) {
      scrollTo(Math.max(0, to) * ROW);
      expect(row(Math.max(0, to))).not.toBeNull();
      expect(box()).toBe(before);
      expect(wasRemoved()).toBe(false);
    }
  });

  it("puts the rows back in reading order once the rename is over", async () => {
    await startRename(27);
    setListHeight(SHORT);
    scroller!.dispatchEvent(new Event("scroll"));
    box()!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    const paths = [...document.querySelectorAll<HTMLElement>("[data-path]")].map(
      (e) => e.dataset.path!,
    );
    expect(paths.length).toBeGreaterThan(10);
    expect(paths).toEqual([...paths].sort());
  });

  it("closes the box when its note is gone", async () => {
    await startRename(3);
    typeName("half typed");
    const input = box()!;
    setFiles(notes(200).filter((n) => n.path !== note(3).path));
    expect(box()).toBeNull();
    // Chromium fires blur when a focused box is removed from the page.
    input.dispatchEvent(new FocusEvent("blur"));
    await nextFrame();
    expect(renames).toEqual([]);
    // ...and it does not come back open if the note does.
    setFiles(notes(200));
    expect(row(3)).not.toBeNull();
    expect(box()).toBeNull();
  });
});

describe("leaving the rename box", () => {
  it("Enter renames once, even though the box also loses focus", async () => {
    await startRename(1);
    typeName("new name");
    const input = box()!;
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    input.dispatchEvent(new FocusEvent("blur"));
    await nextFrame();
    expect(renames).toHaveLength(1);
    expect(box()).toBeNull();
  });

  // Tapping another note on a phone closes the drawer BEFORE the box loses the
  // focus, so the browser's blur only arrives once the row is already gone.
  it("saves the typed name when the drawer closes", async () => {
    await startRename(1);
    typeName("new name");
    const input = box()!;
    dispose!();
    input.dispatchEvent(new FocusEvent("blur"));
    await nextFrame();
    expect(renames).toEqual([
      { oldPath: note(1).path, newPath: "/roost/new name.md" },
    ]);
  });

  it("saves the typed name when its folder is closed", async () => {
    const folder = {
      name: "work",
      path: "/roost/work",
      is_dir: true,
      children: [{ ...note(1), path: "/roost/work/note-001.md" }],
    } as unknown as FileEntry;
    setFiles([folder]);
    const inFolder = () => document.querySelector<HTMLElement>('[data-path$="/work/note-001.md"]');
    const toggle = () =>
      [...document.querySelectorAll<HTMLElement>("span")]
        .find((el) => el.textContent === "work")!
        .click();
    if (!inFolder()) toggle();
    inFolder()!.dispatchEvent(new CustomEvent("start-rename"));
    await nextFrame();
    typeName("new name");
    const input = box()!;
    toggle();
    expect(inFolder()).toBeNull();
    input.dispatchEvent(new FocusEvent("blur"));
    await nextFrame();
    expect(renames).toEqual([
      { oldPath: "/roost/work/note-001.md", newPath: "/roost/work/new name.md" },
    ]);
  });

  it("Escape keeps the old name", async () => {
    await startRename(1);
    typeName("not wanted");
    const input = box()!;
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    // Chromium fires blur when a focused box is removed from the page.
    input.dispatchEvent(new FocusEvent("blur"));
    await nextFrame();
    expect(box()).toBeNull();
    expect(renames).toEqual([]);
  });

  it("the row still answers a long press afterwards", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      row(1)!.dispatchEvent(new CustomEvent("start-rename"));
      box()!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      const target = row(1)!.firstElementChild!;
      target.dispatchEvent(
        new PointerEvent("pointerdown", { pointerType: "touch", pointerId: 1, bubbles: true }),
      );
      vi.advanceTimersByTime(600);
      expect(document.body.textContent).toContain("Move to folder");
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("the list stays light", () => {
  it("draws only the rows near the visible part", () => {
    expect(document.querySelectorAll("[data-path]").length).toBeLessThan(40);
  });

  it("scrolling one row keeps the rows that are still visible", () => {
    const kept = row(10);
    scroller!.scrollTop = 9 * ROW;
    scroller!.dispatchEvent(new Event("scroll"));
    expect(row(10)).toBe(kept);
    expect(row(0)).toBeNull();
  });
});
