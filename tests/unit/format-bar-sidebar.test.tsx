// @vitest-environment happy-dom
/**
 * The formatting buttons belong to the note, so they leave when something
 * covers it.
 *
 * Field bug (OnePlus 7, 2026-12-22): with the sidebar open the buttons stayed
 * lit on top of the dimmed note, and a tap there edited the note behind it.
 * The rule for hiding them only knew about the AI chat. This renders the real
 * editor area, because the rule itself was right and its wiring was not.
 */
import { createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const [sidebar, setSidebar] = createRoot(() => createSignal(false));
const [chat, setChat] = createRoot(() => createSignal(false));
const [keyboard, setKeyboard] = createRoot(() => createSignal(false));

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => true,
}));
vi.mock("../../src/lib/keyboard-inset", () => ({
  keyboardInset: () => 0,
  keyboardOpen: () => keyboard(),
}));
vi.mock("../../src/stores/tabs", () => ({
  GRAPH_TAB_PATH: "graph",
  tabStore: {
    activeTab: () => ({ kind: "file" }),
    activeTabPath: () => null,
    isReadOnly: () => false,
  },
  isFileTab: () => true,
}));
vi.mock("../../src/stores/bookmarks", () => ({ bookmarksStore: {} }));
for (const path of [
  "Editor/Editor",
  "Graph/GraphView",
  "Properties/Properties",
  "StatusBar/StatusBar",
  "Tabs/TabBar",
  "TopBar/TopBar",
  "Updater/UpdateBanner",
  "Welcome/Welcome",
]) {
  vi.doMock(`../../src/components/${path}`, () => ({ default: () => null }));
}

const formatBar = () => document.querySelector('[aria-label="Markdown formatting"]');

let dispose: (() => void) | undefined;

beforeEach(async () => {
  setSidebar(false);
  setChat(false);
  setKeyboard(false);
  const { default: EditorArea } = await import("../../src/app/EditorArea");
  const props = {
    isMobile: () => true,
    isMacDesktop: () => false,
    isGraphActive: () => false,
    sidebarVisible: sidebar,
    showChat: chat,
    breadcrumb: () => null,
    rightSidebar: { visible: () => false, setVisible: () => {} },
  } as unknown as Parameters<typeof EditorArea>[0];
  dispose = render(() => <EditorArea {...props} />, document.body);
});

afterEach(() => dispose?.());

describe("format bar while something covers the note", () => {
  it("is there when nothing covers the note", () => {
    expect(formatBar()).not.toBeNull();
  });

  it("leaves while the sidebar is open and comes back after", () => {
    setSidebar(true);
    expect(formatBar()).toBeNull();
    setSidebar(false);
    expect(formatBar()).not.toBeNull();
  });

  it("stays away while a name is typed in the sidebar", () => {
    setSidebar(true);
    setKeyboard(true);
    expect(formatBar()).toBeNull();
  });

  it("leaves while the AI chat is open", () => {
    setChat(true);
    expect(formatBar()).toBeNull();
  });
});
