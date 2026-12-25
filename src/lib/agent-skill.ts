/**
 * Screen text and buttons for the "Corvux skill" rows under
 * Settings → Connect AI tools (see `AgentSkillInstall.tsx`).
 *
 * The Rust side (`commands/agent_skill.rs`) decides each target's state; this
 * file only maps a state to what the user sees and can press, so the mapping
 * is testable without the component.
 */
import type { AgentSkillState, AgentSkillTarget } from "./bindings";

export type AgentSkillAction = "install" | "update" | "replace" | "remove";

const STATE_TEXT: Record<AgentSkillState, string> = {
  missing: "Not installed",
  current: "Installed",
  outdated: "Update available",
  edited: "Changed outside Corvux",
};

/** Short status shown under the tool's name. */
export function skillStateText(state: AgentSkillState): string {
  return STATE_TEXT[state];
}

/** The status line for one row: the problem if it couldn't be checked. */
export function skillRowStatus(row: AgentSkillTarget): string {
  if (row.problem) return `Couldn't check: ${row.problem}`;
  const text = skillStateText(row.state);
  return !row.appFound && row.state === "missing" ? `${text} · not found on this computer` : text;
}

/** The buttons for one row. None when it couldn't be checked. */
export function skillRowActions(row: AgentSkillTarget): AgentSkillAction[] {
  return row.problem ? [] : skillActions(row.state);
}

/**
 * The buttons a row offers, main action first. A copy changed outside Corvux
 * can be replaced (after a confirm, with a backup) but never removed: Corvux
 * only deletes a file it wrote.
 */
export function skillActions(state: AgentSkillState): AgentSkillAction[] {
  switch (state) {
    case "missing":
      return ["install"];
    case "current":
      return ["remove"];
    case "outdated":
      return ["update", "remove"];
    case "edited":
      return ["replace"];
  }
}

const ACTION_LABEL: Record<AgentSkillAction, string> = {
  install: "Install",
  update: "Update",
  replace: "Replace…",
  remove: "Remove",
};

export function skillActionLabel(action: AgentSkillAction): string {
  return ACTION_LABEL[action];
}

/** The confirm shown before replacing a copy changed outside Corvux. */
export function replaceConfirmText(target: AgentSkillTarget): string {
  return (
    `The Corvux skill for ${target.label} was changed outside Corvux:\n\n` +
    `${target.path}\n\n` +
    `Replace it with the version that comes with this Corvux? ` +
    `Corvux keeps a copy of the old file next to it, named SKILL.md.<time>.bak.`
  );
}

/** The toast after an action works. */
export function skillDoneText(action: AgentSkillAction, target: AgentSkillTarget): string {
  if (action === "remove") return `Corvux skill removed for ${target.label}.`;
  const verb = action === "update" ? "updated" : "installed";
  const after =
    target.id === "agents"
      ? "Start a new chat to use it. If Cursor doesn't list it, restart Cursor."
      : "Start a new chat to use it.";
  return `Corvux skill ${verb} for ${target.label}. ${after}`;
}
