import { createSignal, onCleanup, onMount, Show } from "solid-js";
import jsQR from "jsqr";
import { createAndroidBackClose } from "../../../app/android-back-close";
import { log } from "../../../lib/log";
import { createMediaRequest } from "../../../lib/media-request";
import { reportActionError } from "../../../lib/action-error";
import {
  centerSquare,
  createNativeQrDetector,
  detectWithTimeout,
  type QrDetector,
} from "./qrScan";

/**
 * Camera-based QR scanner for the pairing flow. Opens a back-facing camera via
 * `getUserMedia`, scans each frame with `jsQR`, and calls `onResult` once with
 * the decoded string (the pairing ticket), then tears the camera down.
 *
 * ## Lens selection (the Samsung ultra-wide problem)
 *
 * `facingMode: "environment"` alone picks an arbitrary back camera — on
 * multi-lens phones (e.g. Samsung) that's frequently the **ultra-wide**, which
 * can't focus on a close QR and shrinks it in a wide field of view. We:
 *   1. open with `facingMode` to get permission (labels are only exposed after
 *      a grant),
 *   2. `enumerateDevices()` and pick the **main** back lens — by label when the
 *      OS gives semantic ones, else the lowest `camera2 N` index (the main lens
 *      on Samsung),
 *   3. enable continuous autofocus where supported,
 *   4. expose a **Switch camera** button, because Samsung's WebView labels are
 *      non-semantic ("camera2 0, facing back") and no heuristic is perfect — the
 *      manual override is the reliable fallback.
 *
 * ## Cross-platform
 * - **Android WebView**: `getUserMedia({video})` triggers wry's
 *   `onPermissionRequest` → OS `CAMERA` grant (same path as the mic recorder).
 * - **iOS WKWebView / macOS**: needs `NSCameraUsageDescription`; `playsinline`
 *   keeps the preview from going fullscreen.
 *
 * ## Why the <video> is built with `document.createElement` (iOS black preview)
 * Solid compiles JSX `<video>` into a clone of a `<template>`'s content (an
 * element born in the template's inert document, adopted on insert). On iOS
 * WKWebView such a <video> plays the camera stream — `readyState` 4, frames
 * readable via `drawImage`, so jsQR still decodes — but WebKit never composites
 * its video layer: the preview is the container's black background. Verified
 * on-device 2026-11-06 (iPhone 16 Pro): template clone → black; the SAME stream
 * in a `createElement` / `importNode` <video> → live picture. So the element is
 * created imperatively and inserted as a node. Do not move it back into JSX.
 *
 * ## Decoding (dense codes — field report 2026-11-28)
 * A pairing code from a PC on an IPv6 network was too dense for jsQR on a
 * 1280×720 full frame. Now: ask for 1920×1080; decode only the centered
 * square the preview shows (full resolution where the user aims, and never a
 * code the user can't see); and use the platform's own reader
 * (`BarcodeDetector`, Android WebView + Play services) when present,
 * alternating with jsQR because a present-but-broken platform reader can
 * silently find nothing, and bounded by a timeout because it could hang.
 *
 * The PIN is intentionally NOT in the QR — it stays manual as the out-of-band
 * MitM check. Scanning only fills the ticket.
 */

// `focusMode` isn't in the standard DOM lib types yet; narrow extensions keep
// us off `any` (project rule) while reading the experimental capability.
type FocusCapabilities = MediaTrackCapabilities & { focusMode?: string[] };
type FocusConstraint = MediaTrackConstraintSet & { focusMode?: string };

