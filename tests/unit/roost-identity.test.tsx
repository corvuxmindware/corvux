// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import RoostIdentityGate from "../../src/components/Settings/SyncSection/RoostIdentityGate";
import ExternalDeleteLimit from "../../src/components/Settings/SyncSection/ExternalDeleteLimit";

const ipc = vi.hoisted(() => ({
  syncRoostIdentity: vi.fn(),
  syncExternalDeleteLimit: vi.fn(),
}));
vi.mock("../../src/lib/invoke", () => ({
  commands: ipc,
  unwrap: (p: Promise<unknown>) => p,
}));

let dispose: (() => void) | undefined;
const root = document.createElement("div");

beforeEach(() => {
  document.body.appendChild(root);
});

afterEach(() => {
  root.remove();
  dispose?.();
  dispose = undefined;
  root.replaceChildren();
  vi.resetAllMocks();
});

function mountGate() {
  const [path, setPath] = createSignal("backup");
  dispose = render(() => (
    <RoostIdentityGate path={path()}><button>Enable sync</button></RoostIdentityGate>
  ), root);
  return setPath;
}

function button(label: string) {
  return Array.from(root.querySelectorAll("button")).find((el) => el.textContent === label);
}

describe("Sync ownership", () => {
  it("offers only separate pairing for a live copy and respects native cancellation", async () => {
    ipc.syncRoostIdentity.mockResolvedValue("copy");
    mountGate();
    await vi.waitFor(() => expect(button("Make independent copy")).toBeDefined());
    expect(button("Restore original")).toBeUndefined();
    expect(button("Enable sync")).toBeUndefined();
    button("Make independent copy")!.click();
    expect(button("Make independent copy")!.disabled).toBe(true);
    await vi.waitFor(() => expect(button("Make independent copy")!.disabled).toBe(false));
    expect(ipc.syncRoostIdentity).toHaveBeenLastCalledWith("backup", "independent");
    expect(button("Enable sync")).toBeUndefined();
  });

  it("requires a reopen after restoring a folder", async () => {
    ipc.syncRoostIdentity.mockResolvedValueOnce("unconfirmed").mockResolvedValueOnce("reopen");
    mountGate();
    await vi.waitFor(() => expect(button("Restore original")).toBeDefined());
    button("Restore original")!.click();
    await vi.waitFor(() => expect(root.textContent).toContain("reopen this roost"));
    expect(ipc.syncRoostIdentity).toHaveBeenLastCalledWith("backup", "restore");
    expect(button("Enable sync")).toBeUndefined();
    expect(button("Restore original")).toBeUndefined();
  });

  it("ignores a late approval for the previous folder", async () => {
    let finish!: (status: string) => void;
    ipc.syncRoostIdentity.mockResolvedValueOnce("unconfirmed")
      .mockReturnValueOnce(new Promise<string>((resolve) => { finish = resolve; }))
      .mockResolvedValueOnce("ready");
    const switchTo = mountGate();
    await vi.waitFor(() => expect(button("Restore original")).toBeDefined());
    button("Restore original")!.click();
    switchTo("another");
    await vi.waitFor(() => expect(button("Enable sync")).toBeDefined());
    finish("reopen");
    await Promise.resolve();
    expect(button("Enable sync")).toBeDefined();
    expect(ipc.syncRoostIdentity).toHaveBeenLastCalledWith("another", "inspect");
  });

  it("blocks enabling on a failed check until retry verifies ownership", async () => {
    ipc.syncRoostIdentity.mockRejectedValueOnce(new Error("Offline")).mockResolvedValueOnce("ready");
    mountGate();
    await vi.waitFor(() => expect(root.textContent).toContain("Offline"));
    expect(button("Enable sync")).toBeUndefined();
    button("Check again")!.click();
    await vi.waitFor(() => expect(button("Enable sync")).toBeDefined());
  });
});

describe("Rolling deletion limit", () => {
  it("displays the persisted limit after cancellation, acceptance and a roost switch", async () => {
    ipc.syncExternalDeleteLimit.mockResolvedValueOnce(100).mockResolvedValueOnce(100)
      .mockResolvedValueOnce(20).mockResolvedValueOnce(500);
    const [path, setPath] = createSignal("one");
    dispose = render(() => <ExternalDeleteLimit path={path()} />, root);
    const select = () => root.querySelector("select")!;
    await vi.waitFor(() => expect(select()?.value).toBe("100"));
    for (const expected of ["100", "20"]) {
      select().value = "20";
      select().dispatchEvent(new Event("change", { bubbles: true }));
      expect(select().disabled).toBe(true);
      expect(select().value).toBe("100");
      await vi.waitFor(() => expect(select().disabled).toBe(false));
      expect(select().value).toBe(expected);
      expect(ipc.syncExternalDeleteLimit).toHaveBeenLastCalledWith("one", 20);
    }
    setPath("two");
    await vi.waitFor(() => expect(select()?.value).toBe("500"));
    expect(ipc.syncExternalDeleteLimit).toHaveBeenLastCalledWith("two", null);
  });
});
