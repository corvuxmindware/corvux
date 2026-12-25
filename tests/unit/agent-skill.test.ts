import { describe, expect, it } from "vitest";
import type { AgentSkillState, AgentSkillTarget } from "../../src/lib/bindings";
import {
  replaceConfirmText,
  skillActionLabel,
  skillActions,
  skillDoneText,
  skillRowActions,
  skillRowStatus,
  skillStateText,
} from "../../src/lib/agent-skill";

const row = (id: string, state: AgentSkillState): AgentSkillTarget => ({
  id,
  label: id === "agents" ? "Codex and Cursor" : "Claude Code",
  path: `/home/u/.${id === "agents" ? "agents" : "claude"}/skills/corvux/SKILL.md`,
  appFound: true,
  state,
  problem: null,
});

describe("Corvux skill rows", () => {
  it("offer the right buttons for each state", () => {
    expect(skillActions("missing")).toEqual(["install"]);
    expect(skillActions("current")).toEqual(["remove"]);
    expect(skillActions("outdated")).toEqual(["update", "remove"]);
    // A copy changed outside Corvux can be replaced (with a backup) but never
    // removed by Corvux.
    expect(skillActions("edited")).toEqual(["replace"]);
  });

  it("say what each state means in plain words", () => {
    expect(skillStateText("missing")).toBe("Not installed");
    expect(skillStateText("current")).toBe("Installed");
    expect(skillStateText("outdated")).toBe("Update available");
    expect(skillStateText("edited")).toBe("Changed outside Corvux");
    expect(skillActionLabel("replace")).toBe("Replace…");
  });

  it("show a row that couldn't be checked, with no buttons", () => {
    const bad = { ...row("claude-code", "edited"), problem: "Couldn't check /x: denied" };
    expect(skillRowStatus(bad)).toBe("Couldn't check: Couldn't check /x: denied");
    expect(skillRowActions(bad)).toEqual([]);
    expect(skillRowActions(row("agents", "outdated"))).toEqual(["update", "remove"]);
  });

  it("say when the tool isn't on this computer, only while not installed", () => {
    const absent = { ...row("agents", "missing"), appFound: false };
    expect(skillRowStatus(absent)).toBe("Not installed · not found on this computer");
    expect(skillRowStatus({ ...absent, state: "current" })).toBe("Installed");
    expect(skillRowStatus(row("agents", "missing"))).toBe("Not installed");
  });

  it("warn before replacing and name the backup", () => {
    const text = replaceConfirmText(row("claude-code", "edited"));
    expect(text).toContain("/home/u/.claude/skills/corvux/SKILL.md");
    expect(text).toContain("changed outside Corvux");
    expect(text).toContain("SKILL.md.<time>.bak");
  });

  it("tell the user how to start using it", () => {
    expect(skillDoneText("install", row("claude-code", "current"))).toBe(
      "Corvux skill installed for Claude Code. Start a new chat to use it.",
    );
    expect(skillDoneText("update", row("agents", "current"))).toMatch(
      /^Corvux skill updated for Codex and Cursor\. .*restart Cursor/,
    );
    expect(skillDoneText("remove", row("agents", "missing"))).toBe(
      "Corvux skill removed for Codex and Cursor.",
    );
  });
});
