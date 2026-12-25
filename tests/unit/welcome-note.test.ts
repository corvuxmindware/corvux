/**
 * Guards for the starter note (src/lib/welcome-note.ts).
 *
 * Before 2026-12-19 there were two different welcome texts, and both had
 * drifted from the app: one told people to put a Gemini key "in the chat
 * panel", one promised "semantic" search after embeddings were removed, and
 * neither said how to make a task or a reminder. These tests keep the one
 * shared text honest: every shortcut and settings page it names must exist,
 * its examples must not turn into real tasks, tags or links in the user's
 * roost, and it must keep teaching the core loop.
 */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { mobileOverflowPanels, mobilePrimaryPanels } from "../../src/app/mobile-panels";
import { WELCOME_NOTE, WELCOME_NOTE_TITLE } from "../../src/lib/welcome-note";

const srcDir = join(__dirname, "..", "..", "src");
const read = (rel: string) => readFileSync(join(srcDir, rel), "utf8");

/** The note with fenced blocks and inline code removed: what the indexer
 *  actually parses for tasks, tags and links. */
function parsedText(md: string): string {
  const out: string[] = [];
  let inFence = false;
  for (const line of md.split("\n")) {
    if (/^\s*(```|~~~)/.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (!inFence) out.push(line.replace(/`[^`]*`/g, ""));
  }
  return out.join("\n");
}

describe("welcome note", () => {
  it("names only shortcuts the app really binds", () => {
    const bindings = read("lib/keyboard-shortcuts.ts");
    const named = [...new Set(WELCOME_NOTE.match(/Ctrl\+(?:Shift\+)?[A-Z/]/g) ?? [])];
    expect(named.length).toBeGreaterThan(5);
    for (const shortcut of named) {
      expect(bindings, `${shortcut} is not bound in keyboard-shortcuts.ts`).toContain(
        `// ${shortcut} `,
      );
    }
  });

  it("names only settings pages that exist", () => {
    const panel = read("components/Settings/SettingsPanel.tsx");
    const pages = [...WELCOME_NOTE.matchAll(/Settings → ([A-Za-z ]+?)\*\*/g)].map((m) => m[1]);
    expect(pages).toEqual(expect.arrayContaining(["AI Models", "Connect AI tools", "Privacy"]));
    for (const page of pages) {
      expect(panel, `no settings page labelled "${page}"`).toContain(`label: "${page}"`);
    }
  });

  // Phones have no keyboard shortcuts, and the welcome note is also seeded
  // on Android and iOS (and synced there). Every phone control it names must
  // be a real one, with the label the phone UI shows.
  it("tells phone users what to tap, using the real phone labels", () => {
    expect(WELCOME_NOTE).toContain("**On a phone or tablet:**");
    const primary = mobilePrimaryPanels.map((p) => p.label);
    const overflow = mobileOverflowPanels.map((p) => p.label);
    expect(WELCOME_NOTE).toContain("**Files**");
    expect(primary).toContain("Files");
    expect(WELCOME_NOTE).toContain("**Search**");
    expect(primary).toContain("Search");
    expect(WELCOME_NOTE).toContain("**More → Tasks**");
    expect(overflow).toContain("Tasks");
    expect(read("app/LeftPane.tsx")).toContain("<span>More</span>");
    expect(WELCOME_NOTE).toContain("**Add task**");
    expect(read("components/Tasks/TasksPanel.tsx")).toMatch(/^\s*Add task\s*$/m);
    // "+" and the Corvux button sit side by side in the bottom bar.
    const bottomBar = read("components/MobileBottomBar/MobileBottomBar.tsx");
    expect(WELCOME_NOTE).toContain("tap **+** at the bottom");
    expect(bottomBar).toContain('aria-label="New note"');
    expect(WELCOME_NOTE).toContain("tap the Corvux button next to **+**");
    expect(bottomBar).toContain('label="Corvux Agent"');
    // The Files panel carries the daily-note button and the Settings gear.
    const sidebar = read("components/Sidebar/Sidebar.tsx");
    expect(sidebar).toContain(`aria-label="Open today's daily note"`);
    expect(sidebar).toContain('title="Settings"');
  });

  it("marks every keyboard shortcut as a computer one", () => {
    // Each paragraph or list item that names a shortcut must also say
    // "computer", so a phone reader knows to skip it.
    for (const block of WELCOME_NOTE.split(/\n(?=\s*- |\n)/)) {
      if (/Ctrl\+/.test(block)) expect(block, block).toMatch(/computer/);
    }
  });

  it("teaches tasks, reminders, the agent and connecting an AI app", () => {
    expect(WELCOME_NOTE).toContain("📅");
    expect(WELCOME_NOTE).toContain("⏰");
    expect(WELCOME_NOTE).toMatch(/reminder/i);
    expect(WELCOME_NOTE).toContain("Ctrl+T");
    expect(WELCOME_NOTE).toContain("Ctrl+L");
    expect(WELCOME_NOTE).toContain("Settings → Connect AI tools");
  });

  it("creates no real tasks, tags or links in the user's roost", () => {
    const parsed = parsedText(WELCOME_NOTE);
    expect(parsed).not.toContain("📅");
    expect(parsed).not.toContain("⏰");
    expect(parsed).not.toMatch(/^\s*[-*] \[[ xX]\]/m);
    expect(parsed).not.toContain("[[");
    expect(parsed).not.toMatch(/(^|\s)#[\p{L}\p{N}_-]/u);
  });

  // The indexer makes a dateless checkbox in a daily note a task with NO due
  // date (checkboxes.rs: dated_note_checkbox_is_a_task_with_no_due_date). It
  // lands in the Tasks panel's "No date" group, never under Today. The first
  // draft of this note said it was "due today", which sent people looking
  // under Today for a task that never shows there.
  it("does not promise a due date to a dateless daily-note checkbox", () => {
    expect(WELCOME_NOTE).not.toMatch(/due today/i);
    expect(WELCOME_NOTE).toContain("**No date**");
    expect(read("components/Tasks/TasksPanel.tsx")).toContain('label="No date"');
  });

  it("keeps no stale claims", () => {
    expect(WELCOME_NOTE).not.toMatch(/semantic/i);
    expect(WELCOME_NOTE).not.toMatch(/gemini/i);
    expect(WELCOME_NOTE).not.toMatch(/chat panel/i);
    expect(WELCOME_NOTE).not.toMatch(/\bvault\b/i);
  });

  it("starts with its own title, which is also the file name", () => {
    expect(WELCOME_NOTE.startsWith(`# ${WELCOME_NOTE_TITLE}\n`)).toBe(true);
  });

  it("is the only welcome text in the app", () => {
    // Both writers must use the shared constant, not a copy of their own.
    for (const rel of ["components/Onboarding/Onboarding.tsx", "stores/roost.ts"]) {
      const source = read(rel);
      expect(source, rel).toContain("WELCOME_NOTE");
      expect(source, `${rel} carries its own welcome text`).not.toMatch(/`# Welcome to Corvux/);
    }
  });
});
