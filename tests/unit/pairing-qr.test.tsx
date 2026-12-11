// @vitest-environment happy-dom
/**
 * Pairing QR — field report 2026-11-28: a phone (Play 0.2.7) could not read
 * the pairing QR shown by Windows. The code had grown to ~400–490 chars (IPv6
 * addresses + the one-time secret) and was drawn blurry into a 200px box.
 *
 * Locks:
 *  1. `buildPairingQr` — the SVG it draws is exactly the QR matrix, with crisp
 *     edges and a 4-module quiet zone, and it DECODES (same jsQR the phone
 *     uses) for both today's trimmed code and a worst-case long one;
 *  2. `qrDisplaySize` — every module lands on whole device pixels;
 *  3. the scanner helpers — centered-square crop, platform reader detection;
 *  4. the panel — QR drawn at the computed size, "Make QR bigger" opens a
 *     full-window view that Esc closes without closing Settings behind it,
 *     and the "show on the computer" tip is there.
 */
import { describe, it, expect, afterEach, vi } from "vitest";
import { render } from "solid-js/web";
import jsQR from "jsqr";

const api = vi.hoisted(() => ({
  syncConnectIroh: vi.fn(),
  syncListenIroh: vi.fn(),
}));
vi.mock("../../src/lib/invoke", () => ({
  commands: api,
  unwrap: async <T,>(
    p: Promise<{ status: "ok"; data: T } | { status: "error"; error: unknown }>,
  ) => {
    const r = await p;
    if (r.status === "error") throw r.error;
    return r.data;
  },
}));
vi.mock("../../src/stores/roost", () => ({
  roostStore: { roostPath: () => "/Users/me/Notes", noteCount: () => 0 },
}));
vi.mock("../../src/stores/sync", () => ({
  syncStatusStore: { onEvent: () => () => {} },
}));
vi.mock("../../src/components/Settings/SyncSection/QrScanner", () => ({
  default: () => null,
}));

import IrohPairingPanel from "../../src/components/Settings/SyncSection/IrohPairingPanel";
import {
  buildPairingQr,
  qrDisplaySize,
  QR_QUIET_ZONE,
} from "../../src/components/Settings/SyncSection/pairingQr";
import {
  centerSquare,
  createNativeQrDetector,
  detectWithTimeout,
  type QrDetector,
} from "../../src/components/Settings/SyncSection/qrScan";

// A ticket of the given length in the real alphabet (`corvux1:` + base64url).
function fakeTicket(len: number): string {
  const alphabet =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  let s = "corvux1:";
  let seed = 7;
  while (s.length < len) {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    s += alphabet[seed % alphabet.length];
  }
  return s;
}

/** Re-read the dark modules from the SVG path (`M{x} {y}h{run}v1h-{run}z`). */
function gridFromSvg(svg: string, size: number): boolean[][] {
  const grid = Array.from({ length: size }, () => Array<boolean>(size).fill(false));
  const d = /<path[^>]* d="([^"]*)"/.exec(svg)?.[1] ?? "";
  for (const m of d.matchAll(/M(\d+) (\d+)h(\d+)v1h-(\d+)z/g)) {
    const [x, y, run] = [Number(m[1]), Number(m[2]), Number(m[3])];
    for (let i = 0; i < run; i++) grid[y][x + i] = true;
  }
  return grid;
}

/** Rasterize a module grid to RGBA at `ppm` pixels per module. */
function rasterize(grid: boolean[][], ppm: number) {
  const size = grid.length;
  const w = size * ppm;
  const data = new Uint8ClampedArray(w * w * 4);
  for (let y = 0; y < w; y++) {
    for (let x = 0; x < w; x++) {
      const v = grid[Math.floor(y / ppm)][Math.floor(x / ppm)] ? 0 : 255;
      const i = (y * w + x) * 4;
      data[i] = data[i + 1] = data[i + 2] = v;
      data[i + 3] = 255;
    }
  }
  return { data, w };
}