export default function QrScanner(props: {
  onResult: (ticket: string) => void;
  onError: (message: string) => void;
  onCancel: () => void;
}) {
  // Imperative, NOT JSX — see "Why the <video> is built with createElement".
  const video = document.createElement("video");
  video.className = "w-full h-full object-cover";
  video.muted = true;
  video.playsInline = true;
  video.setAttribute("playsinline", "");
  let canvas!: HTMLCanvasElement;
  const [status, setStatus] = createSignal<"starting" | "scanning">("starting");
  createAndroidBackClose(() => true, cancel);
  const [cameras, setCameras] = createSignal<MediaDeviceInfo[]>([]);
  const [camIndex, setCamIndex] = createSignal(0);

  const camera = createMediaRequest();
  let stream: MediaStream | null = null;
  let raf: number | null = null;
  let done = false;
  // The platform QR reader, when the WebView has one (see qrScan.ts).
  let detector: QrDetector | null = null;

  function stopStream() {
    if (stream) {
      for (const track of stream.getTracks()) track.stop();
      stream = null;
    }
  }
  function cleanup() {
    done = true;
    camera.cancel();
    if (raf !== null) {
      cancelAnimationFrame(raf);
      raf = null;
    }
    stopStream();
    video.srcObject = null;
  }
  onCleanup(cleanup);

  function cancel() {
    cleanup();
    props.onCancel();
  }

  /** (Re)open a camera by deviceId, or the default back camera if omitted.
   *  Does nothing once the scanner is closed. */
  async function openCamera(deviceId?: string): Promise<void> {
    if (done) return;
    stopStream();
    // Request a high capture resolution: the pairing ticket is ~290–380
    // chars, so the QR is dense (many small modules). At default webcam
    // resolution jsQR can't resolve the modules; 1080p gives it room to read
    // the code from a distance the lens can still focus at. `ideal`, so a
    // camera that can't do it falls back to its best mode instead of failing.
    const resolution = {
      width: { ideal: 1920 },
      height: { ideal: 1080 },
    };
    const videoConstraints: MediaTrackConstraints = deviceId
      ? { deviceId: { exact: deviceId }, ...resolution }
      : { facingMode: { ideal: "environment" }, ...resolution };
    const opened = await camera.open({ video: videoConstraints, audio: false });
    if (!opened) return; // closed, or another camera was picked, while waiting
    stream = opened;
    video.muted = true;
    video.setAttribute("playsinline", "true");
    video.srcObject = opened;
    try {
      await video.play();
    } catch {
      /* some webviews resolve play() late; the rAF loop still reads frames */
    }
    // Best-effort continuous autofocus — helps a close QR snap into focus,
    // especially after switching away from a fixed-focus ultra-wide lens.
    const track = opened.getVideoTracks()[0];
    try {
      if (track && typeof track.getCapabilities === "function") {
        const caps = track.getCapabilities() as FocusCapabilities;
        if (caps.focusMode?.includes("continuous")) {
          await track.applyConstraints({
            advanced: [{ focusMode: "continuous" } as FocusConstraint],
          });
        }
      }
    } catch {
      /* focus tuning is best-effort; scanning works without it */
    }
  }

  /** Back-facing video inputs (fallback: all video inputs if labels are bare). */
  function backCameras(list: MediaDeviceInfo[]): MediaDeviceInfo[] {
    const vids = list.filter((d) => d.kind === "videoinput");
    const back = vids.filter((d) => /back|rear|environment/i.test(d.label));
    return back.length > 0 ? back : vids;
  }

  /** Best-guess index of the *main* back lens within `back`. */
  function preferredIndex(back: MediaDeviceInfo[]): number {
    const isAux = (l: string) =>
      /ultra|wide.?angle|tele|zoom|depth|mono|infrared|\bir\b/i.test(l);
    // If the OS gives semantic labels AND flags some as aux, pick a non-aux one.
    if (back.some((d) => isAux(d.label))) {
      const main = back.findIndex((d) => d.label && !isAux(d.label));
      if (main >= 0) return main;
    }
    // Samsung WebView: labels are "camera2 N, facing back" — the main lens is
    // typically the lowest N. Fall back to that ordering.
    let bestIdx = 0;
    let bestN = Number.POSITIVE_INFINITY;
    back.forEach((d, i) => {
      const m = d.label.match(/camera2?\s+(\d+)/i);
      const n = m ? Number.parseInt(m[1], 10) : i;
      if (n < bestN) {
        bestN = n;
        bestIdx = i;
      }
    });
    return bestIdx;
  }

  /** Copy the centered square the preview shows (what the user aims at) onto
   *  the canvas. Both readers decode ONLY this — never a code outside the
   *  visible box. Returns its side in pixels (0 = no frame yet). */
  function grabCenter(ctx: CanvasRenderingContext2D): number {
    const { sx, sy, side } = centerSquare(video.videoWidth, video.videoHeight);
    if (side === 0) return 0;
    if (canvas.width !== side) {
      canvas.width = side;
      canvas.height = side;
    }
    ctx.drawImage(video, sx, sy, side, side, 0, 0, side, side);
    return side;
  }

  function scanWithJsQr(ctx: CanvasRenderingContext2D, side: number): string | null {
    const frame = ctx.getImageData(0, 0, side, side);
    const code = jsQR(frame.data, side, side, { inversionAttempts: "dontInvert" });
    return code?.data ? code.data : null;
  }

  function startLoop() {
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    // With a platform reader, alternate it with jsQR frame by frame: the
    // platform reader is far better at dense codes, but on a phone without
    // Play services it can exist and still find nothing, forever.
    let nativeTurn = true;
    const tick = async () => {
      if (done) return;
      if (ctx && video.readyState >= video.HAVE_CURRENT_DATA) {
        const side = grabCenter(ctx);
        let text: string | null = null;
        if (side > 0 && detector && nativeTurn) {
          // The canvas isn't redrawn until this settles (bounded by the
          // timeout), so the reader sees a stable frame.
          const out = await detectWithTimeout(detector, canvas);
          if (out.ok) text = out.text;
          else detector = null; // reader threw or hung — jsQR only from here
        } else if (side > 0) {
          text = scanWithJsQr(ctx, side);
        }
        nativeTurn = !nativeTurn;
        if (done) return; // cancelled while a platform detect was pending
        if (text) {
          cleanup();
          props.onResult(text.trim());
          return;
        }
      }
      raf = requestAnimationFrame(() => void tick());
    };
    raf = requestAnimationFrame(() => void tick());
  }

  onMount(async () => {
    if (!navigator.mediaDevices?.getUserMedia) {
      props.onError("Camera isn't available on this device — paste the code instead.");
      return;
    }
    // 1) Permission + initial stream (labels become available after the grant).
    try {
      await openCamera();
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      log.warn("qr-scanner", "getUserMedia rejected", e);
      props.onError(`Camera access failed: ${msg}`);
      return;
    }
    // 2) Re-select the main back lens if the default grabbed an aux one.
    try {
      const back = backCameras(await navigator.mediaDevices.enumerateDevices());
      setCameras(back);
      if (back.length > 1) {
        const idx = preferredIndex(back);
        setCamIndex(idx);
        const want = back[idx]?.deviceId;
        const current = stream?.getVideoTracks()[0]?.getSettings().deviceId;
        if (want && want !== current) await openCamera(want);
      }
    } catch (e) {
      log.warn("qr-scanner", "camera enumerate/select failed", e);
      /* keep the default stream — still scannable */
    }
    detector = await createNativeQrDetector();
    if (done) return; // cancelled mid-setup
    setStatus("scanning");
    startLoop();
  });

  async function switchCamera() {
    const list = cameras();
    if (list.length < 2) return;
    const next = (camIndex() + 1) % list.length;
    setCamIndex(next);
    try {
      await openCamera(list[next]?.deviceId);
    } catch (e) {
      reportActionError("Couldn't switch camera", e, {
        code: "QR_CAMERA_SWITCH_FAIL",
        module: "qr-scanner",
      });
    }
  }

  return (
    <div class="space-y-2">
      <div
        class="relative bg-black rounded overflow-hidden mx-auto"
        style={{ "aspect-ratio": "1 / 1", "max-width": "240px" }}
      >
        {video}
        <canvas ref={canvas} class="hidden" />
        {/* Aiming frame */}
        <div class="absolute inset-5 border-2 border-accent/70 rounded pointer-events-none" />
        <Show when={cameras().length > 1}>
          <button
            class="absolute bottom-2 right-2 bg-black/60 hover:bg-black/80 text-white text-[11px] rounded px-2 py-1"
            onClick={switchCamera}
          >
            Switch camera
          </button>
        </Show>
      </div>
      <div class="text-text-muted text-[11px] text-center">
        {status() === "starting"
          ? "Starting camera…"
          : "Point at the QR code on the other device. Hold the phone about 15–25 cm away — the code doesn't need to fill the box."}
      </div>
      <button
        class="w-full text-text-muted text-xs hover:text-text-secondary"
        onClick={cancel}
      >
        Cancel scan
      </button>
    </div>
  );
}
