/**
 * Pure helpers for the pairing QR scanner (`QrScanner.tsx`), split out so
 * they can be unit-tested without a camera.
 */

/**
 * The centered square of a `w`×`h` video frame — exactly the region the
 * square, `object-cover` preview shows, i.e. what the user is aiming at.
 * Decoding only this region keeps full camera resolution on the code while
 * skipping pixels the user can't see.
 */
export function centerSquare(
  w: number,
  h: number,
): { sx: number; sy: number; side: number } {
  const side = Math.max(0, Math.min(w, h));
  return {
    sx: Math.floor((w - side) / 2),
    sy: Math.floor((h - side) / 2),
    side,
  };
}

/** The slice of the Shape Detection API we use. Not in lib.dom yet. */
export interface QrDetector {
  detect(source: CanvasImageSource): Promise<Array<{ rawValue: string }>>;
}
interface BarcodeDetectorCtor {
  new (options: { formats: string[] }): QrDetector;
  getSupportedFormats?: () => Promise<string[]>;
}

/** Outcome of one platform-reader attempt. `ok: false` = the reader threw or
 *  never answered; the scanner then stops using it (jsQR carries on). */
export type DetectOutcome = { ok: true; text: string | null } | { ok: false };

/**
 * Run one platform-reader `detect`, but never wait longer than `ms`: a
 * `detect()` that never settles would otherwise stall the scan loop for good
 * (jsQR only runs on the turns in between). Generous by default — the first
 * call on Android can load the Play-services model.
 */
export async function detectWithTimeout(
  detector: QrDetector,
  source: CanvasImageSource,
  ms = 4000,
): Promise<DetectOutcome> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timedOut = new Promise<DetectOutcome>((resolve) => {
    timer = setTimeout(() => resolve({ ok: false }), ms);
  });
  const attempt = detector
    .detect(source)
    .then(
      (found): DetectOutcome => ({
        ok: true,
        text: found.find((b) => b.rawValue)?.rawValue ?? null,
      }),
    )
    .catch((): DetectOutcome => ({ ok: false }));
  try {
    return await Promise.race([attempt, timedOut]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * The platform's own QR reader, when there is one: `BarcodeDetector` exists
 * in Chrome/Android WebView 83+ (backed by Google Play services) and reads
 * dense codes from a camera far better than jsQR. `null` when unavailable —
 * the scanner then uses jsQR only. Never throws.
 *
 * Even a non-null detector can silently find nothing (e.g. a phone without
 * Play services), so the scanner keeps jsQR running alongside it.
 */
export async function createNativeQrDetector(
  scope: { BarcodeDetector?: unknown } = globalThis as {
    BarcodeDetector?: unknown;
  },
): Promise<QrDetector | null> {
  const Ctor = scope.BarcodeDetector as BarcodeDetectorCtor | undefined;
  if (typeof Ctor !== "function") return null;
  try {
    if (typeof Ctor.getSupportedFormats === "function") {
      const formats = await Ctor.getSupportedFormats();
      if (!formats.includes("qr_code")) return null;
    }
    return new Ctor({ formats: ["qr_code"] });
  } catch {
    /* no usable platform reader — jsQR alone */
    return null;
  }
}