describe("buildPairingQr", () => {
  it("draws exactly the QR matrix inside a 4-module quiet zone", () => {
    const qr = buildPairingQr(fakeTicket(287));
    expect(qr.size).toBe(qr.modules + 2 * QR_QUIET_ZONE);
    const grid = gridFromSvg(qr.svg, qr.size);
    for (let r = 0; r < qr.size; r++) {
      for (let c = 0; c < qr.size; c++) {
        const inside =
          r >= QR_QUIET_ZONE &&
          c >= QR_QUIET_ZONE &&
          r < QR_QUIET_ZONE + qr.modules &&
          c < QR_QUIET_ZONE + qr.modules;
        const want = inside
          ? qr.isDark(r - QR_QUIET_ZONE, c - QR_QUIET_ZONE)
          : false;
        expect(grid[r][c], `module ${r},${c}`).toBe(want);
      }
    }
  });

  it("renders crisp, self-contained black-on-white SVG", () => {
    const qr = buildPairingQr(fakeTicket(287));
    expect(qr.svg).toContain(`viewBox="0 0 ${qr.size} ${qr.size}"`);
    expect(qr.svg).toContain('shape-rendering="crispEdges"');
    expect(qr.svg).toContain('fill="#fff"');
    expect(qr.svg).toContain('fill="#000"');
  });

  // 287 ≈ a trimmed code (LAN IPv4 + one IPv6 + secret); 490 ≈ the untrimmed
  // worst case from the report (relay URL + 5 addresses + secret).
  it.each([287, 380, 490])(
    "a %i-char code decodes back exactly (same jsQR as the phone)",
    (len) => {
      const ticket = fakeTicket(len);
      const qr = buildPairingQr(ticket);
      const { data, w } = rasterize(gridFromSvg(qr.svg, qr.size), 3);
      const out = jsQR(data, w, w, { inversionAttempts: "dontInvert" });
      expect(out?.data).toBe(ticket);
    },
  );

  it("keeps a trimmed code at a QR version a phone reads easily", () => {
    // Version v has 17 + 4v modules. A ~290-char code at EC "L" fits v11
    // (61 modules); the untrimmed ~400–490 needed v13–v15.
    expect(buildPairingQr(fakeTicket(290)).modules).toBeLessThanOrEqual(61);
  });
});

describe("qrDisplaySize", () => {
  it.each([1, 1.25, 1.5, 2, 3])(
    "gives every module whole device pixels at devicePixelRatio %s",
    (dpr) => {
      const size = 69; // a v11 code (61) + quiet zone (8)
      const css = qrDisplaySize(size, 300, dpr);
      expect(css).toBeLessThanOrEqual(300);
      const devicePxPerModule = (css * dpr) / size;
      expect(Number.isInteger(Math.round(devicePxPerModule * 1e6) / 1e6)).toBe(
        true,
      );
      expect(devicePxPerModule).toBeGreaterThanOrEqual(1);
    },
  );

  it("uses as many whole pixels per module as fit", () => {
    expect(qrDisplaySize(69, 300, 1)).toBe(276); // 4 px × 69
    expect(qrDisplaySize(69, 300, 2)).toBe(276); // 8 device px × 69 / 2
  });

  it("never drops below one device pixel per module, and survives a bad dpr", () => {
    expect(qrDisplaySize(100, 50, 1)).toBe(100);
    expect(qrDisplaySize(69, 300, 0)).toBe(276);
    expect(qrDisplaySize(69, 300, Number.NaN)).toBe(276);
  });
});

describe("centerSquare", () => {
  it("crops the centered square of landscape, portrait and square frames", () => {
    expect(centerSquare(1920, 1080)).toEqual({ sx: 420, sy: 0, side: 1080 });
    expect(centerSquare(1080, 1920)).toEqual({ sx: 0, sy: 420, side: 1080 });
    expect(centerSquare(720, 720)).toEqual({ sx: 0, sy: 0, side: 720 });
    expect(centerSquare(0, 0).side).toBe(0);
  });
});

