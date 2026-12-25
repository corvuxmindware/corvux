import { createEffect, createSignal, on, onCleanup, Show, type ParentProps } from "solid-js";
import type { RoostIdentityAction, RoostIdentityStatus } from "../../../lib/bindings";
import { commands, unwrap } from "../../../lib/invoke";

/** Show the normal enable controls only after the backend verifies ownership. */
export default function RoostIdentityGate(props: ParentProps<{ path: string | null }>) {
  const [status, setStatus] = createSignal<RoostIdentityStatus>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  let request = 0;

  async function check(action: RoostIdentityAction) {
    const ticket = ++request;
    const path = props.path;
    setError("");
    if (!path) {
      setBusy(false);
      setError("Open a roost first.");
      return;
    }
    setBusy(true);
    try {
      const next = await unwrap(commands.syncRoostIdentity(path, action));
      if (ticket === request) setStatus(next);
    } catch (e) {
      if (ticket === request) {
        setStatus(undefined);
        setError(String(e));
      }
    } finally {
      if (ticket === request) setBusy(false);
    }
  }

  createEffect(on(() => props.path, () => {
    setStatus(undefined);
    void check("inspect");
  }));
  onCleanup(() => { request++; });

  return (
    <Show when={status() === "ready"} fallback={
      <div class="rounded border border-border bg-bg-secondary p-3 space-y-2 text-xs" aria-live="polite">
        <Show when={status() === "reopen"}>
          <strong>Identity updated</strong>
          <p>Save your work and reopen this roost or restart Corvux before syncing.</p>
        </Show>
        <Show when={status() === "copy" || status() === "unconfirmed"}>
          <strong>Sync paused for this folder</strong>
          <p>
            {status() === "copy"
              ? "Another folder uses this identity. You can keep working locally or give this copy a separate identity and pair its devices again."
              : "The previous location could not be verified. If a drive is disconnected, reconnect it and check again. Restore only if this folder replaces the original."}
          </p>
          <div class="flex flex-wrap gap-2">
            <Show when={status() === "unconfirmed"}>
              <button type="button" class="rounded border border-border px-3 py-2 hover:bg-bg-tertiary"
                disabled={busy()} onClick={() => void check("restore")}>Restore original</button>
            </Show>
            <button type="button" class="rounded border border-border px-3 py-2 hover:bg-bg-tertiary"
              disabled={busy()} onClick={() => void check("independent")}>Make independent copy</button>
          </div>
        </Show>
        <Show when={error()}><p role="alert" class="text-red-400">{error()}</p></Show>
        <Show when={busy() && !status()}>Checking sync identity…</Show>
        <Show when={props.path && !busy() && status() !== "reopen"}>
          <button type="button" class="text-text-secondary underline" onClick={() => void check("inspect")}>
            Check again
          </button>
        </Show>
      </div>
    }>
      {props.children}
    </Show>
  );
}
