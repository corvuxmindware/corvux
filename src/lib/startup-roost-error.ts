/**
 * What the user reads when the roost they had open last fails to re-open at
 * app start.
 *
 * Why this exists (SAF device matrix row A1, re-tested 24 Nov 2026): the
 * startup re-open runs `openRoost(..., { silent: true })` so that it can
 * decide for itself whether the stored path is dead. Its catch then only
 * cleared dead paths and said nothing, so a roost that failed to open (a
 * provider that could not list its root, a revoked folder, a lock) left the
 * user on an ordinary-looking empty welcome screen with no error.
 */

import { errMsg } from "./error";
import { scrubPaths } from "./action-error";

export function startupRoostErrorMessage(
  name: string | null | undefined,
  e: unknown,
  removedFromList: boolean,
): string {
  const label = name && name.trim() ? `"${name.trim()}"` : "your last roost";
  if (isRoostVolumeOfflineError(e)) {
    // Unknown, not gone: say what to do and that nothing was touched.
    return `Could not open ${label}: its drive or share is not connected. Reconnect it, then open the roost again from Switch Roost. It stays in your list and nothing was changed.`;
  }
  const reason = scrubPaths(errMsg(e)).trim();
  const head = reason
    ? `Could not open ${label}: ${reason.replace(/[.\s]+$/, "")}.`
    : `Could not open ${label}.`;
  return removedFromList
    ? `${head} It was removed from your roost list. No files were deleted.`
    : `${head} To try again, open the sidebar, tap Switch Roost and pick it.`;
}

/**
 * The roost's drive or share is not connected (backend sentence
 * `ROOST_VOLUME_OFFLINE`, commands/roost.rs). The folder and its identity are
 * intact on the drive, so this is "unknown", never "gone".
 */
export function isRoostVolumeOfflineError(err: unknown): boolean {
  return /drive or share is not connected/i.test(errMsg(err));
}

/**
 * Is this open-roost failure "the stored path is genuinely dead" (folder
 * deleted or replaced, rotated iOS container, unresumable bookmark) rather
 * than recoverable (a lock, a drive that is unplugged)? Only a dead path may
 * drop the roost from the list; anything else keeps it so reconnecting the
 * drive and reopening finds the same roost, identity and history.
 *
 * There is no stable error code for the dead cases yet, so this matches the
 * Rust sentences; a new dead-path message has to be added here.
 */
export function isDeadRoostPathError(err: unknown): boolean {
  if (isRoostVolumeOfflineError(err)) return false;
  const msg = errMsg(err);
  return (
    /does not exist/i.test(msg) ||
    /not a directory/i.test(msg) ||
    /is a symlink/i.test(msg) ||
    /no such file/i.test(msg) ||
    /bookmark/i.test(msg)
  );
}
