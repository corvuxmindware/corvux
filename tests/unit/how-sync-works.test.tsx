// @vitest-environment happy-dom
/**
 * Tests for `HowSyncWorks` — the collapsible sync explainer in the Sync
 * settings panel.
 *
 * Two things worth locking:
 *  1. The toggle works: collapsed by default, expands on click. (The box is
 *     shown before sync is enabled, so a broken toggle = a new user can't
 *     read how sync works at the one moment they need to.)
 *  2. The privacy copy stays HONEST. The panel previously claimed "Cloud
 *     relays are never used", which is false for the shipped build
 *     (iroh RelayMode::Default + discovery_n0). This guards against that
 *     regression: the expanded copy must state end-to-end encryption AND the
 *     third-party-connection caveat, and must NOT claim relays are never used.
 */
import { describe, it, expect, afterEach } from "vitest";
import { render } from "solid-js/web";
import HowSyncWorks from "../../src/components/Settings/SyncSection/HowSyncWorks";

let dispose: (() => void) | null = null;
let container: HTMLDivElement | null = null;

afterEach(() => {
  dispose?.();
  dispose = null;
  container?.remove();
  container = null;
});

function mount() {
  container = document.createElement("div");
  document.body.appendChild(container);
  dispose = render(() => <HowSyncWorks />, container);
  return container;
}

describe("HowSyncWorks", () => {
  it("is collapsed by default and reveals the explainer on toggle", () => {
    const el = mount();

    const toggle = el.querySelector("button");
    expect(toggle, "toggle button renders").toBeTruthy();
    expect(toggle?.getAttribute("aria-expanded")).toBe("false");
    // The header is always present; the body copy is not, while collapsed.
    expect(el.textContent).toContain("How sync works");
    expect(el.textContent).not.toContain("end-to-end encrypted");

    toggle!.click();

    expect(toggle?.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("end-to-end encrypted");
    expect(el.textContent).toContain("Settings → Sync → Scan");
  });

  it("states the honest privacy model and never claims relays are unused", () => {
    const el = mount();
    el.querySelector("button")!.click();
    const text = el.textContent ?? "";

    // Honest claims that must be present.
    expect(text).toContain("no server can read them");
    expect(text).toMatch(/third-party discovery service/i);
    expect(text).toMatch(/network addresses/i);

    // The stale, inaccurate claim must never come back.
    expect(text.toLowerCase()).not.toContain("relays are never used");
    expect(text.toLowerCase()).not.toContain("never used");
  });

  it("is honest about current sync limits", () => {
    const el = mount();
    el.querySelector("button")!.click();
    const text = el.textContent ?? "";

    expect(text).toMatch(/image\/audio attachments sync/i);
    expect(text).toMatch(/attachments over 8 MB stay local/i);
    expect(text).toMatch(/online around the same time unless the optional queue is configured/i);

    // The old limitation is stale now that attachment blob sync exists.
    expect(text).not.toMatch(/images and audio don't yet/i);
  });

  it("explains local network access, forwarding and offline delivery separately", () => {
    const el = mount();
    el.querySelector("button")!.click();
    const paragraphs = Array.from(el.querySelectorAll("p")).map((p) => p.textContent ?? "");
    const find = (label: RegExp) => paragraphs.filter((p) => label.test(p));

    // Three distinct, labelled paragraphs — not one blob that blurs them.
    const local = find(/^Local network access\./);
    const forwarding = find(/^Optional: encrypted forwarding\./);
    const offline = find(/^Optional: offline delivery\./);
    expect(local).toHaveLength(1);
    expect(forwarding).toHaveLength(1);
    expect(offline).toHaveLength(1);

    // Denying access leaves editing alone and keeps pairings; says how to undo.
    expect(local[0]).toMatch(/keep editing/i);
    expect(local[0]).toMatch(/pairings are kept/i);
    expect(local[0]).toMatch(/Local Network/);

    // Only iPhone is a shipping iOS target (iPad is a deliberate later
    // decision, tests/ios_bundle_config.rs).
    expect(local[0]).toMatch(/On iPhone, and on a Mac with macOS 15 or later/);
    expect(local[0]).not.toMatch(/iPad/);

    // Both optional features are off by default and never read notes.
    for (const p of [forwarding[0], offline[0]]) {
      expect(p).toMatch(/off on a new install/i);
      expect(p).toMatch(/cannot read your notes/i);
    }
    // Forwarding does not store; the relay is not claimed to be ours. Offline
    // delivery is the one that holds data (30 days, deleted once delivered).
    expect(forwarding[0]).toMatch(/does not store/i);
    expect(forwarding[0]).toMatch(/third-party relay/i);
    expect(offline[0]).toMatch(/30 days/);
    expect(offline[0]).toMatch(/deletes them once delivered/i);

    // They are NOT independent switches: the queue only installs when strict
    // P2P is off, and that same setting turns on the relay (sync.rs, dial.rs).
    // The copy must say so instead of calling offline delivery "separate".
    expect(forwarding[0]).toMatch(/Only sync directly between my devices/);
    expect(offline[0]).toMatch(/needs forwarding to be on/i);
    expect(offline[0]).toMatch(/queue address/i);

    // The old claim that the LAN prompt means "no traffic leaves the network".
    expect((el.textContent ?? "").toLowerCase()).not.toContain("no traffic leaves");
  });

  it("promises restart recovery only where it exists — not on iPhone", () => {
    const el = mount();
    el.querySelector("button")!.click();
    const text = el.textContent ?? "";
    // Local-network discovery after a restart has no working path on iPhone
    // yet (native Bonjour), so the copy names the platforms it is built for.
    // None of them has passed the real-device restart test yet (review
    // 2026-12-20 #9), so it says "should" and "not yet tested", never a
    // flat promise.
    expect(text).toMatch(
      /both restart, devices on the\s+same network should find each other again on Windows, Android and Mac/i,
    );
    expect(text).toMatch(/not yet tested on real devices/i);
    expect(text).not.toMatch(/same network find each other again on/i);
    expect(text).toMatch(/On iPhone this does not work yet/);
    expect(text).toMatch(/scan the QR code again/i);
    // The blanket promise must not come back before H2 is proven on a device.
    expect(text).not.toMatch(/find each other again automatically/i);
  });
});
