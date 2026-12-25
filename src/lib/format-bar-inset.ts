// The room (px) the mobile markdown format bar takes at the bottom of the
// editor, or 0 when there is no bar (read mode, desktop, graph tab). It keeps
// its room while it is only hidden for scrolling, because it comes right back.
//
// Why this exists: `MobileFormatBar` is `position: fixed`, so it paints over
// the editor without taking layout space. Two consumers have to compensate or
// the bar eats the bottom of the note, and they count from different places —
//   - `formatBarInset`: `.cm-content`'s mobile `padding-bottom` (global.css),
//     so the last lines can still be scrolled clear of the bar. That padding
//     already has the space for MobileBottomBar in it.
//   - `formatBarReach`: CodeMirror's `scrollMargins` (Editor.tsx), so the caret
//     is never parked behind the bar while typing. Counted from the note's
//     bottom edge to the top of the bar, with everything below it.
// The two differ only while the bar is parked above MobileBottomBar. That is
// also where it stays when the page cannot see the keyboard: the small
// floating one Android shows sideways, or a Bluetooth keyboard.
// Same shape and contract as `keyboard-inset.ts`: a signal for TS consumers,
// mirrored to a CSS var for style-only ones.
//
// Measured rather than hardcoded: the bar is one row of `h-11` buttons inside
// `py-1` today (~52px), but nothing pins that, and a stale constant here
// silently re-creates the clipped-last-line bug.
import { createSignal } from "solid-js";

const [formatBarInset, setFormatBarInsetSignal] = createSignal(0);
const [formatBarReach, setFormatBarReach] = createSignal(0);

export { formatBarInset, formatBarReach };

/// Publish the room the bar takes. Called by `MobileFormatBar` after layout,
/// and with 0 whenever it goes away.
export function setFormatBarInset(px: number, reach = px): void {
  const next = Math.max(0, Math.round(px));
  setFormatBarReach(Math.max(0, Math.round(reach)));
  if (next === formatBarInset()) return;
  setFormatBarInsetSignal(next);
  if (typeof document !== "undefined") {
    document.documentElement.style.setProperty(
      "--corvux-format-bar-inset",
      `${next}px`,
    );
  }
}
