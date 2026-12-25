import type { PluginListener } from "@tauri-apps/api/core";
import { onBackButtonPress } from "@tauri-apps/api/app";
import { createEffect, createMemo, onCleanup } from "solid-js";
import { log } from "../lib/log";
import { isAndroid } from "../lib/platform";

// Everything Back can close right now, oldest first.
const openLayers: { close: () => void }[] = [];

let listener: PluginListener | null = null;
let updating = false;

/// Listen for Back only while something is open. With no listener Android does
/// its normal thing (leaves the app), which is what we want on the bare note
/// screen — and unlike calling `exit()`, that keeps sync running.
async function updateListener(): Promise<void> {
  if (updating) return;
  updating = true;
  try {
    // Let "close the menu, open Settings" finish before looking at the result.
    await Promise.resolve();
    while ((openLayers.length > 0) !== (listener !== null)) {
      if (listener) {
        await listener.unregister();
        listener = null;
      } else {
        listener = await onBackButtonPress(() => {
          const top = openLayers.at(-1);
          if (top) top.close();
          else void updateListener(); // could not be removed earlier: try again
        });
      }
    }
  } catch (e) {
    // Retried the next time something opens or closes, or Back is pressed.
    log.warn("android-back", "could not update the Back button listener", e);
  } finally {
    updating = false;
  }
}

/// Make Android's Back button close an overlay (drawer, sheet, dialog, a page
/// inside Settings) instead of leaving the app. Open overlays close newest
/// first. No-op off Android: other platforms use Esc and taps outside.
///
/// Every overlay must use this, and nothing may use the browser history for
/// it. `history.back()` finishes late, so closing one overlay used to close the
/// next one that had just opened; and Android skips history entries that were
/// added without a tap, so a second Back left the app (field bugs, 2026-12-22).
/// `tests/unit/android-back.test.tsx` guards both rules.
export function createAndroidBackClose(
  isOpen: () => boolean,
  close: () => void,
): void {
  if (!isAndroid()) return;

  // Memo: switching the drawer from Files to Search must not count as reopening.
  const opened = createMemo(isOpen);
  createEffect(() => {
    if (!opened()) return;
    const entry = { close };
    openLayers.push(entry);
    void updateListener();
    onCleanup(() => {
      openLayers.splice(openLayers.indexOf(entry), 1);
      void updateListener();
    });
  });
}
