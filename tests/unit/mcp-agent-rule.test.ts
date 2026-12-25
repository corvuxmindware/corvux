/**
 * The rules-file line offered under Settings → Connect AI tools. Coding
 * agents (Claude Code, Cursor, Codex) sometimes edited roost files with their
 * own file tools instead of the corvux tools; this line tells them not to.
 */
import { describe, expect, it } from "vitest";
import { agentRuleLine, claudeCodeDenyRules } from "../../src/lib/mcp-agent-rule";

describe("agentRuleLine", () => {
  it("names the exact roost folder, so the agent knows which files it covers", () => {
    const windows = String.raw`C:\Users\me\Notes`;
    expect(agentRuleLine(windows)).toContain(windows);
    expect(agentRuleLine("/home/me/My Notes")).toContain("/home/me/My Notes");
  });

  it("sends the agent to the corvux tools and forbids direct file access", () => {
    const line = agentRuleLine("/r");
    expect(line).toContain("corvux MCP tools");
    expect(line).toMatch(/Never read or edit those files/);
  });

  it("is a single line, so it pastes cleanly into any rules file", () => {
    expect(agentRuleLine("/r")).not.toContain("\n");
  });

  it("drops Windows' long-path prefix, so the agent sees the folder it knows", () => {
    const line = agentRuleLine(String.raw`\\?\C:\Users\me\Notes`);
    expect(line).toContain(String.raw`in C:\Users\me\Notes.`);
    expect(line).not.toContain("?");
  });
});

describe("claudeCodeDenyRules", () => {
  const rules = (path: string) => {
    const text = claudeCodeDenyRules(path);
    return text === null ? null : (JSON.parse(text) as { permissions: { deny: string[] } });
  };

  it("writes a Windows roost in the POSIX form Claude Code matches", () => {
    expect(rules(String.raw`C:\Users\me\My Notes`)).toEqual({
      permissions: {
        deny: ["Read(//c/Users/me/My Notes/**)", "Edit(//c/Users/me/My Notes/**)"],
      },
    });
    // Forward slashes, a trailing slash and the long-path prefix land the same.
    expect(rules("D:/Notes/")?.permissions.deny[0]).toBe("Read(//d/Notes/**)");
    expect(rules(String.raw`\\?\D:\Notes`)?.permissions.deny[0]).toBe("Read(//d/Notes/**)");
  });

  it("starts a macOS or Linux roost with // so it is absolute, not settings-relative", () => {
    expect(rules("/Users/me/Notes")?.permissions.deny).toEqual([
      "Read(//Users/me/Notes/**)",
      "Edit(//Users/me/Notes/**)",
    ]);
  });

  it("blocks both reading and editing, the two rules the docs say cover every file tool", () => {
    const deny = rules("/r/notes")?.permissions.deny ?? [];
    expect(deny.map((rule) => rule.split("(")[0])).toEqual(["Read", "Edit"]);
  });

  it("offers nothing it can't write safely", () => {
    for (const path of [
      "relative/notes", // not absolute
      String.raw`\\server\share\notes`, // network share
      "//server/share", // network share, POSIX form
      "C:\\", // a whole drive
      "/", // the whole disk
      "/notes/[draft]", // pattern characters would change the match
      "/notes/*",
      String.raw`C:\Notes\*draft`, // pattern characters in a Windows path too
      String.raw`D:\Notes\{a,b}`,
      String.raw`\\?\UNC\server\share\notes`, // network share, long-path form
      String.raw`C:\Users\me\Notes (work)`, // a ")" could end Read(...) early
      "/notes/(old)",
      String.raw`/notes/a\b`,
      " /notes", // edge spaces
      "content://com.android.externalstorage.documents/tree/x", // phone folder
    ]) {
      expect(claudeCodeDenyRules(path), path).toBeNull();
    }
  });
});
