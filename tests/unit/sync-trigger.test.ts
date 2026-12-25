// @vitest-environment happy-dom
/**
 * What the sync button learns when the engine is off.
 *
 * "Sync is on" is remembered once per install, but the saved session belongs
 * to one roost. In another roost the backend starts nothing and says so
 * (`running: false`). The button used to answer "Reconnecting…" there forever.
 */
import { createRoot } from "solid-js";
import { beforeEach, describe, expect, it, vi } from "vitest";

const backend = vi.hoisted(() => ({
  startsSync: true,
  fails: false,
  autostart: vi.fn(),
}));

vi.mock("../../src/lib/invoke", async (original) => ({
  ...(await original<typeof import("../../src/lib/invoke")>()),
  isTauri: true,
  unwrap: async (value: unknown) => value,
  commands: {
    syncStatus: async () => ({ running: false }),
    syncTryAutostart: async (roost: string) => {
      backend.autostart(roost);
      if (backend.fails) throw new Error("no");
      return { running: backend.startsSync };
    },
  },
}));
vi.mock("../../src/stores/roost", () => ({
  roostStore: { roostPath: () => "/notes" },
}));

import { createSyncStatusStore } from "../../src/stores/sync";

const tap = () => createRoot(() => createSyncStatusStore().triggerSync());

beforeEach(() => {
  Object.assign(backend, { startsSync: true, fails: false });
  backend.autostart.mockClear();
  localStorage.setItem("corvux:syncEnabled", "1");
});

describe("triggerSync with the engine off", () => {
  it("reports a start only when the backend really started", async () => {
    expect(await tap()).toBe("autostarted");
    expect(backend.autostart).toHaveBeenCalledWith("/notes");
  });

  it("asks for set-up when this roost has no saved session", async () => {
    backend.startsSync = false;
    expect(await tap()).toBe("needs-setup");
  });

  it("reports an error when the start is refused", async () => {
    backend.fails = true;
    expect(await tap()).toBe("error");
  });

  it("asks for set-up, without trying, when sync was never on", async () => {
    localStorage.removeItem("corvux:syncEnabled");
    expect(await tap()).toBe("needs-setup");
    expect(backend.autostart).not.toHaveBeenCalled();
  });
});
