// @vitest-environment happy-dom
/**
 * Tapping the sync button must always answer the user.
 *
 * Field bug (OnePlus 7, 2026-12-22): on phones the button's reply was hidden
 * to save space in the top bar and nothing replaced it, so a tap looked dead —
 * also when sync could not start at all.
 */
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const env = vi.hoisted(() => ({
  mobile: true,
  result: "running" as "running" | "autostarted" | "needs-setup" | "error",
  peers: 0,
}));
const toast = vi.hoisted(() => ({ show: vi.fn() }));

vi.mock("../../src/components/Toast/Toast", () => ({ toastStore: toast }));
vi.mock("../../src/lib/invoke", async (original) => ({
  ...(await original<typeof import("../../src/lib/invoke")>()),
  isTauri: true,
}));
vi.mock("../../src/lib/platform", async (original) => ({
  ...(await original<typeof import("../../src/lib/platform")>()),
  isMobile: () => env.mobile,
}));
vi.mock("../../src/stores/sync", () => ({
  syncStatusStore: {
    connecting: () => false,
    lastActivityAt: () => null,
    connectedPeers: () => env.peers,
    listening: () => true,
    incoming: () => 0,
    outgoing: () => 0,
    triggerSync: async () => env.result,
  },
}));

import SyncIndicator from "../../src/components/TopBar/SyncIndicator";

let host: HTMLElement;
let dispose = () => {};
const onNeedsSetup = vi.fn();

async function tapSync() {
  dispose = render(() => <SyncIndicator onNeedsSetup={onNeedsSetup} />, host);
  host.querySelector("button")!.click();
  await Promise.resolve();
  await Promise.resolve();
}

beforeEach(() => {
  Object.assign(env, { mobile: true, result: "running", peers: 0 });
  vi.clearAllMocks();
  host = document.createElement("div");
  document.body.append(host);
});
afterEach(() => {
  dispose();
  host.remove();
});

describe("sync button on a phone", () => {
  it.each([
    ["running", 1, "Sync is live", "info"],
    ["running", 0, "Sync is on. No other device is connected.", "info"],
    ["autostarted", 0, "Reconnecting…", "info"],
    ["error", 0, "Sync couldn't start. Open Settings → Sync to see why.", "warning"],
  ] as const)("%s with %i connected says so", async (result, peers, message, type) => {
    Object.assign(env, { result, peers });
    await tapSync();
    expect(toast.show).toHaveBeenCalledExactlyOnceWith(message, type);
  });

  it("opens Settings when sync was never set up", async () => {
    env.result = "needs-setup";
    await tapSync();
    expect(onNeedsSetup).toHaveBeenCalledOnce();
    expect(toast.show).not.toHaveBeenCalled();
  });

  it("keeps the short note beside the button on a computer", async () => {
    env.mobile = false;
    await tapSync();
    expect(host.textContent).toContain("Sync is live");
    expect(toast.show).not.toHaveBeenCalled();
  });
});
