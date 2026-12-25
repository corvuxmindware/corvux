/**
 * One line for an AI app's own rules file (CLAUDE.md, AGENTS.md, a Cursor
 * rule), shown under Settings → Connect AI tools.
 *
 * Coding agents such as Claude Code, Cursor and Codex have their own file
 * tools, and sometimes read or write roost files with them instead of the
 * corvux tools. That skips Corvux's note formats and conflict checks, and gets
 * around the access level the user chose. The helper's connect-time briefing
 * already says this; a line in the project's rules file is the belt to that
 * brace, because agents always load their rules file.
 */
export function agentRuleLine(roostPath: string): string {
  const path = withoutLongPathPrefix(roostPath);
  return (
    `My Corvux notes are in ${path}. For anything in that folder, use the ` +
    `corvux MCP tools. Never read or edit those files with file or shell tools.`
  );
}

/**
 * Claude Code's own way to make the roost off-limits to its file tools: deny
 * rules for `~/.claude/settings.json`, shown as an optional extra under
 * Settings → Connect AI tools.
 *
 * Per the Claude Code permissions docs: a `Read` deny rule also stops Grep,
 * Glob, Edit and Write on that path, and an `Edit` rule covers every built-in
 * editing tool. Rules use gitignore patterns; `//` starts an absolute path,
 * and Windows paths are matched in POSIX form, so `C:\Users\me` is written
 * `//c/Users/me`. The rules don't touch MCP tools, so the corvux tools keep
 * working. Shell commands can still get around them, which is why the
 * rules-file line above stays the main advice.
 *
 * Returns null when the path can't be written as a safe rule: not absolute,
 * a network share, a whole drive or disk, edge spaces, or a pattern
 * character (`* ? [ ] { } !` or a backslash in a POSIX path) that would
 * change what the rule matches, or a bracket `( )` that could end the
 * `Read(...)` rule early. The screen then just doesn't offer it.
 */
export function claudeCodeDenyRules(roostPath: string): string | null {
  const pattern = roostPattern(roostPath);
  if (!pattern) return null;
  return JSON.stringify(
    { permissions: { deny: [`Read(${pattern})`, `Edit(${pattern})`] } },
    null,
    2,
  );
}

function roostPattern(roostPath: string): string | null {
  // Leading or trailing spaces would be lost in a pattern: don't guess.
  if (roostPath !== roostPath.trim()) return null;
  const path = withoutLongPathPrefix(roostPath);
  let posix: string;
  const drive = /^([A-Za-z]):[\\/](.*)$/.exec(path);
  if (drive) {
    const rest = drive[2].replace(/\\/g, "/").replace(/\/+$/, "");
    if (!rest) return null; // the whole drive
    posix = `/${drive[1].toLowerCase()}/${rest}`;
  } else if (path.startsWith("/") && !path.startsWith("//")) {
    posix = path.replace(/\/+$/, "");
    if (!posix) return null; // the whole disk
  } else {
    return null;
  }
  if (/[*?[\]{}!()\\]/.test(posix)) return null;
  return `/${posix}/**`;
}

/** `\\?\C:\...` is Windows' long-path form of `C:\...`. */
function withoutLongPathPrefix(path: string): string {
  return path.replace(/^\\\\\?\\(?=[A-Za-z]:)/, "");
}
