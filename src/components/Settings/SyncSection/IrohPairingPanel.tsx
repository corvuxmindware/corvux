import {
  createSignal,
  createMemo,
  createEffect,
  onCleanup,
  Show,
  Match,
  Switch,
} from "solid-js";
import { Portal } from "solid-js/web";
import { createAndroidBackClose } from "../../../app/android-back-close";
import { commands, unwrap } from "../../../lib/invoke";
import { isSecurityCancel } from "../../../lib/error";
import { reportActionError } from "../../../lib/action-error";
import { isMobile } from "../../../lib/platform";
import { syncStatusStore } from "../../../stores/sync";
import { roostStore } from "../../../stores/roost";
import QrScanner from "./QrScanner";
import { mergeConfirmationFor, roostFolderName } from "./pairingRoost";
import { buildPairingQr, qrDisplaySize } from "./pairingQr";

/** Largest inline QR (CSS px). Sized so a ~290–380-char code is 3–5 device
 *  pixels per dot on a laptop screen; see `pairingQr.ts`. */
const INLINE_QR_MAX_PX = 300;
/** Upper bound for the enlarged view, whatever the window size. */
const ENLARGED_QR_MAX_PX = 720;

function devicePixelRatio(): number {
  return typeof window !== "undefined" ? window.devicePixelRatio || 1 : 1;
}

/// Cross-network sync pairing panel (iroh transport).
///
/// State machine, NOT a "show both halves and let the user figure it out"
/// layout. Pairing is asymmetric: one device shows a code, the other
/// enters it. Showing both options on both devices was demonstrably
/// confusing — users assumed they had to do both halves.
///
/// Modes:
///
/// - `choose`     — landing state. Two big buttons: show OR enter.
/// - `showing`    — host generated a code; render QR + PIN + waiting indicator.
/// - `entering`   — joiner is filling out the ticket + PIN form.
/// - `confirmMerge` — joiner's roost already has notes: confirm that pairing
///                  will merge both roosts (permanently) before dialing.
/// - `connecting` — joiner submitted; awaiting handshake completion.
/// - `connected`  — pair succeeded. Same surface used by both sides; the
///                  host transitions here when it receives `peer_connected`,
///                  the joiner transitions here when its connect call
///                  resolves successfully.
///
/// We listen on `sync://event` for `peer_connected` so the host's
/// "waiting" view updates automatically when someone scans + types the
/// PIN — that's the popup-style feedback the user asked for, just
/// inline in the panel instead of a modal.

type Mode =
  | { kind: "choose" }
  | { kind: "showing"; ticket: string; pin: string }
  | { kind: "entering" }
  | { kind: "confirmMerge"; roost: string; notes: number }
  | { kind: "connecting" }
  | { kind: "connected"; peer: string };

// The hosting PIN is now owned by the backend (sticky, get-or-create) and
// returned by `syncListenIroh` — the panel no longer mints one client-side,
// because a fresh PIN on every "Show code" click silently broke reconnect for
// every already-paired device.

