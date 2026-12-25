import { createResource, createSignal, For, Show } from "solid-js";
import { commands, unwrap } from "../../lib/invoke";
import { confirmDialog } from "../../lib/confirm";
import { toastStore } from "../Toast/Toast";
import type { AgentSkillTarget } from "../../lib/bindings";
import {
  type AgentSkillAction,
  replaceConfirmText,
  skillActionLabel,
  skillDoneText,
  skillRowActions,
  skillRowStatus,
} from "../../lib/agent-skill";

/**
 * "Corvux skill" rows under Settings → Connect AI tools: install, update or
 * remove the bundled skill that tells Claude Code, Codex and Cursor to use the
 * corvux tools instead of opening note files themselves. The Rust side
 * (`agent_skill_*` commands) owns the paths and the "changed outside Corvux"
 * check; this only shows the state and asks before a replace.
 */
export default function AgentSkillInstall() {
  const [loadError, setLoadError] = createSignal("");
  const [busyId, setBusyId] = createSignal<string | null>(null);
  const [rows, { mutate, refetch }] = createResource(async () => {
    try {
      setLoadError("");
      return await unwrap(commands.agentSkillStatus());
    } catch (e) {
      setLoadError(String(e));
      return [] as AgentSkillTarget[];
    }
  });

  async function run(target: AgentSkillTarget, action: AgentSkillAction) {
    if (action === "replace" && !(await confirmDialog(replaceConfirmText(target)))) {
      return;
    }
    setBusyId(target.id);
    try {
      const row =
        action === "remove"
          ? await unwrap(commands.agentSkillRemove(target.id))
          : await unwrap(commands.agentSkillInstall(target.id, action === "replace"));
      mutate((prev) => prev?.map((r) => (r.id === row.id ? row : r)));
      toastStore.show(skillDoneText(action, target), "success", 6000);
    } catch (e) {
      const why = e instanceof Error ? e.message : String(e);
      toastStore.show(`${skillActionLabel(action).replace("…", "")} failed: ${why}`, "error");
      void refetch();
    } finally {
      setBusyId(null);
    }
  }

  return (
    <div class="border-t border-border pt-3 space-y-2">
      <div class="text-text-primary text-sm">Corvux skill</div>
      <p class="text-text-muted text-[11px] leading-relaxed">
        A short guide that teaches Claude Code, Codex and Cursor to use the
        Corvux tools instead of opening your note files directly, in every
        project. It gives no access by itself: connect the tool with the config
        below too.
      </p>

      <Show when={loadError()}>
        <p class="text-text-muted text-xs">Couldn't check: {loadError()}</p>
      </Show>

      <For each={rows() ?? []}>
        {(row) => (
          <div class="flex items-center justify-between gap-3">
            <div class="min-w-0">
              <div class="text-text-primary text-sm">{row.label}</div>
              <div class="text-text-muted text-xs" aria-live="polite">
                {skillRowStatus(row)}
              </div>
              <div class="text-text-muted text-[11px] truncate" title={row.path}>
                {row.path}
              </div>
            </div>
            <div class="flex gap-2 shrink-0">
              <For each={skillRowActions(row)}>
                {(action, i) => (
                  <button
                    onClick={() => void run(row, action)}
                    disabled={busyId() !== null}
                    aria-label={`${skillActionLabel(action).replace("…", "")} Corvux skill for ${row.label}`}
                    class={
                      i() === 0 && action !== "remove"
                        ? "px-3 py-1.5 rounded-md bg-accent text-white text-xs font-medium hover:bg-accent-hover disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                        : "px-3 py-1.5 rounded-md bg-bg-secondary border border-border text-text-primary text-xs font-medium hover:bg-bg-hover disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                    }
                  >
                    {skillActionLabel(action)}
                  </button>
                )}
              </For>
            </div>
          </div>
        )}
      </For>

      <p class="text-text-muted text-[11px] leading-relaxed">
        Cursor also reads the Claude Code folder, so with both installed it may
        list the skill twice. That's fine.
      </p>
    </div>
  );
}
