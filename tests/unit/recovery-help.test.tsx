// @vitest-environment happy-dom
/**
 * Rendered-copy tests for the sync help text (review 2026-12-20).
 *
 * Two rules the review left open:
 *  - the "devices find each other again after a restart" line must name
 *    the platforms it is built for, say it is not yet device-tested, and
 *    must NOT be made for iPhone, where local network discovery has no
 *    working path yet;
 *  - the strict-P2P note in QueuePanel must describe the local-network
 *    announcement honestly: it exists, it is what reconnects a restarted
 *    pair, and it carries no names and no secret.
 */
import { describe, it, expect, afterEach } from "vitest";
import { render } from "solid-js/web";
import type { JSX } from "solid-js";
import RecoveryHelp from "../../src/components/Settings/SyncSection/RecoveryHelp";
import QueuePanel from "../../src/components/Settings/SyncSection/QueuePanel";
import { mockInvoke } from "./setup";

let dispose: (() => void) | null = null;
let container: HTMLDivElement | null = null;

afterEach(() => {
  dispose?.();
  dispose = null;
  container?.remove();
  container = null;
});

function mount(component: () => JSX.Element) {
  container = document.createElement("div");
  document.body.appendChild(container);
  dispose = render(component, container);
  return container;
}

describe("RecoveryHelp", () => {
  function openText() {
    const el = mount(() => <RecoveryHelp />);
    el.querySelector("button")!.click();
    return el.textContent ?? "";
  }

  it("promises restart recovery by platform and not for iPhone", () => {
    const text = openText();
    // "should", not a promise: no platform has passed the real-device
    // restart test yet (review 2026-12-20 #9).
    expect(text).toMatch(
      /after both devices restart, devices on the same\s+network should find each other again on their own on Windows,\s+Android and Mac/i,
    );
    expect(text).toMatch(/not yet tested on real devices/i);
    expect(text).not.toMatch(/same\s+network find each other again on their own/i);
    expect(text).toMatch(/On iPhone that does not work yet/);
    // The working way back on iPhone today.
    expect(text).toMatch(/scan the QR code again/i);
    // Never the blanket promise while H2 is unbuilt.
    expect(text).not.toMatch(/even after a restart\./i);
    expect(text).not.toMatch(/find each other again automatically/i);
  });

  it("keeps the advice that survived review: no blanket unpair, no PIN claim", () => {
    const text = openText();
    // Unpair is only for a peer that says so.
    expect(text).toMatch(/Unpair and\s+pair again only if the peer says\s+"re-pair needed"/);
    expect(text).not.toMatch(/unpair it, then re-pair from both ends/i);
    expect(text).not.toMatch(/PIN is fresh each time/i);
    // Still points at the two things a user can actually do.
    expect(text).toMatch(/Reconnect all/);
    expect(text).toMatch(/Local Network/);
  });
});

describe("QueuePanel strict-P2P note", () => {
  // The panel fills in after two IPC round-trips; let them settle.
  async function strictText() {
    mockInvoke.set("sync_get_queue_settings", () => ({
      endpoint: "",
      strict_p2p_only: true,
      active: false,
    }));
    mockInvoke.set("sync_outbox_status", () => ({ total_pending: 0, per_peer: [] }));
    const el = mount(() => <QueuePanel />);
    for (let i = 0; i < 5 && !el.textContent?.includes("Store-and-forward"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 0));
    }
    return el.textContent ?? "";
  }

  it("describes the local-network announcement without names or secrets", async () => {
    const text = await strictText();
    expect(text).toMatch(/announces this device's address on the local network/i);
    expect(text).toMatch(/find each other\s+again after a restart/);
    // It does not claim the public discovery service does that job.
    expect(text).toMatch(/the discovery service above does not\s+do that on its own/);
    // What the announcement withholds — the privacy rule from review #2.
    expect(text).toMatch(/no device name, no\s+roost name and no secret/);
    expect(text).toMatch(/stops as soon as nothing is\s+paired/);
  });

  it("keeps the honest third-party disclosure that predates this change", async () => {
    const text = await strictText();
    expect(text).toMatch(/third-party discovery service/i);
    expect(text).toMatch(/end-to-end\s+encrypted/i);
    expect(text).not.toMatch(/relays are never used/i);
  });
});
