import { createEffect, createSignal, on, onCleanup, Show } from "solid-js";
import { commands, unwrap } from "../../../lib/invoke";

export default function ExternalDeleteLimit(props: { path: string | null }) {
  const [limit, setLimit] = createSignal<number>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  let request = 0;

  async function update(next: number | null) {
    const ticket = ++request;
    const path = props.path;
    setError("");
    setBusy(!!path);
    if (!path) return;
    try {
      const value = await unwrap(commands.syncExternalDeleteLimit(path, next));
      if (ticket === request) setLimit(value);
    } catch (e) {
      if (ticket === request) setError(String(e));
    } finally {
      if (ticket === request) setBusy(false);
    }
  }

  createEffect(on(() => props.path, () => {
    setLimit(undefined);
    void update(null);
  }));
  onCleanup(() => { request++; });

  return (
    <div class="rounded border border-border p-3 text-xs space-y-2">
      <label class="flex items-center justify-between gap-2">
        <span>External deletions per 24 hours</span>
        <Show when={limit() !== undefined}>
          <select
            class="rounded border border-border bg-bg-secondary px-2 py-1"
            value={String(limit())}
            disabled={busy()}
            onChange={(event) => {
              const select = event.currentTarget;
              const next = Number(select.value);
              // Continue to display the committed limit until native approval.
              select.value = String(limit());
              void update(next);
            }}
          >
            <option value="20">20 notes</option>
            <option value="100">100 notes (default)</option>
            <option value="500">500 notes</option>
          </select>
        </Show>
      </label>
      <p class="text-text-secondary">
        Limits how many notes that disappear outside Corvux on this device can be
        deleted on other devices. Applies to this roost over the last 24 hours.
        Deleting notes inside Corvux still works.
      </p>
      <Show when={error()}>
        <p role="alert" class="text-red-400">{error()}</p>
        <button type="button" class="underline" onClick={() => void update(null)}>Retry</button>
      </Show>
    </div>
  );
}
