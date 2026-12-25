/**
 * Gemini provider configuration. Extracted from AISection/index.tsx
 * (A3). Self-contained: 8 signals + 3 handlers + curated CHAT_MODELS
 * list. Parent renders inside a `<Show when={…llm_provider ===
 * "gemini"}>` so this component only exists while Gemini is active.
 *
 * Different from OpenRouter in that the input placeholder + key-shape
 * are Gemini-specific (AIza…), and saving the model is a separate
 * action from saving the key (key save → models endpoint test, model
 * save → just persist + flash).
 */

import { For, Show, createSignal, onMount } from "solid-js";
import { commands, unwrap } from "../../../lib/invoke";
import type { ConnectionTestResult } from "../../../lib/bindings";
import { errMsg } from "../../../lib/error";
import { confirmDialog } from "../../../lib/confirm";
import { reportActionError } from "../../../lib/action-error";
import { settingsStore } from "../../../stores/settings";
import { reportProviderSaveFailure } from "./saveOutcome";

/** Matches `default_model()` in `commands/ai/types.rs` and the store's
 *  `DEFAULT_SETTINGS.model` (Q-04). */
const DEFAULT_MODEL = "gemini-3.8-flash";

/** Curated Gemini models. The picker is for discoverability, not
 *  enforcement — the Rust backend forwards whatever model id string
 *  we send, so this list never has to be in lockstep with Google's
 *  release cadence. Checked against Google's model + deprecation pages
 *  (2026-12): `gemini-2.5-flash` / `gemini-2.5-pro` shut down 2026-12-01
 *  and `gemini-3.1-flash` was never a model id, so none of those are here. */
const CHAT_MODELS: { id: string; label: string; hint: string }[] = [
  {
    id: "gemini-4-hydrogen",
    label: "Gemini 4 Hydrogen",
    hint: "Google's recommended newest model — always thinks, slower",
  },
  {
    id: "gemini-3.8-flash",
    label: "Gemini 3.8 Flash",
    hint: "Latest stable Flash — balanced default",
  },
  {
    id: "gemini-3.5-flash-lite",
    label: "Gemini 3.5 Flash Lite",
    hint: "Cheapest, fastest",
  },
  {
    id: "gemini-3.1-flash-lite",
    label: "Gemini 3.1 Flash Lite",
    hint: "Previous-gen Flash Lite",
  },
  {
    id: "gemini-3.1-pro-preview",
    label: "Gemini 3.1 Pro (preview)",
    hint: "Highest quality — preview, slower, more expensive",
  },
];

/** Models Google has shut down (deprecations page, 2026-12). Some are
 *  silently answered by a different model; the rest fail. A saved one is
 *  kept as-is (migration-safe), so the panel says what is happening. */
export const RETIRED_GEMINI: Record<string, string> = {
  "gemini-2.5-flash": "Google shut it down on 1 Dec 2026 and now answers with Gemini 3.5 Flash Lite instead.",
  "gemini-2.5-pro": "Google shut it down on 1 Dec 2026 and now answers with Gemini 3.8 Flash instead.",
  "gemini-4-argon": "Google retires it on 15 Dec 2026; after that Gemini 4 Carbon answers instead.",
  "gemini-2.0-flash": "Google shut it down in June 2026 — chat will fail.",
  "gemini-2.0-flash-lite": "Google shut it down in June 2026 — chat will fail.",
  "gemini-3-pro-preview": "Google shut it down in March 2026 — chat will fail.",
  "gemini-3.1-flash-lite-preview": "Google shut it down in May 2026 — chat will fail.",
};

