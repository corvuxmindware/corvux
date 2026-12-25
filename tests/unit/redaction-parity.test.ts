/**
 * Cross-language differential parity suite for `redactDiagnosticText` (TS) and
 * `Redactor::redact` (Rust, `src-tauri/src/diagnostics.rs`).
 *
 * Reads `tests/fixtures/redaction-parity.json` (curated edge cases + a
 * deterministic seeded corpus generated with xorshift32). Both TS and Rust
 * normalize intentional placeholder differences:
 *   `<path:xxxxxxxx>` / `<redacted:path>` -> `<path>`
 *   `<note:xxxxxxxx>` / `<redacted:note>` -> `<note>`
 *   `<secret:redacted>` / `<redacted:secret>` -> `<secret>`
 *   `<addr:redacted>` / `<redacted:addr>` -> `<addr>`
 * and assert exact equality on every single case.
 */

import { describe, it, expect } from "vitest";
import fs from "node:fs";
import path from "node:path";
import { redactDiagnosticText } from "../../src/stores/bugReport";

interface ParityCase {
  name: string;
  input: string;
  expected: string;
  forbidden?: string[];
}

interface ParityFixture {
  seed: number;
  cases: ParityCase[];
}

function normalize(out: string): string {
  return out
    .replace(/<redacted:(path|note|secret|addr)>/g, "<$1>")
    .replace(/<(path|note):[0-9a-fA-F]{8}>/g, "<$1>")
    .replace(/<(secret|addr):redacted>/g, "<$1>");
}

const fixturePath = path.resolve(__dirname, "../fixtures/redaction-parity.json");
const fixture: ParityFixture = JSON.parse(fs.readFileSync(fixturePath, "utf8"));

describe("redaction cross-language parity (TS vs Rust fixture)", () => {
  it("loads a non-trivial curated + seeded corpus", () => {
    expect(fixture.cases.length).toBeGreaterThanOrEqual(250);
  });

  it("matches the Rust normalized output on every case", () => {
    const mismatches: string[] = [];
    for (const c of fixture.cases) {
      const actual = normalize(redactDiagnosticText(c.input));
      if (actual !== c.expected) {
        mismatches.push(
          `[${c.name}] input=${JSON.stringify(c.input)}\n  want=${JSON.stringify(c.expected)}\n  got =${JSON.stringify(actual)}`,
        );
        if (mismatches.length >= 20) break;
      }
      if (c.forbidden) {
        for (const frag of c.forbidden) {
          if (actual.includes(frag)) {
            mismatches.push(`[${c.name}] leaked ${JSON.stringify(frag)} in ${JSON.stringify(actual)}`);
          }
        }
      }
    }
    expect(mismatches, mismatches.join("\n")).toEqual([]);
  });

  it("is idempotent on every case after one pass", () => {
    const nonIdempotent: string[] = [];
    for (const c of fixture.cases) {
      const once = redactDiagnosticText(c.input);
      const twice = redactDiagnosticText(once);
      if (twice !== once) {
        nonIdempotent.push(
          `[${c.name}] once=${JSON.stringify(once)}\n  twice=${JSON.stringify(twice)}`,
        );
        if (nonIdempotent.length >= 10) break;
      }
    }
    expect(nonIdempotent, nonIdempotent.join("\n")).toEqual([]);
  });
});
