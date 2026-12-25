// @vitest-environment happy-dom
/**
 * The Android Back button.
 *
 * Field bugs (OnePlus 7, 2026-12-22): Settings opened from the "More" menu
 * worked once per app start and then closed itself, and in Settings → About a
 * second Back press left the app. Both came from using the browser history to
 * catch Back, so the app now listens for Tauri's Back event instead.
 *
 * `pressBack()` copies Tauri's Android side: a press goes to the listeners if
 * there are any, and otherwise leaves the app.
 */
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { Show, createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const phone = vi.hoisted(() => ({
  android: true,
  listeners: new Set<() => void>(),
  leftApp: false,
  refuse: false,
}));

vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isAndroid: () => phone.android,
  isMobile: () => phone.android,
}));

vi.mock("@tauri-apps/api/app", () => {
  const roundTrip = () => new Promise((done) => setTimeout(done, 5));
  return {
    onBackButtonPress: async (handler: () => void) => {
      await roundTrip();
      if (phone.refuse) throw new Error("refused");
      phone.listeners.add(handler);
      return {
        unregister: async () => {
          await roundTrip();
          if (phone.refuse) throw new Error("refused");
          phone.listeners.delete(handler);
        },
      };
    },
  };
});

// The pages inside Settings are not under test.
vi.mock("../../src/components/Settings/AppearanceSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/AISection", () => ({ default: () => "AI page" }));
vi.mock("../../src/components/Settings/CorvuxAgentSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/TasksSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/PrivacySection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/RoostSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/SyncSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/DiagnosticsSection", () => ({ default: () => null }));
vi.mock("../../src/components/Settings/McpToolsSection", () => ({ default: () => null }));

import { createAndroidBackClose } from "../../src/app/android-back-close";
import BottomSheet from "../../src/components/BottomSheet/BottomSheet";
import SettingsPanel, { type PageId } from "../../src/components/Settings/SettingsPanel";

function pressBack() {
  if (phone.listeners.size === 0) phone.leftApp = true;
  for (const listener of [...phone.listeners]) listener();
}
const settle = () => new Promise((done) => setTimeout(done, 40));

const cleanups: (() => void)[] = [];

function overlay() {
  const [open, set] = createSignal(false);
  cleanups.push(
    createRoot((dispose) => {
      createAndroidBackClose(open, () => set(false));
      return dispose;
    }),
  );
  return { open, set };
}

beforeEach(() => {
  Object.assign(phone, { android: true, leftApp: false, refuse: false });
});

afterEach(async () => {
  phone.refuse = false;
  for (const cleanup of cleanups.splice(0)) cleanup();
  await settle();
  // Nothing open: Back must be Android's own again, never swallowed.
  expect(phone.listeners.size).toBe(0);
});

describe("createAndroidBackClose", () => {
  it("closes an open overlay, then leaves the app", async () => {
    const sheet = overlay();
    sheet.set(true);
    await settle();
    pressBack();
    expect(sheet.open()).toBe(false);
    await settle();
    expect(phone.leftApp).toBe(false);
    pressBack();
    expect(phone.leftApp).toBe(true);
  });

  it("gives Back back to Android even when that was refused at first", async () => {
    const sheet = overlay();
    sheet.set(true);
    await settle();
    phone.refuse = true;
    pressBack();
    expect(sheet.open()).toBe(false);
    await settle();
    phone.refuse = false;
    pressBack(); // still caught, but it repairs the listener
    await settle();
    pressBack();
    expect(phone.leftApp).toBe(true);
  });

  it("closes the newest first, also when a lower one closed by itself", async () => {
    const [drawer, chat, sheet] = [overlay(), overlay(), overlay()];
    for (const o of [drawer, chat, sheet]) o.set(true);
    chat.set(false);
    await settle();
    expect(phone.listeners.size).toBe(1);
    pressBack();
    expect([drawer.open(), sheet.open()]).toEqual([true, false]);
    pressBack();
    expect(drawer.open()).toBe(false);
    expect(phone.leftApp).toBe(false);
  });

  it("changing what the drawer shows does not put it above a newer overlay", async () => {
    const [panel, setPanel] = createSignal("files");
    cleanups.push(
      createRoot((dispose) => {
        createAndroidBackClose(() => panel() !== "", () => setPanel(""));
        return dispose;
      }),
    );
    const sheet = overlay();
    sheet.set(true);
    setPanel("search");
    await settle();
    pressBack();
    expect([panel(), sheet.open()]).toEqual(["search", false]);
  });

  it("keeps working after Android refused the listener once", async () => {
    const sheet = overlay();
    phone.refuse = true;
    sheet.set(true);
    await settle();
    phone.refuse = false;
    sheet.set(false);
    sheet.set(true);
    await settle();
    pressBack();
    expect(sheet.open()).toBe(false);
  });

  it("does nothing on other platforms", async () => {
    phone.android = false;
    overlay().set(true);
    await settle();
    expect(phone.listeners.size).toBe(0);
  });
});

