/**
 * Ollama provider configuration. Extracted from AISection/index.tsx
 * (A1). Self-contained: owns its own signals, handlers, and onMount
 * lifecycle. Parent renders inside a `<Show when={…llm_provider ===
 * "ollama"}>` so this component only exists while Ollama is the
 * active provider — no need to gate internally.
 *
 * Differs from the cloud-provider components in three ways:
 *  - Base URL is configurable (defaults to localhost:11434)
 *  - The API key is optional: a local server needs none; Ollama Cloud
 *    (https://ollama.com) and auth proxies do. Pointing the URL at
 *    ollama.com opens the key field by itself.
 *  - Model picker is a dropdown of the server's `/api/tags` list, with a
 *    freeform fallback when it can't be fetched
 *
 * On a phone only an https:// address works (the backend refuses plain
 * http:// there), so the panel offers Ollama Cloud first.
 */

import { For, Show, createSignal, onMount } from "solid-js";
import { commands, unwrap } from "../../../lib/invoke";
import type { ConnectionTestResult, OllamaModelInfo } from "../../../lib/bindings";
import { errMsg, isSecurityCancel } from "../../../lib/error";
import { confirmDialog } from "../../../lib/confirm";
import { settingsStore } from "../../../stores/settings";
import { toastStore } from "../../Toast/Toast";
import { reportProviderSaveFailure } from "./saveOutcome";
import { isMobile } from "../../../lib/platform";

const DEFAULT_BASE_URL = "http://localhost:11434";

/** Ollama Cloud's address for direct API calls (Bearer key required). */
export const OLLAMA_CLOUD_URL = "https://ollama.com";

/** True when the address points at Ollama Cloud. Cloud model names come from
 *  its own list (e.g. `gpt-oss:120b`, no `-cloud` suffix) and need a key. */
export function isOllamaCloudUrl(url: string): boolean {
  try {
    const host = new URL(url.trim()).hostname.toLowerCase();
    return host === "ollama.com" || host === "www.ollama.com";
  } catch {
    return false;
  }
}

/** True when an address carries `user:password@`. A value saved by an older
 *  version may; the backend keeps using it as saved (so existing setups don't
 *  break) but refuses to save a NEW address in that shape, so the panel says so
 *  instead of leaving the user to find out from a failed save. */
export function urlHasCredentials(url: string): boolean {
  try {
    const u = new URL(url.trim());
    return u.username !== "" || u.password !== "";
  } catch {
    return false;
  }
}

