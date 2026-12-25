/**
 * Tests for `src/lib/startup-roost-error.ts` — the message shown when the
 * last roost fails to re-open at app start (SAF device matrix row A1).
 *
 * Contract: always says which roost failed and why (paths scrubbed), and
 * tells the user what happens next — either how to retry, or that the dead
 * entry was dropped from the list without touching any files.
 */

import { describe, expect, it } from "vitest";
import {
  isDeadRoostPathError,
  isRoostVolumeOfflineError,
  startupRoostErrorMessage,
} from "../../src/lib/startup-roost-error";

const A1_ERROR =
  "SAF roost is no longer accessible: Directory listing incomplete: provider could not list '/'";

describe("startupRoostErrorMessage", () => {
  it("names the roost, gives the reason and the retry path for a recoverable failure", () => {
    const msg = startupRoostErrorMessage("FaultLab", A1_ERROR, false);
    expect(msg).toBe(
      `Could not open "FaultLab": ${A1_ERROR}. To try again, open the sidebar, tap Switch Roost and pick it.`,
    );
  });

  it("says the entry was removed and no files were deleted for a dead path", () => {
    const msg = startupRoostErrorMessage("Notes", new Error("Path does not exist: /x"), true);
    expect(msg).toContain('Could not open "Notes": Path does not exist');
    expect(msg).toContain("removed from your roost list. No files were deleted.");
    expect(msg).not.toContain("try again");
  });

  it("scrubs provider and storage paths from the visible line", () => {
    const msg = startupRoostErrorMessage(
      "Lab",
      "cannot list content://com.example.provider/tree/root or /storage/emulated/0/Notes",
      false,
    );
    expect(msg).not.toContain("content://");
    expect(msg).not.toContain("/storage/");
    expect(msg).toContain("<path>");
  });

  it("falls back to a generic label when the name is missing or blank", () => {
    expect(startupRoostErrorMessage(null, "locked", false)).toMatch(/^Could not open your last roost: locked\./);
    expect(startupRoostErrorMessage("   ", "locked", false)).toMatch(/^Could not open your last roost/);
  });

  it("does not double the final full stop and copes with an empty reason", () => {
    expect(startupRoostErrorMessage("A", "Roost is locked.", false)).toMatch(/^Could not open "A": Roost is locked\. To try/);
    expect(startupRoostErrorMessage("A", "", false)).toMatch(/^Could not open "A"\. To try/);
  });
});

// Handoff 14 Dec 2026, part 2: an unplugged drive is "unknown", not "gone".
// Dropping the roost from the list on a missing path is only right when the
// folder is really dead; for a drive that is simply not connected it makes the
// user re-add a roost that was fine.
const OFFLINE =
  "The roost's drive or share is not connected. Reconnect it, then open the roost again.";

describe("a roost on an unplugged drive", () => {
  it("is recognised from the backend sentence, with or without a wrapper", () => {
    expect(isRoostVolumeOfflineError(OFFLINE)).toBe(true);
    expect(isRoostVolumeOfflineError(new Error(`Error: ${OFFLINE}`))).toBe(true);
    expect(isRoostVolumeOfflineError("Path does not exist: /x")).toBe(false);
  });

  it("is never a dead path, so the roost stays in the list", () => {
    expect(isDeadRoostPathError(OFFLINE)).toBe(false);
  });

  it("still treats genuinely dead paths as dead", () => {
    for (const msg of [
      "Roost path does not exist: /x",
      "Roost path is a symlink: /x",
      "Roost path exists but is not a directory: /x",
      "No such file or directory",
      "failed to resolve bookmark: stale",
    ]) {
      expect(isDeadRoostPathError(msg), msg).toBe(true);
    }
  });

  it("leaves recoverable failures alone", () => {
    expect(isDeadRoostPathError("Roost is already open in another Corvux instance")).toBe(false);
    expect(isDeadRoostPathError("stat failed for /x: Operation not permitted")).toBe(false);
  });

  it("tells the user to reconnect and that nothing was removed or changed", () => {
    const msg = startupRoostErrorMessage("Archive", OFFLINE, false);
    expect(msg).toContain('Could not open "Archive"');
    expect(msg).toMatch(/Reconnect it/);
    expect(msg).toContain("stays in your list");
    expect(msg).toContain("nothing was changed");
    expect(msg).not.toContain("removed from your roost list");
  });
});
