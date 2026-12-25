/**
 * Provider model rules the settings panels show BEFORE a chat fails
 * (provider audit, 2026-12-12):
 *  - GPT-6 can't call tools on Chat Completions; the panel warns. Must match
 *    `openai::needs_responses_api_for_tools` in Rust.
 *  - A saved Gemini model Google has shut down gets a plain note.
 *  - An ollama.com address is recognised as Ollama Cloud (opens the key field).
 */

import { describe, it, expect } from "vitest";
import { needsResponsesApi } from "../../src/components/Settings/AISection/OpenAiProvider";
import { retiredGeminiNote } from "../../src/components/Settings/AISection/GeminiProvider";
import {
  OLLAMA_CLOUD_URL,
  isOllamaCloudUrl,
} from "../../src/components/Settings/AISection/OllamaProvider";

describe("needsResponsesApi (GPT-6 warning)", () => {
  it("flags GPT-6 and newer, in any case", () => {
    for (const m of ["gpt-6-luna", "gpt-6.1-terra", "gpt-6.2-sol", "GPT-6.3-astra", " gpt-7 "]) {
      expect(needsResponsesApi(m), m).toBe(true);
    }
  });
  it("leaves models that work alone", () => {
    for (const m of ["gpt-5.5", "gpt-5.4-nano", "gpt-4o", "o3", "", "claude-sonnet-5"]) {
      expect(needsResponsesApi(m), m).toBe(false);
    }
  });
});

describe("retiredGeminiNote", () => {
  it("explains a shut-down model, with or without the models/ prefix or a -00N suffix", () => {
    expect(retiredGeminiNote("gemini-2.5-flash")).toMatch(/3\.5 Flash Lite/);
    expect(retiredGeminiNote("models/gemini-2.5-pro")).toMatch(/3\.8 Flash/);
    expect(retiredGeminiNote("gemini-2.0-flash-001")).toMatch(/fail/);
  });
  it("says nothing for a current model", () => {
    for (const m of ["gemini-3.8-flash", "gemini-4-hydrogen", "gemini-3.5-flash-lite", ""]) {
      expect(retiredGeminiNote(m), m).toBeUndefined();
    }
  });
});

describe("isOllamaCloudUrl", () => {
  it("recognises ollama.com only", () => {
    expect(isOllamaCloudUrl(OLLAMA_CLOUD_URL)).toBe(true);
    expect(isOllamaCloudUrl("https://ollama.com/")).toBe(true);
    expect(isOllamaCloudUrl("https://OLLAMA.com")).toBe(true);
    expect(isOllamaCloudUrl("http://localhost:11434")).toBe(false);
    expect(isOllamaCloudUrl("https://ollama.com.evil.example")).toBe(false);
    expect(isOllamaCloudUrl("https://notollama.com")).toBe(false);
    expect(isOllamaCloudUrl("not a url")).toBe(false);
  });
});
