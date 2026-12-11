import qrcode from "qrcode-generator";

/**
 * Pairing QR rendering — pure helpers, kept out of the panel so they can be
 * unit-tested (including a decode round-trip with the same jsQR the scanner
 * uses).
 *
 * Why this exists (field report 2026-11-28): the pairing code from a Windows
 * PC on an IPv6 network grew to ~400–490 chars, and the panel drew it with
 * `createSvgTag` into a fixed 200px box — 2–3 blurry, anti-aliased screen
 * pixels per dot. Phones could not read it. The fix on this side:
 *  - our own SVG with `shape-rendering="crispEdges"`, so dots are hard-edged
 *    black/white instead of grey smears;
 *  - a display size that gives every dot a whole number of device pixels
 *    ({@link qrDisplaySize}), bigger by default, with an enlarge view;
 *  - the full 4-module quiet zone the QR spec asks for.
 * (The Rust side also trims the ticket — see `ticket_addrs` in
 * `sync/transport/iroh.rs`.)
 */

/** Quiet zone (blank border) in modules. The QR spec asks for 4. */
export const QR_QUIET_ZONE = 4;

export interface PairingQr {
  /** Modules per side, without the quiet zone. */
  modules: number;
  /** Modules per side including the quiet zone (= the SVG viewBox size). */
  size: number;
  /** Module lookup, without the quiet zone (row, col in 0..modules). */
  isDark: (row: number, col: number) => boolean;
  /** Self-contained SVG markup (white background, black modules). */
  svg: string;
}

/**
 * Encode `text` as a QR code. Error correction "L" (lowest): the pairing
 * code is long, so lower redundancy means fewer, bigger dots; it is shown on
 * a clean screen at close range, where the extra redundancy buys little.
 */
export function buildPairingQr(text: string): PairingQr {
  const qr = qrcode(0, "L");
  qr.addData(text);
  qr.make();
  const n = qr.getModuleCount();
  const q = QR_QUIET_ZONE;
  const size = n + 2 * q;
  // One path, one sub-path per horizontal run of dark modules.
  let d = "";
  for (let r = 0; r < n; r++) {
    let c = 0;
    while (c < n) {
      if (!qr.isDark(r, c)) {
        c++;
        continue;
      }
      const start = c;
      while (c < n && qr.isDark(r, c)) c++;
      const run = c - start;
      d += `M${start + q} ${r + q}h${run}v1h-${run}z`;
    }
  }
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${size} ${size}"` +
    ` width="100%" height="100%" shape-rendering="crispEdges"` +
    ` role="img" aria-label="Pairing QR code">` +
    `<rect width="${size}" height="${size}" fill="#fff"/>` +
    `<path fill="#000" d="${d}"/></svg>`;
  return { modules: n, size, isDark: (r, c) => qr.isDark(r, c), svg };
}

/**
 * The CSS size (px) to draw a QR of `size` modules (quiet zone included) so
 * it is as large as possible within `maxCssPx` while every module is a whole
 * number of DEVICE pixels — no module is drawn 2px wide next to one drawn 3px
 * wide, which is what makes a dense code hard to scan. Never below 1 device
 * pixel per module.
 */
export function qrDisplaySize(
  size: number,
  maxCssPx: number,
  devicePixelRatio: number,
): number {
  const dpr =
    Number.isFinite(devicePixelRatio) && devicePixelRatio > 0
      ? devicePixelRatio
      : 1;
  const perModule = Math.max(1, Math.floor((maxCssPx * dpr) / size));
  return (perModule * size) / dpr;
}