export default function IrohPairingPanel() {
  const [mode, setMode] = createSignal<Mode>({ kind: "choose" });
  const [error, setError] = createSignal<string | null>(null);

  // Form state for the "entering" mode. Lives outside `mode` so the
  // user's typing doesn't get reset by an unrelated state transition
  // (e.g. a `peer_connected` event arriving while they're typing).
  const [peerTicket, setPeerTicket] = createSignal("");
  const [peerPin, setPeerPin] = createSignal("");
  // Camera QR-scan sub-state of the "entering" mode. When true, the panel
  // shows the live camera scanner instead of the paste form; a successful
  // scan fills `peerTicket` and flips back. Paste stays available as a
  // fallback for devices/users where the camera isn't an option.
  const [scanning, setScanning] = createSignal(false);
  // Host side: full-window QR view (for a phone that can't read the inline
  // one), and a short "Copied" confirmation for the Copy code button.
  const [enlarged, setEnlarged] = createSignal(false);
  const [copied, setCopied] = createSignal(false);

  // Subscribe to engine events so the host's "showing" panel auto-flips
  // to "connected" when the other device finishes pairing. Without
  // this, the host would have to refresh status manually to see what
  // happened — defeats the "just works" pairing UX.
  // AUDIT-027: subscribe via the syncStatusStore fan-out — one Tauri
  // listener feeds every consumer instead of opening a fourth one here.
  let unlisten: (() => void) | null = null;
  createEffect(() => {
    const m = mode();
    if (m.kind !== "showing") return;
    unlisten = syncStatusStore.onEvent((ev) => {
      if (ev.kind === "peer_connected") {
        setMode({
          kind: "connected",
          peer: ev.display_name || "the other device",
        });
      }
    });
    onCleanup(() => {
      if (unlisten) {
        unlisten();
        unlisten = null;
      }
    });
  });

  const showCode = async () => {
    setError(null);
    try {
      // rotate=false → reuse the persisted (sticky) hosting PIN so re-opening
      // this panel shows the SAME code and existing pairings keep working.
      const info = await unwrap(commands.syncListenIroh(false));
      setMode({ kind: "showing", ticket: info.ticket, pin: info.pin });
    } catch (e) {
      // R1-in: the native reveal confirmation was cancelled — a choice, not
      // a failure.
      setError(isSecurityCancel(e) ? "Pairing cancelled." : String(e));
    }
  };

  const startEntering = () => {
    setError(null);
    setPeerTicket("");
    setPeerPin("");
    setScanning(false);
    setMode({ kind: "entering" });
  };

  const submitEntered = async () => {
    const ticket = peerTicket().trim();
    if (ticket.length === 0) {
      setError("Paste the code from the other device first");
      return;
    }
    if (peerPin().length !== 6) {
      setError("PIN must be 6 digits");
      return;
    }
    setError(null);
    // Pairing only checks that the folder names match, then union-merges both
    // roosts for good — so if this one already has notes, make the user say
    // yes to that merge first. An empty roost just joins; no prompt.
    const merge = mergeConfirmationFor(
      roostStore.roostPath(),
      roostStore.noteCount(),
    );
    if (merge) {
      setMode({ kind: "confirmMerge", ...merge });
      return;
    }
    await connect();
  };

  const connect = async () => {
    const ticket = peerTicket().trim();
    setError(null);
    setMode({ kind: "connecting" });
    try {
      await unwrap(commands.syncConnectIroh(ticket, peerPin()));
      // The success transition relies on the connect call returning a
      // peer device id; if we got here without an error, pairing
      // landed. Swap to "connected" so the user sees confirmation
      // immediately rather than waiting for the next status poll.
      setMode({ kind: "connected", peer: "the other device" });
    } catch (e) {
      // R1: the native first-pair dialog was cancelled — a choice, not a
      // failure. Show it as such instead of the raw backend token.
      setError(isSecurityCancel(e) ? "Pairing cancelled." : String(e));
      setMode({ kind: "entering" });
    }
  };

  const reset = () => {
    setError(null);
    setPeerTicket("");
    setPeerPin("");
    setScanning(false);
    setEnlarged(false);
    setCopied(false);
    setMode({ kind: "choose" });
  };

  // QR encoding lives at the panel level (not inside a `showing` branch)
  // so we don't recompute it whenever the user types in another field.
  // `qrcode-generator` allocates per call; gating with a memo keeps the
  // SVG stable across unrelated re-renders.
  const showing = createMemo(() => {
    const m = mode();
    return m.kind === "showing" ? m : null;
  });
  const qr = createMemo(() => {
    const m = showing();
    return m ? buildPairingQr(m.ticket) : null;
  });
  const inlineQrPx = () => {
    const q = qr();
    return q ? qrDisplaySize(q.size, INLINE_QR_MAX_PX, devicePixelRatio()) : 0;
  };
  const enlargedQrPx = () => {
    const q = qr();
    if (!q) return 0;
    const fit =
      typeof window !== "undefined"
        ? Math.min(window.innerWidth, window.innerHeight - 140) * 0.9
        : ENLARGED_QR_MAX_PX;
    return qrDisplaySize(
      q.size,
      Math.min(Math.max(fit, INLINE_QR_MAX_PX), ENLARGED_QR_MAX_PX),
      devicePixelRatio(),
    );
  };

  // Leaving the "showing" state always closes the enlarged view.
  createEffect(() => {
    if (!showing()) setEnlarged(false);
  });
  createAndroidBackClose(enlarged, () => setEnlarged(false));
  // Esc closes the enlarged view — in the capture phase, and stopped there,
  // so the same key press doesn't also close the Settings panel behind it.
  createEffect(() => {
    if (!enlarged()) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setEnlarged(false);
      }
    };
    window.addEventListener("keydown", onKey, true);
    onCleanup(() => window.removeEventListener("keydown", onKey, true));
  });

  const copyCode = (ticket: string) => {
    navigator.clipboard
      .writeText(ticket)
      .then(() => {
        setCopied(true);
        setTimeout(() => setCopied(false), 2000);
      })
      .catch((e: unknown) =>
        reportActionError("Couldn't copy the pairing code", e, {
          code: "PAIRING_COPY_FAIL",
          module: "sync-pairing",
        }),
      );
  };

  return (
    <div class="border border-border rounded p-3 space-y-3">
      <div class="flex items-baseline justify-between">
        <div class="text-text-secondary text-xs uppercase tracking-wide">
          Pair a device
        </div>
        <span class="text-text-muted text-[10px]">cross-network · beta</span>
      </div>

      <Switch>
        {/* ── Choose role ─────────────────────────────────────────── */}
        <Match when={mode().kind === "choose"}>
          <div class="space-y-2">
            <button
              class="w-full bg-accent/10 hover:bg-accent/20 border border-accent/40 text-accent rounded px-3 py-2.5 text-sm font-medium"
              onClick={showCode}
            >
              Show pairing code
              <div class="text-[10px] font-normal text-text-muted mt-0.5">
                {isMobile()
                  ? "On THIS device — the other one will scan"
                  : "Recommended on a computer — scan it with your phone"}
              </div>
            </button>
            <button
              class="w-full bg-bg-secondary hover:bg-bg-tertiary border border-border rounded px-3 py-2.5 text-sm font-medium"
              onClick={startEntering}
            >
              Enter pairing code
              <div class="text-[10px] font-normal text-text-muted mt-0.5">
                {isMobile()
                  ? "Scan or paste the code shown on your computer"
                  : "Paste a code another device just showed"}
              </div>
            </button>
            <div
              class="text-text-muted text-[11px]"
              data-testid="pairing-direction-tip"
            >
              Pairing a phone with a computer? Show the code on the computer
              and scan it with the phone — a laptop webcam usually can't focus
              on a phone screen.
            </div>
            <Show when={error()}>
              <div class="text-red-400 text-xs">{error()}</div>
            </Show>
          </div>
        </Match>

        {/* ── Showing (host) ───────────────────────────────────────── */}
        <Match
          when={(() => {
            const m = mode();
            return m.kind === "showing" ? m : null;
          })()}
        >
          {(host) => (
            <div class="space-y-2">
              <div class="flex flex-col items-center gap-2">
                <div
                  class="bg-white rounded overflow-hidden"
                  style={{
                    width: `${inlineQrPx()}px`,
                    "max-width": "100%",
                    "aspect-ratio": "1 / 1",
                  }}
                  innerHTML={qr()?.svg ?? ""}
                  data-testid="pairing-qr"
                />
                <div class="flex items-center gap-4 text-xs">
                  <button
                    class="text-accent hover:underline"
                    onClick={() => setEnlarged(true)}
                  >
                    Make QR bigger
                  </button>
                  <button
                    class="text-accent hover:underline"
                    onClick={() => copyCode(host().ticket)}
                  >
                    {copied() ? "Copied" : "Copy code"}
                  </button>
                </div>
              </div>
              <div class="text-center">
                <div class="text-text-muted text-[10px] uppercase tracking-wide">
                  PIN
                </div>
                <div class="text-text-primary font-mono text-2xl tracking-widest">
                  {host().pin}
                </div>
              </div>
              <div class="text-text-muted text-[11px]">
                Scan it with the phone from about 15–25 cm away. If it won't
                scan, use "Make QR bigger" — or "Copy code", send it privately
                to yourself only, and paste it on the phone. Never send the PIN
                the same way.
              </div>
              <div class="flex items-center gap-2 text-text-muted text-[11px]">
                <span class="w-2 h-2 rounded-full bg-blue-400 animate-pulse" />
                Waiting for the other device to scan and enter the PIN…
              </div>
              <div
                class="text-text-muted text-[11px]"
                data-testid="host-merge-note"
              >
                {`Pairing merges this roost ("${roostFolderName(
                  roostStore.roostPath(),
                )}") with the other device's roost of the same name. Both end up with every note from both, and it can't be undone.`}
              </div>
              <button
                class="text-text-muted text-xs hover:text-text-secondary"
                onClick={reset}
              >
                Cancel
              </button>
            </div>
          )}
        </Match>

        {/* ── Entering (joiner) ────────────────────────────────────── */}
        <Match when={mode().kind === "entering" && scanning()}>
          <QrScanner
            onResult={(ticket) => {
              setPeerTicket(ticket);
              setScanning(false);
            }}
            onError={(msg) => {
              setError(msg);
              setScanning(false);
            }}
            onCancel={() => setScanning(false)}
          />
        </Match>

        <Match when={mode().kind === "entering" && !scanning()}>
          <div class="space-y-1.5">
            <div class="text-text-muted text-[11px]">
              Scan the QR on the other device, or paste its code — then type the
              PIN it shows.
            </div>
            <button
              class="w-full bg-accent/10 hover:bg-accent/20 border border-accent/40 text-accent rounded px-3 py-2 text-sm font-medium flex items-center justify-center gap-2"
              onClick={() => {
                setError(null);
                setScanning(true);
              }}
            >
              <span aria-hidden="true">⌖</span> Scan QR code
            </button>
            <div class="text-text-muted text-[10px] text-center">— or paste —</div>
            <textarea
              class="w-full bg-bg-secondary border border-border rounded px-2 py-1 text-[11px] font-mono resize-none"
              rows="2"
              placeholder="Paste pairing code"
              value={peerTicket()}
              onInput={(e) => setPeerTicket(e.currentTarget.value)}
            />
            <input
              class="w-full bg-bg-secondary border border-border rounded px-2 py-1 text-sm font-mono tracking-widest text-center"
              placeholder="6-digit PIN"
              maxLength={6}
              value={peerPin()}
              onInput={(e) =>
                setPeerPin(e.currentTarget.value.replace(/\D/g, ""))
              }
            />
            <button
              class="w-full bg-accent/10 hover:bg-accent/20 border border-accent/40 text-accent rounded px-3 py-1.5 text-sm font-medium disabled:opacity-50"
              onClick={submitEntered}
              disabled={
                peerPin().length !== 6 || peerTicket().trim().length === 0
              }
            >
              Connect
            </button>
            <button
              class="text-text-muted text-xs hover:text-text-secondary pt-1"
              onClick={reset}
            >
              Cancel
            </button>
            <Show when={error()}>
              <div class="text-red-400 text-xs">{error()}</div>
            </Show>
          </div>
        </Match>

        {/* ── Confirm merge (joiner already has notes) ─────────────── */}
        <Match
          when={(() => {
            const m = mode();
            return m.kind === "confirmMerge" ? m : null;
          })()}
        >
          {(merge) => (
            <div class="space-y-2" data-testid="merge-confirm">
              <div class="text-text-primary text-sm font-medium">
                Merge these roosts?
              </div>
              <div class="text-text-secondary text-xs leading-relaxed">
                This roost ("{merge().roost}") has {merge().notes}{" "}
                {merge().notes === 1 ? "note" : "notes"}. Pairing merges it with
                the other device's "{merge().roost}" roost: both devices end up
                with every note from both. If the same note differs on the two
                devices, one copy is kept next to it as a ".conflict" file.
              </div>
              <div class="text-amber-400 text-xs">
                This can't be undone — unpairing later stops syncing but doesn't
                separate the notes again.
              </div>
              <button
                class="w-full bg-accent/10 hover:bg-accent/20 border border-accent/40 text-accent rounded px-3 py-1.5 text-sm font-medium"
                onClick={() => void connect()}
              >
                Merge and pair
              </button>
              <button
                class="w-full text-text-muted text-xs hover:text-text-secondary pt-1"
                onClick={() => setMode({ kind: "entering" })}
              >
                Back
              </button>
            </div>
          )}
        </Match>

        {/* ── Connecting ───────────────────────────────────────────── */}
        <Match when={mode().kind === "connecting"}>
          <div class="flex items-center gap-2 text-text-secondary text-sm py-3">
            <span class="w-2 h-2 rounded-full bg-blue-400 animate-pulse" />
            Connecting…
          </div>
        </Match>

        {/* ── Connected (success) ──────────────────────────────────── */}
        <Match
          when={(() => {
            const m = mode();
            return m.kind === "connected" ? m : null;
          })()}
        >
          {(done) => (
            <div class="space-y-2">
              <div class="flex items-center gap-2 text-green-400 text-sm py-1">
                <span class="w-2 h-2 rounded-full bg-green-400" />
                Paired with {done().peer}
              </div>
              <button
                class="w-full bg-bg-secondary hover:bg-bg-tertiary border border-border rounded px-3 py-1.5 text-sm"
                onClick={reset}
              >
                Done
              </button>
            </div>
          )}
        </Match>
      </Switch>

      {/* ── Enlarged QR (host) ─────────────────────────────────────── */}
      {/* Portal: a transformed ancestor (the Settings sheet) would otherwise
          trap `position: fixed` inside it. */}
      <Show when={enlarged() && showing()}>
        {(host) => (
          <Portal>
            <div
              class="fixed inset-0 z-[1000] bg-black/85 flex flex-col items-center justify-center gap-4 p-4"
              role="dialog"
              aria-modal="true"
              aria-label="Pairing QR code, enlarged"
              data-testid="pairing-qr-enlarged"
              onClick={() => setEnlarged(false)}
            >
              <div
                class="bg-white rounded overflow-hidden"
                style={{
                  width: `${enlargedQrPx()}px`,
                  "max-width": "100%",
                  "aspect-ratio": "1 / 1",
                }}
                innerHTML={qr()?.svg ?? ""}
              />
              <div class="text-white font-mono text-3xl tracking-widest">
                PIN {host().pin}
              </div>
              <div class="text-white/70 text-xs">
                Click anywhere or press Esc to close
              </div>
            </div>
          </Portal>
        )}
      </Show>
    </div>
  );
}
