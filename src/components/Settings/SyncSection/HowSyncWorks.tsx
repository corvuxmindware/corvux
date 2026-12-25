import { createSignal, Show } from "solid-js";

/// "How sync works" explainer — a collapsed-by-default help box shown near
/// the top of the Sync settings panel, so a user can read it *before*
/// deciding to enable sync (the rest of the panel only renders once sync is
/// on). Mirrors the "If sync gets stuck" recovery box's visual pattern.
///
/// The privacy copy is deliberately honest about the transport: notes are
/// end-to-end encrypted (no server can ever read them), but device discovery
/// + relay currently ride a third-party discovery service that can see the
/// devices' network addresses. We describe *what* is visible, not the vendor
/// name (which is slated to move to self-hosted). Do NOT regress this into
/// "no relays are ever used" — that was the old, inaccurate claim from the
/// pre-relay "strict P2P only" era and it does not match the shipped build
/// (iroh direct QUIC, with relay and public discovery only when the user
/// opts out of strict P2P; LAN devices also find each other via local
/// network discovery). See engine/dial.rs and engine/lan_hint.rs.
///
/// The "after both restart" sentence names platforms ON PURPOSE. Local
/// network discovery has no working path on iPhone yet (native
/// Bonjour is not built, and the Rust mDNS path is unverified there), so the
/// copy must not promise it. The other platforms say "should … (not yet
/// tested on real devices)" until each platform is proven on a device
/// (review 2026-12-20 #9). Update this and the twin sentence in
/// RecoveryHelp.tsx together.
export default function HowSyncWorks() {
  const [open, setOpen] = createSignal(false);

  return (
    <div class="border border-border rounded">
      <button
        class="w-full flex items-center justify-between px-3 py-2 text-xs text-text-secondary hover:bg-bg-hover"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open()}
      >
        <span class="font-medium">How sync works</span>
        <span class="text-text-muted">{open() ? "−" : "+"}</span>
      </button>
      <Show when={open()}>
        <div class="px-3 pb-3 text-[11px] text-text-muted leading-relaxed space-y-2 border-t border-border pt-2">
          <p>
            <strong class="text-text-secondary">What it does.</strong> Sync
            copies your notes between your own devices. No account, no cloud
            storage — your notes live on your devices, not on our servers.
          </p>
          <div>
            <strong class="text-text-secondary">How to set it up.</strong>
            <ol class="list-decimal list-inside mt-1 space-y-0.5">
              <li>
                On this device, turn on sync. It shows a QR code and a 6-digit
                PIN.
              </li>
              <li>
                On your other device: Settings → Sync → Scan, point it at the QR
                code, type the PIN.
              </li>
              <li>
                Done. After the first pairing, your devices reconnect on their
                own whenever both are open. After both restart, devices on the
                same network should find each other again on Windows, Android
                and Mac (not yet tested on real devices). On iPhone this does
                not work yet: if they stay apart, scan the QR code again.
              </li>
            </ol>
          </div>
          <p>
            <strong class="text-text-secondary">Is it private?</strong> Yes. Your
            notes are end-to-end encrypted — no server can read them, ever. By
            default Corvux syncs <strong>directly between your own devices</strong>,
            with no Corvux server in the path. To help your devices find each
            other it does publish their network addresses to a third-party
            discovery service (it sees that your devices are online and their
            addresses — never your notes).
          </p>
          <p>
            <strong class="text-text-secondary">Local network access.</strong> On
            iPhone, and on a Mac with macOS 15 or later, Corvux asks to use your local network so it can
            find your other devices on the same Wi-Fi. If you choose Don't Allow,
            your notes stay on this device and you can keep editing, but syncing
            with devices on the same network may stop until you allow it again.
            Your pairings are kept. To change it, open Local Network in your
            system Privacy & Security settings and switch Corvux back on.
          </p>
          <p>
            <strong class="text-text-secondary">Optional: encrypted forwarding.</strong>{" "}
            Off on a new install. It is switched on by turning off “Only sync directly
            between my devices” in the queue settings. Your <em>encrypted</em>{" "}
            data can then pass through a third-party relay server so a device on
            a different network can be reached. The relay only forwards it — it
            does not store it and cannot read your notes.
          </p>
          <p>
            <strong class="text-text-secondary">Optional: offline delivery.</strong>{" "}
            Off on a new install. It needs forwarding to be on (the same setting) and a
            queue address you enter. A queue then holds your <em>encrypted</em>{" "}
            changes for up to 30 days so a device that is offline can pick them
            up later, and deletes them once delivered. It cannot read your
            notes.
          </p>
          <div>
            <strong class="text-text-secondary">Current limits.</strong>
            <ul class="list-disc list-inside mt-1 space-y-0.5">
              <li>Markdown notes and referenced image/audio attachments sync.</li>
              <li>Attachments over 8 MB stay local.</li>
              <li>
                Both devices need to be online around the same time unless the
                optional queue is configured.
              </li>
            </ul>
          </div>
        </div>
      </Show>
    </div>
  );
}
