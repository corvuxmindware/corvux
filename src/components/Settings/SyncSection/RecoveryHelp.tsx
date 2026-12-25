import { createSignal, Show } from "solid-js";

/**
 * "If sync gets stuck" quick-ref. Collapsed by default.
 *
 * After both devices restart, saved addresses can be stale. Devices on the
 * same network should find each other again on their own (local network
 * discovery) on Windows, Android and Mac — built, not yet device-tested, and
 * the copy says so (review 2026-12-20 #9). The first advice is to wait,
 * check both apps are open, and tap Reconnect all. On iPhone that discovery
 * has no working path yet, so the copy says so and points at
 * scanning the QR code again. Unpairing is only for a peer that says
 * "re-pair needed".
 */
export default function RecoveryHelp() {
  const [open, setOpen] = createSignal(false);
  return (
    <div class="border border-border rounded">
      <button
        class="w-full flex items-center justify-between px-3 py-2 text-xs text-text-secondary hover:bg-bg-hover"
        onClick={() => setOpen((v) => !v)}
      >
        <span class="font-medium">If sync gets stuck</span>
        <span class="text-text-muted">{open() ? "−" : "+"}</span>
      </button>
      <Show when={open()}>
        <div class="px-3 pb-3 text-[11px] text-text-muted leading-relaxed space-y-2 border-t border-border">
          <p>
            <strong class="text-text-secondary">A peer won't reconnect.</strong>{" "}
            Make sure Corvux is open on both devices and both are on the same
            network. Tap{" "}
            <strong class="text-text-secondary">Reconnect all</strong> and give it
            a few seconds. After both devices restart, devices on the same
            network should find each other again on their own on Windows,
            Android and Mac (not yet tested on real devices). On iPhone that
            does not work yet, so a peer can stay disconnected after both
            devices restart: scan the QR code again to reconnect. On iPhone,
            also check that
            Local Network access is allowed for Corvux in Settings. Unpair and
            pair again only if the peer says "re-pair needed".
          </p>
          <p>
            <strong class="text-text-secondary">A note has the wrong content
            on one device.</strong> The most recent edit on either device wins
            after the next sync. To force a direction, open the note on the
            "good" device, save once (any whitespace edit), and the change
            propagates. CRDT merges line-level — if both sides edited the
            same line concurrently, both versions appear and you reconcile
            manually.
          </p>
          <p>
            <strong class="text-text-secondary">Sync looks idle even though both
            devices are online.</strong> Use{" "}
            <strong class="text-text-secondary">Reconnect all</strong> in the
            peer list. If that doesn't help and the diagnostics show recurring
            errors, use{" "}
            <strong class="text-text-secondary">Reset sync state</strong> below
            Scan — your roost files stay intact, you just re-pair each device.
          </p>
          <p>
            <strong class="text-text-secondary">Cross-network on a hotel/cafe
            network.</strong> Most public networks block peer-to-peer. Use
            Tailscale (or any VPN that routes both devices into the same
            private subnet) and pair as if you were on a home network.
          </p>
        </div>
      </Show>
    </div>
  );
}