function formatBytes(bytes: number): string {
  if (bytes === 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

export default function OllamaProvider() {
  const [ollamaBaseInput, setOllamaBaseInput] = createSignal("");
  const [ollamaModelInput, setOllamaModelInput] = createSignal("");
  const [ollamaKeyInput, setOllamaKeyInput] = createSignal("");
  const [ollamaTesting, setOllamaTesting] = createSignal(false);
  const [ollamaTest, setOllamaTest] = createSignal<ConnectionTestResult | null>(null);
  const [ollamaSaved, setOllamaSaved] = createSignal(false);
  const [ollamaSaveError, setOllamaSaveError] = createSignal<string | null>(null);
  const [ollamaModels, setOllamaModels] = createSignal<OllamaModelInfo[]>([]);
  const [ollamaModelsLoading, setOllamaModelsLoading] = createSignal(false);
  const [ollamaModelsError, setOllamaModelsError] = createSignal<string | null>(null);
  const [showOllamaAdvanced, setShowOllamaAdvanced] = createSignal(false);

  // The saved bearer token never reaches the webview — only "is one saved?".
  const hasSavedToken = () => settingsStore.keyStatus().ollama;
  /** The address in the box (or the saved one) is Ollama Cloud. */
  const isCloud = () =>
    isOllamaCloudUrl(ollamaBaseInput().trim() || settingsStore.settings().ollama_base_url);
  /** Switch the address to Ollama Cloud and open the key field. Saving still
   *  goes through the normal Save (an internet host asks for a native
   *  confirmation there). */
  function useOllamaCloud() {
    setOllamaBaseInput(OLLAMA_CLOUD_URL);
    setShowOllamaAdvanced(true);
    setOllamaTest(null);
    setOllamaModels([]);
    setOllamaModelsError(null);
  }

  /** Fetch the installed-model list from the user's Ollama server.
   *  Errors are non-fatal — the freeform input still works as a fallback.
   *  A typed token is sent as-is; with none typed we send `null` and the
   *  backend attaches the SAVED token only if the address is the saved one. */
  async function refreshOllamaModels() {
    setOllamaModelsLoading(true);
    setOllamaModelsError(null);
    try {
      const base = ollamaBaseInput().trim() || settingsStore.settings().ollama_base_url;
      const apiKey = ollamaKeyInput().trim();
      const result = await unwrap(commands.listOllamaModels(base, apiKey || null));
      setOllamaModels(result);
    } catch (e) {
      setOllamaModels([]);
      if (isSecurityCancel(e)) {
        // The user said no to the "send a request to this host?" dialog: a
        // choice, not a fetch failure. No amber "Couldn't fetch" line.
        toastStore.show("Cancelled. No request was sent.", "info");
        return;
      }
      setOllamaModelsError(errMsg(e));
    } finally {
      setOllamaModelsLoading(false);
    }
  }

  async function handleTestOllama() {
    setOllamaTesting(true);
    setOllamaTest(null);
    try {
      const base = ollamaBaseInput().trim() || settingsStore.settings().ollama_base_url;
      const apiKey = ollamaKeyInput().trim();
      const result = await unwrap(commands.testOllamaConnection(base, apiKey || null));
      setOllamaTest(result);
      // A successful test is a great moment to refresh the model list —
      // we know Ollama is reachable right now.
      if (result.ok) void refreshOllamaModels();
    } catch (e) {
      if (isSecurityCancel(e)) {
        // Declined the native "send a test request?" dialog: nothing was sent
        // and nothing failed, so no red ✗ result.
        toastStore.show("Cancelled. No test request was sent.", "info");
        return;
      }
      const msg = errMsg(e);
      setOllamaTest({
        ok: false,
        latency_ms: 0,
        summary: "Test failed",
        error_message: msg,
      });
    } finally {
      setOllamaTesting(false);
    }
  }

  /** Put the address + model boxes back to what is actually stored. Used
   *  when a save was declined, so the form never shows a value the backend
   *  did not accept. */
  function revertInputsToStored() {
    const s = settingsStore.settings();
    setOllamaBaseInput(s.ollama_base_url || DEFAULT_BASE_URL);
    setOllamaModelInput(s.ollama_model || "");
  }

  /** Save the Ollama config (base URL, model, optional token) in one
   *  shot. Together because they're meaningless apart — wrong host
   *  with the right model still doesn't work. An empty token box leaves
   *  the saved token alone (`null` = unchanged); removing it is the
   *  explicit Remove action.
   *
   *  Pointing Ollama at an internet host makes the backend ask for a native
   *  OS confirmation. If the user says no, that is a choice: show a calm
   *  notice and snap the form back — not a red error. A bad address (plain
   *  http:// to an internet host, credentials in the URL, bad scheme) comes
   *  back as "The Ollama server address …" and is shown inline. */
  async function handleSaveOllama() {
    const base = ollamaBaseInput().trim() || DEFAULT_BASE_URL;
    const model = ollamaModelInput().trim();
    const key = ollamaKeyInput().trim();
    setOllamaSaveError(null);
    try {
      await settingsStore.save({
        ollama_base_url: base,
        ollama_model: model,
        ...(key ? { ollama_api_key: key } : {}),
      });
      // Don't keep the token in the component once the backend has it.
      setOllamaKeyInput("");
      setOllamaSaved(true);
      setOllamaTest(null);
      setTimeout(() => setOllamaSaved(false), 2000);
    } catch (e) {
      // A declined confirmation snaps the form back; a real error is inline.
      if (reportProviderSaveFailure(e, setOllamaSaveError)) revertInputsToStored();
    }
  }

  /** Delete the saved bearer token. Sends `""` — `null` now means "leave it alone". */
  async function handleRemoveToken() {
    if (!(await confirmDialog("Remove the saved Ollama token from this device?"))) return;
    setOllamaSaveError(null);
    try {
      await settingsStore.save({ ollama_api_key: "" });
      setOllamaKeyInput("");
      setOllamaTest(null);
    } catch (e) {
      reportProviderSaveFailure(e, setOllamaSaveError);
    }
  }

  onMount(() => {
    // Seed inputs from the current settings. We can read directly
    // because parent's onMount already awaited settingsStore.load()
    // before mounting any provider component (this child only renders
    // when llm_provider === "ollama", which can't be true pre-load).
    // The token box always starts empty: the saved token is never in the webview.
    revertInputsToStored();
    // Eager-fetch the installed-model list — this fires on initial
    // load AND whenever the user switches BACK to Ollama (because
    // the parent's Show clause re-mounts us). Same UX as before.
    void refreshOllamaModels();
  });

  return (
    <>
      <div>
        <label class="text-text-primary text-sm block mb-1">Ollama Server URL</label>
        <div class="flex gap-2">
          <input
            type="text"
            placeholder={isMobile() ? OLLAMA_CLOUD_URL : DEFAULT_BASE_URL}
            value={ollamaBaseInput()}
            onInput={(e) => setOllamaBaseInput(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSaveOllama();
            }}
            class="flex-1 bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary placeholder-text-muted focus:outline-none focus:border-accent font-mono"
          />
          <button
            onClick={handleTestOllama}
            disabled={ollamaTesting()}
            class="px-3 py-2 border border-border bg-bg-secondary text-text-primary rounded-lg text-sm hover:bg-bg-hover disabled:opacity-50 disabled:cursor-wait transition-colors"
            title="Probe /api/version to verify Ollama is reachable"
          >
            {ollamaTesting() ? "Testing…" : "Test"}
          </button>
        </div>
        <Show when={urlHasCredentials(ollamaBaseInput())}>
          <div class="mt-1.5 text-xs text-amber-400" role="note">
            This address contains a username and password. It still works as
            saved, but they are stored as plain text, and a new address with
            credentials can't be saved. To change it, enter the address without
            them (and add a token under Advanced if your proxy accepts one).
          </div>
        </Show>
        <div class="flex items-center justify-between gap-2 mt-1.5">
          <Show
            when={!isCloud()}
            fallback={
              <span class="text-xs text-text-muted">
                Ollama Cloud — paste your API key below (create one in your ollama.com account).
              </span>
            }
          >
            <Show
              when={!isMobile()}
              fallback={
                <span class="text-xs text-text-muted">
                  On a phone only Ollama Cloud (https) works.
                </span>
              }
            >
              <a
                href="https://ollama.com/download"
                target="_blank"
                rel="noopener"
                class="text-xs text-accent hover:underline"
              >
                Install Ollama and run `ollama serve`
              </a>
            </Show>
            <button
              onClick={useOllamaCloud}
              class="text-xs text-accent hover:underline"
              title="Point Corvux at Ollama Cloud (https://ollama.com); needs an Ollama API key"
            >
              Use Ollama Cloud instead
            </button>
          </Show>
        </div>

        <Show when={ollamaTest()}>
          {(r) => (
            <div
              class={`mt-1.5 text-xs flex items-start gap-1.5 ${
                r().ok ? "text-green" : "text-red"
              }`}
              role="status"
              aria-live="polite"
            >
              <span class="font-semibold">{r().ok ? "✓" : "✗"}</span>
              <span class="flex-1">
                {r().summary} · {r().latency_ms} ms
                <Show when={!r().ok && r().error_message}>
                  <div class="text-text-muted mt-0.5 break-words font-mono text-[10px]">
                    {r().error_message}
                  </div>
                </Show>
              </span>
            </div>
          )}
        </Show>
      </div>

      <div>
        <label class="text-text-primary text-sm block mb-1">
          <span>Ollama Model</span>
          <button
            onClick={() => void refreshOllamaModels()}
            disabled={ollamaModelsLoading()}
            class="ml-2 text-xs text-accent hover:underline disabled:opacity-50"
            title="Re-fetch the installed-model list from the Ollama server"
          >
            {ollamaModelsLoading() ? "Refreshing…" : "Refresh"}
          </button>
        </label>

        {/* Dropdown of installed models. Falls back to the freeform
            text input below when the list is empty OR a fetch error
            occurred — keeps the UI useful even when Ollama is down. */}
        <Show
          when={ollamaModels().length > 0}
          fallback={
            <div class="space-y-1.5">
              <input
                type="text"
                placeholder={isCloud() ? "gpt-oss:120b" : "llama3.2:3b"}
                value={ollamaModelInput()}
                onInput={(e) => setOllamaModelInput(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveOllama();
                }}
                class="w-full bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary placeholder-text-muted focus:outline-none focus:border-accent font-mono"
              />
              <Show
                when={ollamaModelsError()}
                fallback={
                  <Show
                    when={!isCloud()}
                    fallback={
                      <div class="text-xs text-text-muted">
                        Save your Ollama Cloud address and key, then click Refresh to
                        load the cloud model list — or type a model name (without
                        "-cloud", e.g. <span class="font-mono">gpt-oss:120b</span>).
                      </div>
                    }
                  >
                    <div class="text-xs text-text-muted">
                      No installed models found. Pull one with{" "}
                      <span class="font-mono">ollama pull llama3.2:3b</span>{" "}
                      then click Refresh.
                    </div>
                  </Show>
                }
              >
                {(err) => (
                  <div class="text-xs text-amber-400">
                    Couldn't fetch installed models: {err()}. You can still
                    type a model id manually.
                  </div>
                )}
              </Show>
            </div>
          }
        >
          <select
            class="w-full bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary focus:outline-none focus:border-accent font-mono"
            value={ollamaModelInput()}
            onChange={(e) => {
              setOllamaModelInput(e.currentTarget.value);
              void handleSaveOllama();
            }}
          >
            <option value="">Pick a model…</option>
            <For each={ollamaModels()}>
              {(m) => (
                <option value={m.name}>
                  {m.name} · {formatBytes(m.size_bytes)}
                </option>
              )}
            </For>
          </select>
        </Show>

        <div class="flex items-center gap-2 mt-1.5">
          <button
            onClick={handleSaveOllama}
            class="px-4 py-1.5 bg-accent text-bg-primary rounded-lg text-sm font-medium hover:opacity-90 transition-opacity"
          >
            Save
          </button>
          <Show when={ollamaSaved()}>
            <span class="text-xs text-green">Saved</span>
          </Show>
        </div>

        <Show when={ollamaSaveError()}>
          {(err) => (
            <div class="mt-1.5 text-xs text-red">
              Save failed: {err()}
            </div>
          )}
        </Show>

        <div class="text-xs text-text-muted mt-1">
          Active:{" "}
          <span class="font-mono text-text-secondary">
            {settingsStore.settings().ollama_model || "(none)"}
          </span>
        </div>
      </div>

      {/* API key — collapsed by default for a local server, always open for
          Ollama Cloud (which needs one). Toggle is intentionally not
          persisted; the saved value sticks in settings regardless. */}
      <div>
        <button
          onClick={() => setShowOllamaAdvanced(!showOllamaAdvanced())}
          class="text-xs text-text-secondary hover:text-text-primary transition-colors"
        >
          {showOllamaAdvanced() || isCloud() ? "▾" : "▸"} API key (Ollama Cloud or auth proxy)
        </button>
        <Show when={showOllamaAdvanced() || isCloud()}>
          <div class="mt-2 space-y-1">
            <label class="text-text-muted text-xs block">
              {isCloud()
                ? "Ollama Cloud API key — required. It is stored securely on this device."
                : "API key — needed for Ollama Cloud or an auth proxy; a local Ollama needs none."}
            </label>
            <Show when={hasSavedToken()}>
              <div class="flex items-center gap-2 text-xs text-text-secondary">
                <span class="flex-1">Token saved</span>
                <button
                  onClick={() => void handleRemoveToken()}
                  class="px-2 py-1 rounded border border-border hover:bg-bg-hover hover:text-red transition-colors"
                >
                  Remove
                </button>
              </div>
            </Show>
            <div class="flex gap-2">
              <input
                type="password"
                placeholder={hasSavedToken() ? "Paste a new token to replace the saved one" : "(none)"}
                value={ollamaKeyInput()}
                onInput={(e) => setOllamaKeyInput(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveOllama();
                }}
                class="flex-1 bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary placeholder-text-muted focus:outline-none focus:border-accent"
              />
              <button
                onClick={handleSaveOllama}
                class="px-3 py-2 border border-border bg-bg-secondary text-text-primary rounded-lg text-sm hover:bg-bg-hover transition-colors"
              >
                Save
              </button>
            </div>
          </div>
        </Show>
      </div>
    </>
  );
}