describe("the menu and Settings", () => {
  function app() {
    const host = document.createElement("div");
    document.body.append(host);
    const [menu, setMenu] = createSignal(false);
    const [settings, setSettings] = createSignal<PageId | null>(null);
    const dispose = render(
      () => (
        <>
          <Show when={menu()}>
            <BottomSheet title="More" onClose={() => setMenu(false)}>
              <button
                onClick={() => {
                  setMenu(false);
                  setSettings("index");
                }}
              >
                Settings
              </button>
            </BottomSheet>
          </Show>
          <Show when={settings()}>
            {(page) => <SettingsPanel initialPage={page()} onClose={() => setSettings(null)} />}
          </Show>
        </>
      ),
      host,
    );
    cleanups.push(() => {
      dispose();
      host.remove();
    });
    return {
      setMenu,
      setSettings,
      menuOpen: menu,
      settingsOpen: () => settings() !== null,
      title: () => host.querySelector("h2")?.textContent,
      tap: (text: string) => {
        const button = [...host.querySelectorAll("button")].find(
          (b) => b.textContent?.includes(text) || b.getAttribute("aria-label")?.includes(text),
        );
        if (!button) throw new Error(`no button "${text}"`);
        button.click();
      },
    };
  }

  it("Settings opens and stays open every time, not just the first", async () => {
    const ui = app();
    for (let round = 1; round <= 4; round++) {
      ui.setMenu(true);
      await settle();
      ui.tap("Settings");
      await settle();
      expect([ui.menuOpen(), ui.settingsOpen()], `round ${round}`).toEqual([false, true]);
      if (round % 2) pressBack();
      else ui.tap("Close");
      await settle();
      expect(ui.settingsOpen(), `round ${round}`).toBe(false);
    }
    expect(phone.leftApp).toBe(false);
  });

  it("About → Back → Back returns to the notes and stays in the app", async () => {
    const ui = app();
    ui.setSettings("index");
    await settle();
    for (let visit = 0; visit < 2; visit++) {
      ui.tap("About");
      expect(ui.title()).toBe("About");
      await settle();
      pressBack();
      expect([ui.settingsOpen(), ui.title()]).toEqual([true, "Settings"]);
    }
    pressBack();
    expect(ui.settingsOpen()).toBe(false);
    expect(phone.leftApp).toBe(false);
  });

  it("Back from a page opened directly goes to the Settings list", async () => {
    const ui = app();
    ui.setSettings("ai");
    await settle();
    pressBack();
    expect([ui.settingsOpen(), ui.title()]).toEqual([true, "Settings"]);
  });
});

describe("every overlay handles Back the same way", () => {
  const src = join(process.cwd(), "src");
  const files = readdirSync(src, { recursive: true, encoding: "utf8" })
    .map((file) => file.replaceAll("\\", "/"))
    .filter((file) => /\.tsx?$/.test(file))
    .map((file) => ({ file, code: readFileSync(join(src, file), "utf8") }));

  it("nothing uses the browser history", () => {
    const users = files
      .filter(({ code }) => /["']popstate["']|\bhistory\.(pushState|replaceState|back|go|forward)\(/.test(code))
      .map(({ file }) => file)
      .filter((file) => file !== "app/android-back-close.ts"); // names it in a comment
    expect(users).toEqual([]);
  });

  it("everything that covers the screen or a panel closes with Back", () => {
    const exempt = [
      "app/LeftPane.tsx", // the drawer: App.tsx handles it
      "components/Onboarding/Onboarding.tsx", // first screen: Back leaves the app
      "components/Sidebar/BacklinksPopover.tsx", // status bar, not shown on phones
    ];
    const missing = files
      // A full-screen layer, a dialog, or a dark sheet over part of the screen.
      .filter(({ code }) =>
        /class="fixed inset-0|role="dialog"|\binset-0\b[^"`]*\bbg-black\//.test(code),
      )
      .filter(({ code }) => !code.includes("createAndroidBackClose("))
      .map(({ file }) => file);
    expect(missing).toEqual(exempt);
  });
});