describe("createNativeQrDetector", () => {
  it("is null when the WebView has no BarcodeDetector", async () => {
    expect(await createNativeQrDetector({})).toBeNull();
  });

  it("is null when the platform reader can't do QR codes", async () => {
    class NoQr {
      static getSupportedFormats = async () => ["ean_13"];
      async detect() {
        return [];
      }
    }
    expect(await createNativeQrDetector({ BarcodeDetector: NoQr })).toBeNull();
  });

  it("is null (never throws) when the platform probe fails", async () => {
    class Broken {
      static getSupportedFormats = async (): Promise<string[]> => {
        throw new Error("Play services missing");
      };
      async detect() {
        return [];
      }
    }
    expect(await createNativeQrDetector({ BarcodeDetector: Broken })).toBeNull();
  });

  it("builds a QR-only detector when supported", async () => {
    const seen: string[][] = [];
    class Good {
      static getSupportedFormats = async () => ["qr_code", "ean_13"];
      constructor(opts: { formats: string[] }) {
        seen.push(opts.formats);
      }
      async detect() {
        return [{ rawValue: "corvux1:abc" }];
      }
    }
    const det = await createNativeQrDetector({ BarcodeDetector: Good });
    expect(det).not.toBeNull();
    expect(seen).toEqual([["qr_code"]]);
    expect(await det?.detect({} as CanvasImageSource)).toEqual([
      { rawValue: "corvux1:abc" },
    ]);
  });
});

describe("detectWithTimeout (platform reader can't stall the scan loop)", () => {
  const src = {} as CanvasImageSource;
  const det = (detect: QrDetector["detect"]): QrDetector => ({ detect });

  it("returns the decoded text", async () => {
    expect(
      await detectWithTimeout(det(async () => [{ rawValue: "corvux1:x" }]), src),
    ).toEqual({ ok: true, text: "corvux1:x" });
  });
  it("returns no text (still ok) when nothing is in view", async () => {
    expect(await detectWithTimeout(det(async () => []), src)).toEqual({
      ok: true,
      text: null,
    });
  });
  it("reports failure when the reader throws", async () => {
    expect(
      await detectWithTimeout(
        det(async () => {
          throw new Error("model unavailable");
        }),
        src,
      ),
    ).toEqual({ ok: false });
  });
  it("gives up on a reader that never answers", async () => {
    const hung = det(() => new Promise(() => {}));
    expect(await detectWithTimeout(hung, src, 20)).toEqual({ ok: false });
  });
});

describe("IrohPairingPanel — host QR", () => {
  let dispose: (() => void) | null = null;
  afterEach(() => {
    dispose?.();
    dispose = null;
    document.body.innerHTML = "";
    api.syncListenIroh.mockReset();
  });

  function mount() {
    const container = document.createElement("div");
    document.body.appendChild(container);
    dispose = render(() => <IrohPairingPanel />, container);
    return container;
  }
  function button(root: ParentNode, text: string): HTMLButtonElement {
    const b = Array.from(root.querySelectorAll("button")).find((el) =>
      el.textContent?.includes(text),
    );
    if (!b) throw new Error(`no button "${text}"`);
    return b as HTMLButtonElement;
  }

  it("tells users to show the code on the computer", () => {
    const root = mount();
    expect(
      root.querySelector('[data-testid="pairing-direction-tip"]')?.textContent,
    ).toMatch(/show the code on the computer/i);
  });

  it("draws the QR at the whole-pixel size and opens/closes the enlarged view", async () => {
    const ticket = fakeTicket(287);
    api.syncListenIroh.mockResolvedValue({
      status: "ok",
      data: { ticket, pin: "123456" },
    });
    const root = mount();
    button(root, "Show pairing code").click();

    const box = await vi.waitFor(() => {
      const el = root.querySelector<HTMLElement>('[data-testid="pairing-qr"]');
      if (!el) throw new Error("QR not shown yet");
      return el;
    });
    const qr = buildPairingQr(ticket);
    const want = qrDisplaySize(qr.size, 300, window.devicePixelRatio || 1);
    expect(box.style.width).toBe(`${want}px`);
    expect(box.innerHTML).toContain('shape-rendering="crispEdges"');

    // Enlarge → a full-window view in a portal (outside the panel).
    button(root, "Make QR bigger").click();
    const big = await vi.waitFor(() => {
      const el = document.querySelector('[data-testid="pairing-qr-enlarged"]');
      if (!el) throw new Error("enlarged view not open");
      return el;
    });
    expect(root.contains(big)).toBe(false);
    expect(big.textContent).toContain("123456");

    // Esc closes it and is stopped there (Settings must not see it).
    const settingsSawEsc = vi.fn();
    document.addEventListener("keydown", settingsSawEsc);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    document.removeEventListener("keydown", settingsSawEsc);
    await vi.waitFor(() =>
      expect(
        document.querySelector('[data-testid="pairing-qr-enlarged"]'),
      ).toBeNull(),
    );
    expect(settingsSawEsc).not.toHaveBeenCalled();
  });
});