/** The retirement note for a saved model id, if any. */
export function retiredGeminiNote(model: string): string | undefined {
  const id = model.trim().toLowerCase().replace(/^models\//, "");
  return RETIRED_GEMINI[id] ?? RETIRED_GEMINI[id.replace(/-0\d\d$/, "")];
}

export default function GeminiProvider() {
  const [apiKeyInput, setApiKeyInput] = createSignal("");
  const [geminiModelInput, setGeminiModelInput] = createSignal("");
  const [chatModelSaved, setChatModelSaved] = createSignal(false);
  const [saved, setSaved] = createSignal(false);
  const [editingGemini, setEditingGemini] = createSignal(false);
  const [geminiTesting, setGeminiTesting] = createSignal(false);
  const [geminiTest, setGeminiTest] = createSignal<ConnectionTestResult | null>(null);
  const [geminiSaveError, setGeminiSaveError] = createSignal<string | null>(null);

  // The saved key never reaches the webview — only "is one saved?" does.
  const hasSavedKey = () => settingsStore.keyStatus().gemini;
  // Test is meaningful with a typed key, or with a saved one (the backend
  // falls back to the saved key when we send an empty string).
  const canTest = () => apiKeyInput().trim().length > 0 || hasSavedKey();

  async function handleSaveApiKey() {
    const key = apiKeyInput().trim();
    // Empty = nothing to save. Removing a key is the explicit "Remove" action,
    // never a side effect of pressing Save on an empty box.
    if (!key) return;
    setGeminiSaveError(null);
    try {
      await settingsStore.save({ gemini_api_key: key });
      // Don't keep the key in the component once the backend has it.
      setApiKeyInput("");
      setSaved(true);
      setEditingGemini(false);
      // A new save invalidates any prior test result — the user might
      // have changed the key, so make them re-test before assuming
      // green status still holds.
      setGeminiTest(null);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      // Declining the native key confirmation is a choice, not a failure: the
      // typed key stays in the box so the user can try again.
      reportProviderSaveFailure(e, setGeminiSaveError);
    }
  }

  /** Probe a Gemini key against `models.list`. We send the CURRENT input
   *  (apiKeyInput) because users typically click Test right after typing —
   *  letting them validate before pressing Save. If the input is empty we
   *  send `""` and the backend tests the SAVED key (the webview no longer
   *  holds it). */
  async function handleTestGemini() {
    setGeminiTesting(true);
    setGeminiTest(null);
    try {
      const result = await unwrap(commands.testGeminiConnection(apiKeyInput().trim()));
      setGeminiTest(result);
    } catch (e) {
      const msg = errMsg(e);
      setGeminiTest({
        ok: false,
        latency_ms: 0,
        summary: "Test failed",
        error_message: msg,
      });
    } finally {
      setGeminiTesting(false);
    }
  }

  /** Delete the saved key. Sends `""` — `null` now means "leave it alone". */
  async function handleRemoveKey() {
    if (!(await confirmDialog("Remove the saved Gemini API key from this device?"))) return;
    setGeminiSaveError(null);
    try {
      await settingsStore.save({ gemini_api_key: "" });
      setApiKeyInput("");
      setEditingGemini(false);
      setGeminiTest(null);
    } catch (e) {
      reportProviderSaveFailure(e, setGeminiSaveError);
    }
  }

  async function handleSaveChatModel() {
    const model = geminiModelInput().trim() || DEFAULT_MODEL;
    try {
      await settingsStore.save({ model });
      setChatModelSaved(true);
      setTimeout(() => setChatModelSaved(false), 2000);
    } catch (e) {
      reportActionError("Failed to save chat model", e, {
        code: "AI_MODEL_SAVE_FAIL",
        module: "ai",
      });
    }
  }

  onMount(() => {
    const s = settingsStore.settings();
    setGeminiModelInput(s.model || DEFAULT_MODEL);
  });

  return (
    <>
      <div>
        <label class="text-text-primary text-sm block mb-1">Gemini API Key</label>

        {/* Saved-state chip — shown when a key is saved AND the user
            isn't editing. The key itself is never in the webview, so the
            chip can only say "saved" — no characters of it. */}
        <Show
          when={!editingGemini() && hasSavedKey()}
          fallback={
            <div class="flex gap-2">
              <input
                type="password"
                placeholder={hasSavedKey() ? "Paste a new key to replace the saved one" : "AIza..."}
                value={apiKeyInput()}
                onInput={(e) => setApiKeyInput(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") handleSaveApiKey();
                }}
                class="flex-1 bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary placeholder-text-muted focus:outline-none focus:border-accent"
              />
              <button
                onClick={handleSaveApiKey}
                disabled={!apiKeyInput().trim()}
                class="px-4 py-2 bg-accent text-bg-primary rounded-lg text-sm font-medium hover:opacity-90 disabled:opacity-50 disabled:cursor-not-allowed transition-opacity"
              >
                Save
              </button>
              <button
                onClick={handleTestGemini}
                disabled={geminiTesting() || !canTest()}
                class="px-3 py-2 border border-border bg-bg-secondary text-text-primary rounded-lg text-sm hover:bg-bg-hover disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                title="Verify the key against Gemini's models endpoint"
              >
                {geminiTesting() ? "Testing…" : "Test"}
              </button>
              <Show when={editingGemini()}>
                <button
                  onClick={() => {
                    setApiKeyInput("");
                    setEditingGemini(false);
                  }}
                  class="px-3 py-2 border border-border bg-bg-secondary text-text-secondary rounded-lg text-sm hover:bg-bg-hover transition-colors"
                >
                  Cancel
                </button>
              </Show>
            </div>
          }
        >
          <div class="flex items-center gap-2 px-3 py-2 rounded-lg border border-border bg-bg-secondary">
            <svg
              width="14"
              height="14"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2.5"
              stroke-linecap="round"
              stroke-linejoin="round"
              class="text-green shrink-0"
              aria-hidden="true"
            >
              <path d="M20 6L9 17l-5-5" />
            </svg>
            <span class="flex-1 text-sm text-text-primary truncate min-w-0">
              Key saved
            </span>
            <button
              onClick={() => {
                // Start empty — the saved key can't be shown or prefilled.
                setApiKeyInput("");
                setEditingGemini(true);
                setGeminiTest(null);
              }}
              class="px-2 py-1 text-xs rounded border border-border text-text-secondary hover:bg-bg-hover hover:text-text-primary transition-colors"
            >
              Replace
            </button>
            <button
              onClick={handleTestGemini}
              disabled={geminiTesting()}
              class="px-2 py-1 text-xs rounded border border-border text-text-secondary hover:bg-bg-hover hover:text-text-primary disabled:opacity-50 disabled:cursor-wait transition-colors"
            >
              {geminiTesting() ? "Testing…" : "Test"}
            </button>
            <button
              onClick={() => void handleRemoveKey()}
              class="px-2 py-1 text-xs rounded border border-border text-text-secondary hover:bg-bg-hover hover:text-red transition-colors"
            >
              Remove
            </button>
          </div>
        </Show>

        <div class="flex items-center justify-between mt-1.5">
          <a
            href="https://aistudio.google.com/apikey"
            target="_blank"
            rel="noopener"
            class="text-xs text-accent hover:underline"
          >
            Get a free API key from Google AI Studio
          </a>
          <Show when={saved()}>
            <span class="text-xs text-green">Saved</span>
          </Show>
        </div>

        {/* Inline save error — replaces the silent console.error */}
        <Show when={geminiSaveError()}>
          {(err) => (
            <div class="mt-1.5 text-xs text-red">
              Save failed: {err()}
            </div>
          )}
        </Show>

        {/* Connection-test result — green ✓ for ok, red for fail */}
        <Show when={geminiTest()}>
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
        <label class="text-text-primary text-sm block mb-1">Chat Model</label>
        <div class="flex gap-2">
          <input
            type="text"
            placeholder={DEFAULT_MODEL}
            value={geminiModelInput()}
            onInput={(e) => setGeminiModelInput(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSaveChatModel();
            }}
            class="flex-1 bg-bg-secondary border border-border rounded-lg px-3 py-2 text-sm text-text-primary placeholder-text-muted focus:outline-none focus:border-accent font-mono"
          />
          <button
            onClick={handleSaveChatModel}
            class="px-4 py-2 bg-accent text-bg-primary rounded-lg text-sm font-medium hover:opacity-90 transition-opacity"
          >
            Save
          </button>
        </div>
        <Show when={chatModelSaved()}>
          <div class="text-xs text-accent mt-1">Saved.</div>
        </Show>
        <div class="flex items-center gap-3 mt-1.5">
          <select
            class="text-text-primary text-xs bg-bg-secondary px-2 py-1 rounded-lg border border-border focus:outline-none focus:ring-2 focus:ring-accent/40"
            value=""
            onChange={(e) => {
              if (e.currentTarget.value) {
                setGeminiModelInput(e.currentTarget.value);
                void handleSaveChatModel();
              }
              e.currentTarget.value = "";
            }}
          >
            <option value="">Pick a curated model…</option>
            <For each={CHAT_MODELS}>
              {(m) => <option value={m.id}>{m.label}</option>}
            </For>
          </select>
          <div class="text-xs text-text-muted">
            or paste any id from <span class="font-mono">ai.google.dev/gemini-api/docs/models</span>
          </div>
        </div>
        <div class="text-xs text-text-muted mt-1">
          Active: <span class="font-mono text-text-secondary">{settingsStore.settings().model}</span>
          <Show when={retiredGeminiNote(settingsStore.settings().model)}>
            {(note) => (
              <div class="mt-1 text-amber-400" role="note">
                {note()} Pick a current model above.
              </div>
            )}
          </Show>
        </div>
      </div>
    </>
  );
}
